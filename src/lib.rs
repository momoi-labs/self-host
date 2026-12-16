use std::sync::Arc;

use axum::{
    Json, Router,
    body::Body,
    extract::{Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response, sse},
    routing::{delete, get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_stream::StreamExt;

use crate::error::ErrorReport;
use crate::store::{DevelopmentApplication, Publication, Runtime, StoreError, VariableDelivery};
use rand::Rng;

pub mod account;
pub mod apps;
pub mod audit;
pub mod auth;
pub mod bootstrap;
pub mod certificates;
pub mod collection;
pub mod command_log;
pub mod compose_app;
pub mod config;
pub mod connectivity;
pub mod console;
pub mod custom_images;
pub mod deployments;
pub mod dns;
pub mod dns_records;
pub mod docker;
pub mod environments;
pub mod error;
pub mod external;
pub mod fd_limit;
pub mod file_store;
pub mod host;
pub mod host_addresses;
pub mod host_dns;
pub mod logging;
pub mod mcp;
pub mod metrics;
pub mod native;
pub mod paths;
pub mod ports;
pub mod postgres;
pub mod processes;
pub mod proxy;
pub mod prune;
pub mod redaction;
pub mod routes;
pub mod schedules;
pub mod schema;
pub mod settings;
pub mod source;
pub mod source_build_guard;
pub mod store;
pub mod suffix;
pub mod tailnet;
pub mod tasks;
pub mod terminal;
pub mod tls;
pub mod uninstall;
pub mod vms;

use apps::{DeployError, RemoveError};
use docker::DockerRuntime;
use environments::{Environments, VmRuntime};
use routes::RouteStore;
use store::StateStore;

/// How the daemon serves the console.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ConsoleMode {
    /// Serve the console on `console.<dns-suffix>` (and its legacy `admin.`
    /// alias), on loopback, and over the tailnet name when Tailscale HTTPS is
    /// configured.
    #[default]
    Default,
    /// `--no-console`: disable the web console completely. Console pages,
    /// browser passkey login, `console.<dns-suffix>` / `admin.<dns-suffix>`,
    /// and HTTP `/setup` are not served. Applications, loopback API and
    /// tailnet MCP/API keep working.
    Disabled,
    /// `--tailnet-console`: serve the console only on this Host's Tailscale
    /// name (`https://<host>.<tailnet>.ts.net`), disabling the public
    /// `console.<dns-suffix>` / `admin.<dns-suffix>` and HTTP `/setup` routes
    /// and binding passkeys to the tailnet origin automatically.
    TailnetOnly,
}

/// Console serving mode and optional pinned canonical origin (used by
/// `--tailnet-console`).
#[derive(Clone, Debug, Default)]
pub struct ConsoleConfig {
    pub mode: ConsoleMode,
    pub origin: Option<account::Canonical>,
}

#[derive(Clone)]
struct AppState<S: StateStore> {
    store: S,
    docker: Arc<dyn DockerRuntime>,
    native: Arc<dyn native::lifecycle::NativeRuntime>,
    routes: Arc<dyn RouteStore>,
    custom_images: Arc<custom_images::Builds>,
    environments: Arc<Environments>,
    vm_runtime: Arc<dyn VmRuntime>,
    dns_records: Arc<dns_records::Records>,
    metrics: metrics::Metrics,
    audit: Arc<audit::Journal>,
    tasks: Arc<tasks::Scheduler>,
    volume_sizes: Arc<postgres::VolumeSizes>,
    account: Arc<account::Ceremonies>,
    /// Canonical console origin pinned by `--tailnet-console`.
    console_origin: Option<account::Canonical>,
    /// `--audit-events-max-age`, when the daemon was started with it. Pins the
    /// retention over the Operator's setting (ADR-0027).
    audit_events_max_age_flag: Option<std::time::Duration>,
    source_timeout_flags: settings::SourceTimeoutFlags,
}

pub fn build_app<S: StateStore>(
    store: S,
    docker: Arc<dyn DockerRuntime>,
    routes: Arc<dyn RouteStore>,
    metrics: metrics::Metrics,
) -> Router {
    build_app_with_vm_runtime(
        store,
        docker,
        routes,
        metrics,
        Arc::new(vms::LimaRuntime::default()),
        Arc::new(dns_records::UnservedZone),
    )
}

/// Builds the API with an injected environment runtime and Zone for isolated
/// testing. What a restart left in the task queue is settled the first time
/// a task is queued; `boot_app_with_vm_runtime` does it before serving.
pub fn build_app_with_vm_runtime<S: StateStore>(
    store: S,
    docker: Arc<dyn DockerRuntime>,
    routes: Arc<dyn RouteStore>,
    metrics: metrics::Metrics,
    vm_runtime: Arc<dyn VmRuntime>,
    zone: Arc<dyn dns_records::Zone>,
) -> Router {
    build_platform_with_native(
        store,
        docker,
        routes,
        metrics,
        vm_runtime,
        zone,
        (None, Default::default()),
        ConsoleConfig::default(),
        Arc::new(native::lifecycle::HostRuntime::default()),
    )
    .0
}

/// Builds the API with an explicit [`ConsoleConfig`] for isolated testing.
pub fn build_app_with_console<S: StateStore>(
    store: S,
    docker: Arc<dyn DockerRuntime>,
    routes: Arc<dyn RouteStore>,
    metrics: metrics::Metrics,
    console: ConsoleConfig,
) -> Router {
    build_platform_with_native(
        store,
        docker,
        routes,
        metrics,
        Arc::new(vms::LimaRuntime::default()),
        Arc::new(dns_records::UnservedZone),
        (None, Default::default()),
        console,
        Arc::new(native::lifecycle::HostRuntime::default()),
    )
    .0
}

/// Builds the API the way `serve` does: the tasks a restart interrupted are
/// failed and the ones it never started are queued again before the first
/// request can add to them. `audit_events_max_age_flag` is `--audit-events-max-age`.
#[allow(clippy::too_many_arguments)]
pub async fn boot_app_with_vm_runtime<S: StateStore>(
    store: S,
    docker: Arc<dyn DockerRuntime>,
    routes: Arc<dyn RouteStore>,
    metrics: metrics::Metrics,
    vm_runtime: Arc<dyn VmRuntime>,
    zone: Arc<dyn dns_records::Zone>,
    audit_events_max_age_flag: Option<std::time::Duration>,
    source_timeout_flags: settings::SourceTimeoutFlags,
    console: ConsoleConfig,
) -> Router {
    let (router, state) = build_platform_with_native(
        store,
        docker,
        routes,
        metrics,
        vm_runtime,
        zone,
        (audit_events_max_age_flag, source_timeout_flags),
        console,
        Arc::new(native::lifecycle::HostRuntime::default()),
    );
    if let Err(error) =
        native::lifecycle::reconcile(&state.store, state.native.as_ref(), state.routes.as_ref())
            .await
    {
        tracing::warn!(%error, "native reconciliation failed");
    }
    tasks::recover(&state).await;
    postgres::uploads::spawn_sweep(state.clone());
    schedules::spawn(state);
    router
}

/// Builds the real Application API against an explicitly configured native
/// supervisor. Linux integration fixtures use protected disposable paths.
pub async fn boot_app_with_native_runtime<S: StateStore>(
    store: S,
    docker: Arc<dyn DockerRuntime>,
    routes: Arc<dyn RouteStore>,
    metrics: metrics::Metrics,
    native: Arc<dyn native::lifecycle::NativeRuntime>,
) -> Router {
    let (router, state) = build_platform_with_native(
        store,
        docker,
        routes,
        metrics,
        Arc::new(vms::LimaRuntime::default()),
        Arc::new(dns_records::UnservedZone),
        (None, Default::default()),
        ConsoleConfig::default(),
        native,
    );
    if let Err(error) =
        native::lifecycle::reconcile(&state.store, state.native.as_ref(), state.routes.as_ref())
            .await
    {
        tracing::warn!(%error, "native reconciliation failed");
    }
    tasks::recover(&state).await;
    router
}

#[cfg(test)]
fn build_platform<S: StateStore>(
    store: S,
    docker: Arc<dyn DockerRuntime>,
    routes: Arc<dyn RouteStore>,
    metrics: metrics::Metrics,
    vm_runtime: Arc<dyn VmRuntime>,
    zone: Arc<dyn dns_records::Zone>,
    audit_events_max_age_flag: Option<std::time::Duration>,
) -> (Router, AppState<S>) {
    build_platform_with_native(
        store,
        docker,
        routes,
        metrics,
        vm_runtime,
        zone,
        (audit_events_max_age_flag, Default::default()),
        ConsoleConfig::default(),
        Arc::new(native::lifecycle::HostRuntime::default()),
    )
}

#[allow(clippy::too_many_arguments)]
fn build_platform_with_native<S: StateStore>(
    store: S,
    docker: Arc<dyn DockerRuntime>,
    routes: Arc<dyn RouteStore>,
    metrics: metrics::Metrics,
    vm_runtime: Arc<dyn VmRuntime>,
    zone: Arc<dyn dns_records::Zone>,
    (audit_events_max_age_flag, source_timeout_flags): (
        Option<std::time::Duration>,
        settings::SourceTimeoutFlags,
    ),
    console: ConsoleConfig,
    native: Arc<dyn native::lifecycle::NativeRuntime>,
) -> (Router, AppState<S>) {
    let state = AppState {
        audit_events_max_age_flag,
        source_timeout_flags,
        console_origin: console.origin,
        audit: Arc::new(audit::Journal::default()),
        store,
        docker,
        native,
        routes,
        custom_images: Arc::new(custom_images::Builds::default()),
        environments: Arc::new(Environments::default()),
        vm_runtime,
        dns_records: Arc::new(dns_records::Records::new(zone)),
        metrics,
        tasks: Arc::new(tasks::Scheduler::default()),
        volume_sizes: Default::default(),
        account: Default::default(),
    };

    let authorization_routes = Router::new()
        .route("/account", get(account::get::<S>))
        .route("/account/step-up", post(account::step_up::<S>))
        .route(
            "/account/passkeys/start",
            post(account::add_passkey_start::<S>),
        )
        .route(
            "/account/passkeys/finish",
            post(account::add_passkey_finish::<S>),
        )
        .route(
            "/account/passkeys/{id}",
            axum::routing::delete(account::remove_passkey::<S>),
        )
        .route(
            "/source/integrations/gitlab",
            axum::routing::put(save_gitlab_integration),
        )
        .route(
            "/source/integrations/github/register",
            post(register_github_integration),
        )
        .route(
            "/source/authorization/start",
            post(start_source_authorization),
        )
        .route(
            "/source/authorization/complete",
            post(complete_source_authorization),
        )
        .route(
            "/source/authorization/cancel",
            post(cancel_source_authorization),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            capture_source_authorization::<S>,
        ));

    let authenticated = Router::new()
        .merge(postgres::api::router::<S>())
        .merge(postgres::backups_api::router::<S>())
        .route("/health", get(health::<S>))
        .route("/whoami", get(whoami))
        .route("/tailnet", get(tailnet_status))
        .route(
            "/native/capabilities",
            get(async || Json(native::capabilities())),
        )
        .route("/certificates", get(certificate_status))
        .route(
            "/certificates/acme",
            get(acme_settings)
                .put(save_acme_settings)
                .delete(remove_acme_settings),
        )
        .route("/certificates/renew", post(renew_certificates::<S>))
        .route(
            "/source/credentials",
            get(source_credentials).post(save_source_credential),
        )
        .route("/source/inspect", post(inspect_git_source))
        .route("/source/integrations", get(source_integrations))
        .merge(authorization_routes)
        .route(
            "/source/connections",
            get(source_connections).post(save_source_connection),
        )
        .route(
            "/source/connections/{id}",
            axum::routing::put(reconnect_source_connection).delete(delete_source_connection),
        )
        .route(
            "/source/connections/{id}/repositories",
            get(source_repositories),
        )
        .route("/events", get(audit::list::<S>))
        .route("/bootstrap/status", get(bootstrap_status::<S>))
        .route("/apps", get(list_apps::<S>).post(deploy_app::<S>))
        .route("/compose/inspect", post(inspect_compose))
        .route(
            "/custom-images",
            get(custom_images::list::<S>).post(custom_images::create::<S>),
        )
        .route("/custom-images/tools", get(custom_images::catalog))
        .route(
            "/custom-images/dockerfile",
            post(custom_images::render_dockerfile),
        )
        .route("/custom-images/{id}", delete(custom_images::remove::<S>))
        .route(
            "/virtual-machines",
            get(environments::list::<S>).post(environments::create::<S>),
        )
        .route(
            "/virtual-machines/{id}",
            get(environments::get::<S>).put(environments::update::<S>),
        )
        .route(
            "/virtual-machines/{id}/actions",
            post(environments::action::<S>),
        )
        .route(
            "/virtual-machines/{id}/events",
            get(environments::events_log::<S>),
        )
        .route(
            "/virtual-machines/{id}/logs/{source}",
            get(environments::machine_log::<S>),
        )
        .route("/apps/{name}", delete(remove_app::<S>))
        .route("/prune", get(prune_plan::<S>).post(prune_run::<S>))
        .route("/schedules", get(list_schedules::<S>))
        .route("/schedules/{id}", axum::routing::put(update_schedule::<S>))
        .route("/schedules/{id}/run", post(run_schedule::<S>))
        .route(
            "/apps/id/{id}",
            get(get_app::<S>)
                .put(update_app::<S>)
                .delete(remove_app_by_id::<S>),
        )
        .route(
            "/apps/id/{id}/routes",
            axum::routing::put(update_routes::<S>),
        )
        .route("/apps/id/{id}/deployments", get(deployments::list::<S>))
        .route(
            "/apps/id/{id}/deployments/{deployment}/restore",
            post(deployments::request_restore::<S>),
        )
        .route(
            "/apps/id/{id}/deploy-trigger",
            get(deployments::triggers::status::<S>)
                .post(deployments::triggers::enable::<S>)
                .delete(deployments::triggers::disable::<S>),
        )
        .route("/apps/id/{id}/start", post(start_app::<S>))
        .route("/apps/id/{id}/stop", post(stop_app::<S>))
        .route("/apps/id/{id}/restart", post(restart_app::<S>))
        .route("/apps/{name}/env", get(get_env::<S>).post(set_env::<S>))
        .route("/apps/{name}/env/{key}", delete(unset_env::<S>))
        .route(
            "/apps/id/{id}/env",
            get(get_env_by_id::<S>).post(set_env_by_id::<S>),
        )
        .route("/apps/id/{id}/env/{key}", delete(unset_env_by_id::<S>))
        .route("/apps/{name}/logs", get(stream_logs::<S>))
        .route("/apps/id/{id}/logs", get(stream_logs_by_id::<S>))
        .route("/apps/id/{id}/variable-names", get(variable_names::<S>))
        .route("/apps/id/{id}/containers", get(list_app_containers::<S>))
        .route("/apps/id/{id}/processes", get(list_app_processes::<S>))
        .route("/apps/id/{id}/http-status", get(http_status::<S>))
        .route("/external/fingerprint", post(fetch_fingerprint))
        .route("/metrics", get(get_metrics::<S>))
        .route("/api-keys", get(list_keys::<S>).post(create_key::<S>))
        .route("/api-keys/{id}", delete(revoke_key::<S>))
        .route(
            "/settings",
            get(settings::get::<S>).put(settings::update::<S>),
        )
        .route("/host", get(host::status::<S>))
        .route(
            "/dns/records",
            get(dns_records::list::<S>).post(dns_records::create::<S>),
        )
        .route(
            "/dns/records/{name}/{type}",
            axum::routing::put(dns_records::update::<S>).delete(dns_records::remove::<S>),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            audit::capture::<S>,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            require_api_key::<S>,
        ));

    let mcp_routes = Router::new()
        .route(
            "/mcp",
            post(mcp::handle)
                .get(mcp::unsupported)
                .delete(mcp::unsupported),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            require_api_key::<S>,
        ))
        .with_state(authenticated.clone().with_state(state.clone()));

    let api_routes = authenticated
        // These routes authenticate their first WebSocket frame before opening
        // a PTY or the Host's screen: a browser cannot put a Bearer header on
        // an upgrade.
        .route("/deploy/{id}", post(deployments::triggers::deliver::<S>))
        .route("/apps/id/{id}/terminal", get(terminal::upgrade::<S>))
        .route(
            "/virtual-machines/{id}/terminal",
            get(terminal::upgrade_environment::<S>),
        )
        .route("/host/screen", get(host::upgrade::<S>))
        .route("/host/terminal", get(terminal::upgrade_host::<S>))
        .with_state(state.clone())
        .merge(mcp_routes);

    let mut router = Router::new();
    if console.mode != ConsoleMode::Disabled {
        let account_routes = Router::new()
            .route("/account/status", get(account::status::<S>))
            .route("/account/setup/start", post(account::setup_start::<S>))
            .route("/account/setup/finish", post(account::setup_finish::<S>))
            .route("/account/login/start", post(account::login_start::<S>))
            .route("/account/login/finish", post(account::login_finish::<S>))
            .route("/account/logout", post(account::logout::<S>))
            .route("/account/recover", post(account::recover::<S>))
            .with_state(state.clone());
        router = router
            .merge(console::console_router())
            .merge(account_routes)
            .merge(source_callback_router(source::private_root()));
    }
    let router = router
        .merge(public_ca_router(tls::ca_cert_path()))
        .merge(api_routes)
        .layer(middleware::from_fn(logging::http_request_middleware));
    (router, state)
}

fn public_ca_router(path: std::path::PathBuf) -> Router {
    Router::new()
        .route("/ca.pem", get(public_ca_certificate))
        .with_state(path)
}

async fn public_ca_certificate(State(path): State<std::path::PathBuf>) -> Response {
    match std::fs::read(path) {
        Ok(ca) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/x-pem-file")
            .header(header::CACHE_CONTROL, "no-store")
            .body(Body::from(ca))
            .unwrap(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

/// The daemon answers, and whether every workload that should be up is. A
/// failed Application or database degrades the Host without making the
/// daemon unreachable, so the answer stays 200: login and the console read
/// any other status as a rejected key.
#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    version: &'static str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    failing: Vec<FailingWorkload>,
}

/// A workload that should be up and is not, named so the console can open it.
#[derive(Serialize)]
struct FailingWorkload {
    id: String,
    name: String,
    kind: &'static str,
}

async fn health<S: StateStore>(state: axum::extract::State<AppState<S>>) -> Json<HealthResponse> {
    // The live status the Application list shows, so the header and the
    // tables never disagree about what is down.
    let (degraded, failing) = match apps::list_applications(&state.store).await {
        Ok(records) => {
            let mut failing = Vec::new();
            for record in records {
                let app = observed(&state, record).await;
                if app.status == apps::STATUS_FAILED {
                    failing.push(FailingWorkload {
                        kind: if app.managed_postgres.is_some() {
                            "database"
                        } else {
                            "application"
                        },
                        id: app.id,
                        name: app.name,
                    });
                }
            }
            (!failing.is_empty(), failing)
        }
        Err(error) => {
            tracing::warn!(%error, "health could not read the Applications");
            (true, Vec::new())
        }
    };
    Json(HealthResponse {
        status: if degraded { "degraded" } else { "ok" },
        version: env!("CARGO_PKG_VERSION"),
        failing,
    })
}

async fn certificate_status() -> Response {
    match certificates::read_status(&file_store::state_dir().join("certificates")) {
        Ok(status) => Json(status).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorReport::plain("could not read certificate status")),
        )
            .into_response(),
    }
}

/// The ACME account public certificates are issued under, or `null` while
/// issuance is off. The daemon picks a change up within a minute.
async fn acme_settings() -> Response {
    match certificates::read_acme(&file_store::state_dir().join("certificates")) {
        Ok(settings) => Json(settings).into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorReport::plain(format!(
                "could not read the certificate settings: {error:#}"
            ))),
        )
            .into_response(),
    }
}

async fn save_acme_settings(Json(settings): Json<certificates::AcmeSettings>) -> Response {
    let dir = file_store::state_dir().join("certificates");
    if let Err(error) = certificates::write_acme(&dir, &settings) {
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorReport::plain(format!(
                "invalid certificate settings: {error:#}"
            ))),
        )
            .into_response();
    }
    acme_settings().await
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RenewalBody {
    hostname: Option<String>,
}

async fn renew_certificates<S: StateStore>(
    State(state): State<AppState<S>>,
    body: axum::body::Bytes,
) -> Response {
    let body = if body.iter().all(u8::is_ascii_whitespace) {
        RenewalBody::default()
    } else {
        match serde_json::from_slice::<RenewalBody>(&body) {
            Ok(body) => body,
            Err(error) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(ErrorReport::plain(format!(
                        "invalid renewal request: {error}"
                    ))),
                )
                    .into_response();
            }
        }
    };
    let suffix = match state.store.get_state("dns_suffix").await {
        Ok(suffix) => suffix,
        Err(error) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error),
    };
    let app_hostnames = match (&suffix, state.store.list_applications().await) {
        (Some(suffix), Ok(apps)) => certificates::public_hostnames(&apps, suffix),
        (None, Ok(_)) => std::collections::BTreeSet::new(),
        (_, Err(error)) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error),
    };
    let dir = file_store::state_dir().join("certificates");
    match certificates::request_renewal(
        &dir,
        body.hostname.as_deref(),
        app_hostnames,
        suffix.as_deref(),
    ) {
        Ok(hostnames) => {
            let mut event = audit::event(
                "configure",
                audit::Subject {
                    kind: "settings".into(),
                    id: "public-certificates".into(),
                    name: "Public certificates".into(),
                    available: None,
                },
                "completed",
                audit::actor(),
                "Certificate renewal requested.",
            );
            event.changes = Some(vec![audit::Change {
                setting: "renewal".into(),
                from: body
                    .hostname
                    .as_deref()
                    .map_or("every managed hostname".into(), str::to_ascii_lowercase),
                to: if hostnames.is_empty() {
                    "nothing queued".into()
                } else {
                    format!("queued {}", hostnames.join(", "))
                },
            }]);
            audit::record(&state, event).await;
            (
                StatusCode::ACCEPTED,
                Json(serde_json::json!({ "hostnames": hostnames })),
            )
                .into_response()
        }
        Err(error) => {
            let status = match error.downcast_ref::<certificates::RenewalRefused>() {
                Some(certificates::RenewalRefused::Disabled) => StatusCode::BAD_REQUEST,
                Some(certificates::RenewalRefused::UnknownHostname(_)) => StatusCode::NOT_FOUND,
                Some(certificates::RenewalRefused::Backoff { .. }) => StatusCode::TOO_MANY_REQUESTS,
                None => StatusCode::INTERNAL_SERVER_ERROR,
            };
            (status, Json(ErrorReport::plain(format!("{error:#}")))).into_response()
        }
    }
}

async fn remove_acme_settings() -> Response {
    match certificates::remove_acme(&file_store::state_dir().join("certificates")) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorReport::plain(format!(
                "could not remove the certificate settings: {error:#}"
            ))),
        )
            .into_response(),
    }
}

async fn source_credentials() -> Response {
    match source::list_credentials(&source::private_root()) {
        Ok(metadata) => Json(metadata).into_response(),
        Err(error) => source_error_response(error),
    }
}

async fn save_source_credential(Json(request): Json<source::CredentialRequest>) -> Response {
    match source::save_credential(&source::private_root(), request) {
        Ok(metadata) => (StatusCode::CREATED, Json(metadata)).into_response(),
        Err(error) => source_error_response(error),
    }
}

fn source_error_response(error: source::SourceError) -> Response {
    let status = if matches!(error, source::SourceError::Invalid(_)) {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    };
    error_response(status, &error)
}

async fn source_integrations() -> Response {
    let result = match source::connections::auth::integrations(&source::private_root()) {
        Ok(result) => Json(result).into_response(),
        Err(error) => source_error_response(error),
    };
    no_store(result)
}

async fn save_gitlab_integration(
    Json(request): Json<source::connections::auth::GitlabIntegrationRequest>,
) -> Response {
    match source::connections::auth::save_gitlab(&source::private_root(), request) {
        Ok(result) => Json(result).into_response(),
        Err(error) => source_error_response(error),
    }
}

async fn register_github_integration(
    Json(request): Json<source::connections::auth::GithubRegistrationRequest>,
) -> Response {
    match source::connections::auth::register_github(&source::private_root(), request) {
        Ok(result) => Json(result).into_response(),
        Err(error) => source_error_response(error),
    }
}

async fn start_source_authorization(
    Json(request): Json<source::connections::auth::AuthorizationRequest>,
) -> Response {
    match source::connections::auth::start(&source::private_root(), request) {
        Ok(result) => Json(result).into_response(),
        Err(error) => source_error_response(error),
    }
}

async fn complete_source_authorization(
    Json(request): Json<source::connections::auth::AuthorizationCompletion>,
) -> Response {
    match source::connections::auth::complete(&source::private_root(), request).await {
        Ok(result) => Json(result).into_response(),
        Err(error) => source_error_response(error),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelAuthorizationRequest {
    state: String,
}

async fn cancel_source_authorization(Json(request): Json<CancelAuthorizationRequest>) -> Response {
    match source::connections::auth::cancel(&source::private_root(), &request.state) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => source_error_response(error),
    }
}

async fn capture_source_authorization<S: StateStore>(
    State(state): State<AppState<S>>,
    request: Request,
    next: Next,
) -> Response {
    let (action, description) = match (request.method().as_str(), request.uri().path()) {
        ("PUT", "/source/integrations/gitlab") => ("configure", "Configure GitLab integration"),
        ("POST", "/source/integrations/github/register") => {
            ("configure", "Register GitHub integration")
        }
        ("POST", "/source/authorization/start") => ("authorize", "Start Git authorization"),
        ("POST", "/source/authorization/complete") => ("authorize", "Complete Git authorization"),
        ("POST", "/source/authorization/cancel") => ("cancel", "Cancel Git authorization"),
        _ => return next.run(request).await,
    };
    // The audit history records the operation, never its state, code or secrets.
    let mut event = audit::event(
        action,
        audit::Subject::new("git-provider", "git", "Git connections"),
        "pending",
        audit::actor(),
        description,
    );
    let retention = settings::audit_events_max_age(&state).await;
    if let Err(error) = state
        .audit
        .upsert(&state.store, event.clone(), retention)
        .await
    {
        return no_store(error_response(StatusCode::INTERNAL_SERVER_ERROR, &error));
    }
    let response = audit::EVENT_ID
        .scope(Some(event.id.clone()), next.run(request))
        .await;
    event.status = if response.status().is_success() {
        "completed"
    } else {
        "failed"
    }
    .into();
    event.started_at = Some(event.occurred_at.clone());
    let finished_at = audit::timestamp();
    event.finished_at = Some(finished_at.clone());
    event.updated_at = Some(finished_at);
    if !response.status().is_success() {
        event.error = Some(ErrorReport::plain("Git provider authorization failed"));
    }
    if let Err(error) = state.audit.upsert(&state.store, event, retention).await {
        tracing::warn!(%error, "could not record Git authorization event");
    }
    no_store(response)
}

fn no_store(mut response: Response) -> Response {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

fn source_callback_router(root: std::path::PathBuf) -> Router {
    Router::new()
        .route(
            "/source/authorization/callback",
            get(source_authorization_callback),
        )
        .with_state(root)
}

#[derive(Serialize)]
struct ProviderCallback {
    #[serde(rename = "type")]
    message_type: &'static str,
    state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    installation_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn parse_provider_callback(query: &str) -> Option<ProviderCallback> {
    if query.len() > 8192 {
        return None;
    }
    let mut url = reqwest::Url::parse("https://callback.invalid/").ok()?;
    url.set_query(Some(query));
    let mut values = std::collections::BTreeMap::new();
    for (key, value) in url.query_pairs() {
        if !matches!(key.as_ref(), "state" | "code" | "installation_id" | "error") {
            continue;
        }
        if values
            .insert(key.into_owned(), value.into_owned())
            .is_some()
        {
            return None;
        }
    }
    let state = values.remove("state")?;
    if state.is_empty() || state.len() > 256 || state.chars().any(char::is_control) {
        return None;
    }
    let code = values.remove("code");
    if code.as_deref().is_some_and(|code| {
        code.is_empty() || code.len() > 4096 || code.chars().any(char::is_control)
    }) {
        return None;
    }
    let error = values.remove("error");
    if error.as_deref().is_some_and(|error| {
        error.is_empty() || error.len() > 256 || error.chars().any(char::is_control)
    }) {
        return None;
    }
    let installation_id = match values.remove("installation_id") {
        Some(value) => Some(value.parse::<u64>().ok().filter(|id| *id != 0)?),
        None => None,
    };
    Some(ProviderCallback {
        message_type: "self-host-git-callback",
        state,
        code,
        installation_id,
        error,
    })
}

async fn source_authorization_callback(
    State(root): State<std::path::PathBuf>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
) -> Response {
    let Some(callback) = query.as_deref().and_then(parse_provider_callback) else {
        return denied_callback_page();
    };
    match source::connections::auth::callback_origin(&root, &callback.state) {
        Ok(origin) => provider_callback_page(&origin, &callback),
        Err(_) => denied_callback_page(),
    }
}

fn script_json<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value)
        .expect("callback data is serializable")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

fn provider_callback_page(origin: &str, callback: &ProviderCallback) -> Response {
    let nonce = format!("{:032x}", rand::random::<u128>());
    let payload = script_json(callback);
    let target_origin = script_json(&origin);
    callback_html_response(
        StatusCode::OK,
        format!(
            "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><title>Git connection</title><p id=\"message\">Confirming with self-host. Keep this window open; it will close automatically.</p><script nonce=\"{nonce}\">(() => {{ const message = {payload}; const origin = {target_origin}; if (!window.opener) {{ document.getElementById('message').textContent = 'Open Git connections in self-host and try again.'; return; }} window.opener.postMessage(message, origin); }})();</script></html>"
        ),
        &format!(
            "default-src 'none'; script-src 'nonce-{nonce}'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
        ),
    )
}

fn denied_callback_page() -> Response {
    callback_html_response(StatusCode::BAD_REQUEST,
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><title>Git connection</title><p>Git authorization could not be completed. Close this window and try again from self-host.</p></html>".into(),
        "default-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'")
}

fn callback_html_response(status: StatusCode, body: String, csp: &str) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .header("Referrer-Policy", "no-referrer")
        .header("Content-Security-Policy", csp)
        .header("X-Content-Type-Options", "nosniff")
        .body(Body::from(body))
        .unwrap()
}

#[derive(Deserialize)]
struct InspectGitRequest {
    git: source::GitSource,
    /// A deployed commit to list the changes since, for an update review.
    #[serde(default)]
    since: Option<String>,
}

async fn inspect_git_source(Json(request): Json<InspectGitRequest>) -> Response {
    match source::inspection::inspect(
        &source::private_root(),
        &request.git,
        request.since.as_deref(),
    )
    .await
    {
        Ok(result) => Json(result).into_response(),
        Err(error) => source_error_response(error),
    }
}

async fn source_connections() -> Response {
    match source::connections::list_connections(&source::private_root()) {
        Ok(result) => Json(result).into_response(),
        Err(error) => source_error_response(error),
    }
}

async fn save_source_connection(
    Json(request): Json<source::connections::ConnectionRequest>,
) -> Response {
    match source::connections::save_connection(&source::private_root(), request).await {
        Ok(result) => (StatusCode::CREATED, Json(result)).into_response(),
        Err(error) => source_error_response(error),
    }
}

async fn reconnect_source_connection(
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(request): Json<source::connections::ConnectionRequest>,
) -> Response {
    match source::connections::reconnect_connection(&source::private_root(), &id, request).await {
        Ok(result) => Json(result).into_response(),
        Err(error) => source_error_response(error),
    }
}

async fn delete_source_connection(
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    match source::connections::delete_connection(&source::private_root(), &id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => source_error_response(error),
    }
}

#[derive(Deserialize)]
struct RepositoryQuery {
    #[serde(default = "first_repository_page")]
    page: u32,
}

fn first_repository_page() -> u32 {
    1
}

async fn source_repositories(
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<RepositoryQuery>,
) -> Response {
    match source::connections::list_repositories(&source::private_root(), &id, query.page).await {
        Ok(result) => Json(result).into_response(),
        Err(error) => source_error_response(error),
    }
}

/// The metrics the daemon holds in memory (ADR-0020): per-Application
/// resource series, and what the Platform's own proxy and DNS have been
/// doing. Read-only, never an error: an Application with no sample yet
/// simply has an empty series.
async fn get_metrics<S: StateStore>(
    state: axum::extract::State<AppState<S>>,
) -> Json<metrics::MetricsSnapshot> {
    Json(state.metrics.snapshot())
}

#[derive(Serialize)]
struct BootstrapStatusResponse {
    initialized: bool,
    host_ip: Option<String>,
    /// The addresses currently published by the served Zone's wildcard.
    host_addresses: Vec<String>,
    dns_suffix: Option<String>,
    forwarders: Vec<std::net::Ipv4Addr>,
}

async fn bootstrap_status<S: StateStore>(
    state: axum::extract::State<AppState<S>>,
) -> Json<BootstrapStatusResponse> {
    let initialized = state.store.is_initialized().await.unwrap_or(false);

    let dns_suffix = if initialized {
        state.store.get_state("dns_suffix").await.ok().flatten()
    } else {
        None
    };

    let host_ip = if initialized {
        state.store.get_state("host_ip").await.ok().flatten()
    } else {
        None
    };

    let host_addresses = if initialized {
        state.dns_records.addresses().await
    } else {
        Vec::new()
    };

    Json(BootstrapStatusResponse {
        initialized,
        host_ip,
        host_addresses,
        dns_suffix,
        forwarders: if initialized {
            dns::FORWARDERS.to_vec()
        } else {
            Vec::new()
        },
    })
}

#[derive(Deserialize)]
struct DeployApplicationRequest {
    name: String,
    #[serde(default)]
    git: Option<source::GitSource>,
    #[serde(default)]
    source_revision: Option<String>,
    #[serde(default)]
    image: String,
    #[serde(default)]
    path: String,
    /// A Compose file, as the Operator wrote it (ADR-0014).
    #[serde(default)]
    compose: String,
    /// The Compose service and container port the Hostname routes to. Left
    /// out, the first service that publishes a port is the target.
    #[serde(default)]
    web_service: Option<String>,
    #[serde(default)]
    web_port: Option<u16>,
    #[serde(default)]
    hostname: Option<String>,
    /// Extra Hostnames the Application also answers on.
    #[serde(default)]
    aliases: Option<Vec<String>>,
    #[serde(default)]
    development: Option<DevelopmentApplicationRequest>,
    /// How the Application runs and whether it is published (ADR-0028).
    /// Left out, a container published on its Hostname, as before.
    #[serde(default)]
    runtime: Option<Runtime>,
    #[serde(default)]
    environment: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    publication: Option<Publication>,
    #[serde(default)]
    variable_delivery: Option<VariableDelivery>,
    #[serde(default)]
    route_rules: Option<Vec<crate::store::RouteRule>>,
    #[serde(default)]
    network_policy: Option<crate::store::NetworkPolicy>,
}

#[derive(Clone, Deserialize)]
struct DevelopmentApplicationRequest {
    image_id: String,
    tag: String,
    command: String,
    web_port: u16,
    #[serde(default)]
    persist_data: bool,
}

impl From<&DevelopmentApplicationRequest> for DevelopmentApplication {
    fn from(value: &DevelopmentApplicationRequest) -> Self {
        Self {
            image_id: value.image_id.clone(),
            tag: value.tag.clone(),
            command: value.command.clone(),
            web_port: value.web_port,
            persist_data: value.persist_data,
        }
    }
}

#[derive(Deserialize)]
struct UpdateApplicationRequest {
    #[serde(default)]
    git: Option<source::GitSource>,
    #[serde(default)]
    refresh_source: bool,
    #[serde(default)]
    source_revision: Option<String>,
    #[serde(default)]
    expected_git_revision: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    image: Option<String>,
    #[serde(default)]
    hostname: Option<String>,
    #[serde(default)]
    aliases: Option<Vec<String>>,
    #[serde(default)]
    compose: Option<String>,
    #[serde(default)]
    web_service: Option<String>,
    #[serde(default)]
    web_port: Option<u16>,
    #[serde(default)]
    development: Option<DevelopmentApplicationRequest>,
    /// Pull newer images before redeploying. Without it, the Platform setting
    /// decides.
    #[serde(default)]
    pull: Option<bool>,
    /// A native Runtime is refused, and Publication cannot change after
    /// creation (ADR-0028); `variable_delivery` may be switched either way.
    #[serde(default)]
    runtime: Option<Runtime>,
    #[serde(default)]
    publication: Option<Publication>,
    #[serde(default)]
    variable_delivery: Option<VariableDelivery>,
    #[serde(default)]
    route_rules: Option<Vec<crate::store::RouteRule>>,
    #[serde(default)]
    network_policy: Option<crate::store::NetworkPolicy>,
}

/// A route-only edit. A field left out keeps what is saved; `[]` clears it,
/// and a `null` `rewrite_host` hands the choice back to the setting.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateRoutesRequest {
    #[serde(default)]
    aliases: Option<Vec<String>>,
    #[serde(default)]
    route_rules: Option<Vec<crate::store::RouteRule>>,
    #[serde(default, deserialize_with = "settings::present")]
    rewrite_host: Option<Option<bool>>,
    #[serde(default)]
    redirects: Option<Vec<crate::store::RedirectRule>>,
}

/// One container or native slot of an Application, as its runtime sees it right now.
#[derive(Serialize)]
struct ServiceStateResponse {
    service: String,
    container: String,
    state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    exit_code: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    restarts: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    health: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    slot: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    uptime_seconds: Option<u64>,
}

impl From<apps::ServiceState> for ServiceStateResponse {
    fn from(s: apps::ServiceState) -> Self {
        Self {
            service: s.service,
            container: s.container,
            state: s.state,
            exit_code: s.exit_code,
            restarts: s.restarts,
            health: s.health,
            slot: s.slot,
            pid: s.pid,
            uptime_seconds: s.uptime_seconds,
        }
    }
}

#[derive(Serialize)]
struct ApplicationResponse {
    id: String,
    name: String,
    hostname: String,
    aliases: Vec<String>,
    image: String,
    status: String,
    source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    git: Option<source::GitSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    git_build: Option<source::GitBuild>,
    /// Present when `status` is `failed`, so the console can say why.
    #[serde(skip_serializing_if = "Option::is_none")]
    last_error: Option<ErrorReport>,
    /// How many times the containers restarted, summed, when there is a
    /// container to ask about. The console has no metrics to show, but this
    /// much says whether an Application is settled or flapping.
    #[serde(skip_serializing_if = "Option::is_none")]
    restarts: Option<u32>,
    /// The Compose definition, for a Compose Application.
    #[serde(skip_serializing_if = "Option::is_none")]
    compose: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    web_service: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    web_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    development: Option<DevelopmentApplicationResponse>,
    /// Always present (ADR-0028). A row written before the fields existed
    /// reads as a container, published, broadcasting its Variables.
    runtime: Runtime,
    publication: Publication,
    variable_delivery: VariableDelivery,
    route_rules: Vec<crate::store::RouteRule>,
    redirects: Vec<crate::store::RedirectRule>,
    rewrite_host: Option<bool>,
    network_policy: crate::store::NetworkPolicy,
    #[serde(skip_serializing_if = "Option::is_none")]
    managed_postgres: Option<postgres::Database>,
    /// Every container of the Application and its state. Empty until Docker
    /// has been asked.
    #[serde(default)]
    services: Vec<ServiceStateResponse>,
    readiness: deployments::readiness::Readiness,
    /// The task carrying the action out, on a `202`. Its id is the event's.
    #[serde(skip_serializing_if = "Option::is_none")]
    task_id: Option<String>,
}

#[derive(Serialize)]
struct DevelopmentApplicationResponse {
    image_id: String,
    tag: String,
    command: String,
    web_port: u16,
    persist_data: bool,
}

impl From<DevelopmentApplication> for DevelopmentApplicationResponse {
    fn from(value: DevelopmentApplication) -> Self {
        Self {
            image_id: value.image_id,
            tag: value.tag,
            command: value.command,
            web_port: value.web_port,
            persist_data: value.persist_data,
        }
    }
}

impl From<apps::ApplicationRecord> for ApplicationResponse {
    fn from(app: apps::ApplicationRecord) -> Self {
        Self {
            id: app.id,
            name: app.name,
            hostname: app.hostname,
            aliases: app.aliases,
            image: app.image,
            status: app.status,
            source: app.source,
            git: app.git,
            git_build: app.git_build,
            last_error: app.last_error,
            restarts: None,
            compose: app.compose,
            web_service: app.web_service,
            web_port: app.web_port,
            development: app.development.map(Into::into),
            runtime: app.runtime,
            publication: app.publication,
            variable_delivery: app.variable_delivery,
            route_rules: app.route_rules,
            redirects: app.redirects,
            rewrite_host: app.rewrite_host,
            network_policy: app.network_policy,
            managed_postgres: None,
            services: Vec::new(),
            readiness: deployments::readiness::Readiness::Unknown,
            task_id: None,
        }
    }
}

/// The Application as the console sees it: the row, checked against what
/// Docker is actually running. A runtime that cannot answer leaves the
/// status as recorded and the services as `missing`.
async fn observed<S: StateStore>(
    state: &AppState<S>,
    mut app: apps::ApplicationRecord,
) -> ApplicationResponse {
    let services = if app.runtime.is_external() {
        Vec::new()
    } else if matches!(app.runtime, Runtime::Native(_)) {
        native::lifecycle::service_states(state.native.as_ref(), &app).await
    } else if let Some(serving) = apps::serving_definition(&state.store, &app).await {
        apps::service_states(state.docker.as_ref(), &serving).await
    } else {
        app.status = apps::STATUS_FAILED.into();
        Vec::new()
    };
    let (status, last_error) = apps::live_status(&app, &services);
    let restarts = services
        .iter()
        .filter_map(|s| s.restarts)
        .reduce(|a, b| a + b);
    let managed_postgres = postgres::metadata(&state.store, &app.id)
        .await
        .ok()
        .flatten();
    ApplicationResponse {
        managed_postgres,
        status,
        last_error,
        restarts,
        readiness: if app.status == apps::STATUS_STOPPED {
            deployments::readiness::Readiness::Unknown
        } else if app.status == apps::STATUS_FAILED {
            deployments::readiness::Readiness::Failed
        } else {
            deployments::readiness::observed(&services)
        },
        services: services.into_iter().map(Into::into).collect(),
        ..ApplicationResponse::from(app)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HttpReadiness {
    Responding,
    Error,
    Unreachable,
    Unknown,
}

impl From<HttpReadiness> for String {
    fn from(value: HttpReadiness) -> Self {
        match value {
            HttpReadiness::Responding => "responding",
            HttpReadiness::Error => "error",
            HttpReadiness::Unreachable => "unreachable",
            HttpReadiness::Unknown => "unknown",
        }
        .into()
    }
}

/// Probe the configured Web Target with a short timeout. Any HTTP response,
/// including 401 or 404, proves that an HTTP server answered.
async fn http_readiness(
    app: &apps::ApplicationRecord,
    services: &[apps::ServiceState],
) -> HttpReadiness {
    if let Runtime::External(definition) = &app.runtime {
        return external_readiness(app, definition).await;
    }
    let target_service = if matches!(app.runtime, Runtime::Native(_)) {
        native::lifecycle::SERVICE.into()
    } else {
        app.web_service
            .clone()
            .or_else(|| {
                app.compose
                    .as_deref()
                    .and_then(|compose| compose_app::ComposeDefinition::parse(compose).ok())
                    .and_then(|definition| definition.web_target(None, None).ok())
                    .map(|target| target.service)
            })
            .unwrap_or_else(|| "app".into())
    };
    if app.status != apps::STATUS_RUNNING
        || app.web_target_port.is_none()
        || services
            .iter()
            .find(|service| target_service == service.service)
            .is_none_or(|service| service.state != "running")
    {
        return HttpReadiness::Unknown;
    }

    let port = app.web_target_port.expect("checked above");
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let client = match reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_millis(500))
        .timeout(std::time::Duration::from_secs(2))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
    {
        Ok(client) => client,
        Err(_) => return HttpReadiness::Unknown,
    };
    match client
        .get(format!("http://127.0.0.1:{port}/"))
        .header(reqwest::header::HOST, &app.hostname)
        .send()
        .await
    {
        Ok(response) if response.status().is_server_error() => HttpReadiness::Error,
        Ok(_) => HttpReadiness::Responding,
        Err(_) => HttpReadiness::Unreachable,
    }
}

async fn external_readiness(
    app: &apps::ApplicationRecord,
    definition: &store::ExternalDefinition,
) -> HttpReadiness {
    if app.status != apps::STATUS_RUNNING {
        return HttpReadiness::Unknown;
    }
    let Ok(upstream) = external::parse(definition) else {
        return HttpReadiness::Unknown;
    };
    match proxy::probe(&upstream, &app.hostname, std::time::Duration::from_secs(3)).await {
        Ok(status) if status >= 500 => HttpReadiness::Error,
        Ok(_) => HttpReadiness::Responding,
        Err(_) => HttpReadiness::Unreachable,
    }
}

#[cfg(test)]
mod account_tests;
#[cfg(test)]
mod agent_tests;

#[cfg(test)]
mod http_readiness_tests {
    use super::*;
    use std::net::SocketAddr;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn app(port: u16) -> apps::ApplicationRecord {
        apps::ApplicationRecord {
            id: "test".into(),
            name: "test".into(),
            hostname: "test.home.lan".into(),
            aliases: vec![],
            image: "nginx".into(),
            status: apps::STATUS_RUNNING.into(),
            source: "image".into(),
            git: None,
            git_build: None,
            last_error: None,
            compose: None,
            web_service: None,
            web_port: None,
            web_target_port: Some(port),
            development: None,
            runtime: Default::default(),
            publication: Default::default(),
            variable_delivery: VariableDelivery::Referenced,
            route_rules: Vec::new(),
            redirects: Vec::new(),
            rewrite_host: None,
            network_policy: Default::default(),
        }
    }

    fn service() -> apps::ServiceState {
        apps::ServiceState {
            service: "app".into(),
            container: "test".into(),
            state: "running".into(),
            exit_code: Some(0),
            restarts: Some(0),
            health: None,
            slot: None,
            pid: None,
            uptime_seconds: None,
        }
    }

    #[tokio::test]
    async fn selected_web_target_responds_despite_an_exited_sidecar() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut socket, _): (tokio::net::TcpStream, SocketAddr) =
                listener.accept().await.unwrap();
            socket
                .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        });
        let mut record = app(port);
        record.source = apps::SOURCE_COMPOSE.into();
        record.web_service = Some("web".into());
        let mut web = service();
        web.service = "web".into();
        let mut sidecar = service();
        sidecar.service = "setup".into();
        sidecar.state = "exited".into();
        assert_eq!(
            http_readiness(&record, &[web, sidecar]).await,
            HttpReadiness::Responding
        );
    }

    #[tokio::test]
    async fn a_native_web_target_is_probed_through_its_main_service() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        });
        let mut record = app(port);
        record.source = apps::SOURCE_NATIVE.into();
        record.runtime = Runtime::Native(
            serde_json::from_value(serde_json::json!({"command": ["serve"], "port": port}))
                .unwrap(),
        );
        let mut main = service();
        main.service = native::lifecycle::SERVICE.into();
        assert_eq!(
            http_readiness(&record, &[main]).await,
            HttpReadiness::Responding
        );
    }

    #[tokio::test]
    async fn redirect_is_not_followed_and_host_header_identifies_application() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 1024];
            let size = socket.read(&mut request).await.unwrap();
            let request = String::from_utf8_lossy(&request[..size]);
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("host: test.home.lan\r\n")
            );
            socket
                .write_all(b"HTTP/1.1 302 Found\r\nLocation: /login\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        });
        assert_eq!(
            http_readiness(&app(port), &[service()]).await,
            HttpReadiness::Responding
        );
        task.await.unwrap();
    }

    #[tokio::test]
    async fn server_error_is_reported_separately() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket
                .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        });
        assert_eq!(
            http_readiness(&app(port), &[service()]).await,
            HttpReadiness::Error
        );
    }

    #[tokio::test]
    async fn connection_failure_is_unreachable() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        assert_eq!(
            http_readiness(&app(port), &[service()]).await,
            HttpReadiness::Unreachable
        );
    }

    #[tokio::test]
    async fn a_server_that_does_not_answer_is_unreachable_after_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        });
        assert_eq!(
            http_readiness(&app(port), &[service()]).await,
            HttpReadiness::Unreachable
        );
    }

    #[tokio::test]
    async fn stopped_container_is_unknown_without_a_probe() {
        let mut stopped = service();
        stopped.state = "exited".into();
        assert_eq!(
            http_readiness(&app(1), &[stopped]).await,
            HttpReadiness::Unknown
        );
    }
}

#[derive(Deserialize)]
struct InspectComposeRequest {
    compose: String,
}

#[derive(Serialize)]
struct InspectedPort {
    host: Option<u16>,
    container: u16,
}

#[derive(Serialize)]
struct InspectedVolume {
    source: String,
    target: String,
    /// `named`, `data`, `host` or `anonymous`; see docs/compose-applications.md.
    kind: &'static str,
    /// For `data`, the path under the Application's directory.
    #[serde(skip_serializing_if = "Option::is_none")]
    data_path: Option<String>,
}

#[derive(Serialize)]
struct InspectedService {
    name: String,
    image: String,
    /// What the file says to run, when it overrides the image's command.
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<String>,
    ports: Vec<InspectedPort>,
    volumes: Vec<InspectedVolume>,
}

/// What a Compose file declares, before anything is deployed: the services,
/// their images and the ports they publish, plus the web target the Platform
/// would pick on its own. The console reads this as the Operator types, so
/// the web service and port are chosen from a list instead of typed by hand.
#[derive(Serialize)]
struct InspectComposeResponse {
    services: Vec<InspectedService>,
    web_service: Option<String>,
    web_port: Option<u16>,
}

async fn inspect_compose(Json(body): Json<InspectComposeRequest>) -> Response {
    let definition = match compose_app::ComposeDefinition::parse(&body.compose) {
        Ok(d) => d,
        Err(e) => return deploy_error_response(DeployError::InvalidCompose(e)),
    };
    let target = definition.web_target(None, None).ok();
    let services = definition
        .services
        .iter()
        .map(|s| InspectedService {
            name: s.name.clone(),
            image: s.image.clone(),
            command: s.command(),
            ports: s
                .ports
                .iter()
                .map(|p| InspectedPort {
                    host: p.host,
                    container: p.container,
                })
                .collect(),
            volumes: s
                .mounts
                .iter()
                .map(|m| InspectedVolume {
                    source: m.source.clone(),
                    target: m.target.clone(),
                    kind: match m.kind {
                        compose_app::MountKind::Named => "named",
                        compose_app::MountKind::Data => "data",
                        compose_app::MountKind::Host => "host",
                        compose_app::MountKind::Anonymous => "anonymous",
                    },
                    data_path: m.data_path.clone(),
                })
                .collect(),
        })
        .collect();
    (
        StatusCode::OK,
        Json(InspectComposeResponse {
            services,
            web_service: target.as_ref().map(|t| t.service.clone()),
            web_port: target.map(|t| t.port),
        }),
    )
        .into_response()
}

/// Saves an edit and redeploys. Addressed by id, not name, because the name is
/// exactly what an edit may be changing.
async fn update_app<S: StateStore>(
    state: axum::extract::State<AppState<S>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(body): Json<UpdateApplicationRequest>,
) -> Response {
    let current = match apps::get_application(&state.store, &id).await {
        Ok(app) => app,
        Err(error) => return deploy_error_response(error),
    };
    if !audit::allows(auth::Scope::Host) {
        let current_mounts = host_mounts(current.compose.as_deref().unwrap_or_default());
        let reaches_host = if matches!(body.runtime, Some(Runtime::Native(_))) {
            Some("a native runtime")
        } else if current.runtime.is_external()
            || matches!(body.runtime, Some(Runtime::External(_)))
        {
            Some("an External Application")
        } else if current.git.is_some() || body.git.is_some() {
            Some("a Git source")
        } else if body.compose.as_deref().is_some_and(|compose| {
            match (host_mounts(compose), &current_mounts) {
                (Some(next), Some(current)) => !next.is_subset(current),
                _ => true,
            }
        }) {
            Some("a Host mount")
        } else {
            None
        };
        if let Some(reason) = reaches_host {
            return needs_host(reason);
        }
    }
    match postgres::metadata(&state.store, &id).await {
        Ok(Some(_)) => return postgres::api::failure(postgres::Error::Conflict("Use the managed PostgreSQL controls; its version, storage and credentials cannot be replaced through Application configuration".into())),
        Err(error) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error),
        _ => {}
    }
    if current.git.is_some() {
        let source = body.git.unwrap_or_else(|| current.git.clone().unwrap());
        let _namespace = state.dns_records.lock_namespace().await;
        let update = apps::ApplicationUpdate {
            name: body.name,
            image: body.image,
            hostname: body.hostname,
            aliases: body.aliases,
            compose: body.compose,
            web_service: body.web_service,
            web_port: body.web_port,
            development: body.development.as_ref().map(Into::into),
            pull: false,
            runtime: body.runtime,
            publication: body.publication,
            variable_delivery: body.variable_delivery,
            route_rules: body.route_rules,
            network_policy: body.network_policy,
        };
        return match apps::prepare_git_update_reviewed(
            &state.store,
            current,
            source,
            body.refresh_source,
            update,
            body.source_revision,
            body.expected_git_revision,
        )
        .await
        {
            Ok(pending) => accept_git_deploy(&state, pending, "configure").await,
            Err(error) => deploy_error_response(error),
        };
    }
    if body.git.is_some()
        || body.refresh_source
        || body.source_revision.is_some()
        || body.expected_git_revision.is_some()
    {
        return source_error_response(source::SourceError::Invalid(
            "Git source updates require an existing Git Application".into(),
        ));
    }
    if body.development.is_some()
        && current.development.is_none()
        && (current.compose.is_none() || body.compose.is_some())
    {
        return deploy_error_response(apps::DeployError::InvalidDevelopment(
            "explicit conversion is available only for an existing Compose application without a Compose file in this request".into(),
        ));
    }
    if current.development.is_some()
        && (body.image.is_some()
            || body.compose.is_some()
            || body.web_service.is_some()
            || body.web_port.is_some())
    {
        return deploy_error_response(apps::DeployError::InvalidDevelopment(
            "development settings include the image and web target; do not send image, Compose, web service, or web port separately".into(),
        ));
    }
    let development = match body.development.as_ref() {
        Some(request) => {
            match validate_development_image(&state, request, current.development.as_ref()).await {
                Ok(settings) => Some(settings),
                Err(error) => return deploy_error_response(error),
            }
        }
        None => None,
    };
    let pull = match body.pull {
        Some(pull) => pull,
        None => settings::pull_newer_images(&state).await,
    };
    let namespace = state.dns_records.lock_namespace().await;
    let prepared = apps::prepare_update(
        &state.store,
        &id,
        apps::ApplicationUpdate {
            name: body.name,
            image: body.image,
            hostname: body.hostname,
            aliases: body.aliases,
            compose: body.compose,
            web_service: body.web_service,
            web_port: body.web_port,
            development,
            pull,
            runtime: body.runtime,
            publication: body.publication,
            variable_delivery: body.variable_delivery,
            route_rules: body.route_rules,
            network_policy: body.network_policy,
        },
    )
    .await;
    let response = match prepared {
        Ok(pending) => accept_deploy(&state, pending, "configure").await,
        Err(e) => deploy_error_response(e),
    };
    drop(namespace);
    response
}

/// Rewrites where an Application answers, its aliases and path rules, and
/// nothing else. A Git Application is not rebuilt and an image is not pulled:
/// the route table is the only thing that changes.
async fn update_routes<S: StateStore>(
    state: axum::extract::State<AppState<S>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(body): Json<UpdateRoutesRequest>,
) -> Response {
    let namespace = state.dns_records.lock_namespace().await;
    let response = match apps::prepare_routes(
        &state.store,
        &id,
        body.aliases,
        body.route_rules,
        body.rewrite_host,
        body.redirects,
    )
    .await
    {
        Ok(pending) => accept_deploy(&state, pending, "configure").await,
        Err(error) => deploy_error_response(error),
    };
    drop(namespace);
    response
}

/// Answers with the `pending` row and hands the deploy to the scheduler. A
/// `docker pull` of a large image takes minutes, and holding the request open
/// for it leaves the console with nothing to show.
///
/// A deploy with no Docker work — a rename — is already done, and says so with
/// a plain `200`.
async fn accept_git_deploy<S: StateStore>(
    state: &AppState<S>,
    pending: apps::PendingGitDeploy,
    action: &'static str,
) -> Response {
    let mut body = ApplicationResponse::from(pending.record.clone());
    let subject = audit::Subject::new(
        "application",
        pending.record.id.clone(),
        pending.record.name.clone(),
    );
    match tasks::enqueue(
        state,
        action,
        subject,
        tasks::Work::BuildGitApplication {
            pending: Box::new(pending),
        },
    )
    .await
    {
        Ok(task_id) => {
            body.task_id = Some(task_id);
            (StatusCode::ACCEPTED, Json(body)).into_response()
        }
        Err(error) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &error),
    }
}

async fn accept_deploy<S: StateStore>(
    state: &AppState<S>,
    pending: apps::PendingDeploy,
    action: &'static str,
) -> Response {
    let mut body = ApplicationResponse::from(pending.record.clone());

    // A settled deploy is only a route rewrite — fast enough to finish before
    // answering, so the caller's next request already sees the new Hostname.
    if pending.is_settled() {
        return match apps::finish_deploy(
            &state.store,
            state.docker.as_ref(),
            state.routes.as_ref(),
            pending,
        )
        .await
        {
            Ok(_) => (StatusCode::OK, Json(body)).into_response(),
            Err(e) => deploy_error_response(e),
        };
    }

    let subject = audit::Subject::new(
        "application",
        pending.record.id.clone(),
        pending.record.name.clone(),
    );
    match tasks::enqueue(
        state,
        action,
        subject,
        tasks::Work::DeployApplication {
            pending: Box::new(pending),
        },
    )
    .await
    {
        Ok(task_id) => {
            body.task_id = Some(task_id);
            (StatusCode::ACCEPTED, Json(body)).into_response()
        }
        Err(e) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

async fn get_app<S: StateStore>(
    state: axum::extract::State<AppState<S>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<SlotQuery>,
) -> Response {
    let app = match apps::get_application(&state.store, &id).await {
        Ok(app) => app,
        Err(e) => return deploy_error_response(e),
    };
    if let Some(slot) = query.slot
        && let Err(error) = native::lifecycle::validate_slot_target(&app, Some(slot))
    {
        return deploy_error_response(DeployError::InvalidNative(error.to_string()));
    }
    let mut response = observed(&state, app).await;
    if let Some(slot) = query.slot {
        response
            .services
            .retain(|service| service.slot.is_none_or(|own| own == slot));
    }
    (StatusCode::OK, Json(response)).into_response()
}

#[derive(Deserialize, Default)]
struct SlotQuery {
    slot: Option<u32>,
}

#[derive(Deserialize, Default)]
struct SlotRequest {
    slot: Option<u32>,
}

fn resolve_slot(query: Option<u32>, body: Option<u32>) -> Result<Option<u32>, &'static str> {
    match (query, body) {
        (Some(a), Some(b)) if a != b => {
            Err("query parameter 'slot' and request body 'slot' do not match")
        }
        (Some(s), _) | (_, Some(s)) => Ok(Some(s)),
        (None, None) => Ok(None),
    }
}

/// Start, stop and restart act on what is already deployed. Each answers
/// `202` with the Application as it stands now and the task that changes it.
async fn start_app<S: StateStore>(
    state: axum::extract::State<AppState<S>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<SlotQuery>,
    body: axum::body::Bytes,
) -> Response {
    let request = if body.is_empty() {
        SlotRequest::default()
    } else {
        match serde_json::from_slice::<SlotRequest>(&body) {
            Ok(request) => request,
            Err(error) => return error_response(StatusCode::BAD_REQUEST, &error),
        }
    };
    let slot = match resolve_slot(query.slot, request.slot) {
        Ok(slot) => slot,
        Err(message) => {
            return (StatusCode::BAD_REQUEST, Json(ErrorReport::plain(message))).into_response();
        }
    };
    lifecycle_response(&state, "start", id, slot, |id| {
        tasks::Work::StartApplication { id, slot }
    })
    .await
}

async fn stop_app<S: StateStore>(
    state: axum::extract::State<AppState<S>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<SlotQuery>,
    body: axum::body::Bytes,
) -> Response {
    let request = if body.is_empty() {
        SlotRequest::default()
    } else {
        match serde_json::from_slice::<SlotRequest>(&body) {
            Ok(request) => request,
            Err(error) => return error_response(StatusCode::BAD_REQUEST, &error),
        }
    };
    let slot = match resolve_slot(query.slot, request.slot) {
        Ok(slot) => slot,
        Err(message) => {
            return (StatusCode::BAD_REQUEST, Json(ErrorReport::plain(message))).into_response();
        }
    };
    lifecycle_response(&state, "stop", id, slot, |id| {
        tasks::Work::StopApplication { id, slot }
    })
    .await
}

/// What a restart may say. Without `pull`, the Platform setting decides.
#[derive(Deserialize, Default)]
struct RestartRequest {
    pull: Option<bool>,
    slot: Option<u32>,
}

async fn restart_app<S: StateStore>(
    state: axum::extract::State<AppState<S>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<SlotQuery>,
    body: axum::body::Bytes,
) -> Response {
    // No body at all is how the CLI asks, and it means the same as `{}`.
    let request = if body.is_empty() {
        RestartRequest::default()
    } else {
        match serde_json::from_slice::<RestartRequest>(&body) {
            Ok(request) => request,
            Err(error) => return error_response(StatusCode::BAD_REQUEST, &error),
        }
    };
    let slot = match resolve_slot(query.slot, request.slot) {
        Ok(slot) => slot,
        Err(message) => {
            return (StatusCode::BAD_REQUEST, Json(ErrorReport::plain(message))).into_response();
        }
    };
    let pull = match request.pull {
        Some(pull) => pull,
        None => settings::pull_newer_images(&state).await,
    };
    lifecycle_response(&state, "restart", id, slot, |id| {
        tasks::Work::RestartApplication { id, pull, slot }
    })
    .await
}

async fn lifecycle_response<S: StateStore>(
    state: &AppState<S>,
    action: &'static str,
    id: String,
    slot: Option<u32>,
    job: impl FnOnce(String) -> tasks::Work,
) -> Response {
    let app = match apps::get_application(&state.store, &id).await {
        Ok(app) => app,
        Err(e) => return deploy_error_response(e),
    };
    if slot.is_some()
        && let Err(error) = native::lifecycle::validate_slot_target(&app, slot)
    {
        return deploy_error_response(DeployError::InvalidNative(error.to_string()));
    }
    let subject = audit::Subject::new("application", app.id.clone(), app.name.clone());
    match tasks::enqueue(state, action, subject, job(id)).await {
        Ok(task_id) => {
            let mut body = observed(state, app).await;
            body.task_id = Some(task_id);
            (StatusCode::ACCEPTED, Json(body)).into_response()
        }
        Err(e) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

async fn deploy_app<S: StateStore>(
    state: axum::extract::State<AppState<S>>,
    Json(body): Json<DeployApplicationRequest>,
) -> Response {
    let is_native = matches!(body.runtime, Some(Runtime::Native(_)));
    let is_external = matches!(body.runtime, Some(Runtime::External(_)));
    let reaches_host = if is_native {
        Some("a native runtime")
    } else if is_external {
        Some("an External Application")
    } else if body.git.is_some() {
        Some("a Git source")
    } else if !body.path.is_empty() {
        Some("a Host path")
    } else if host_mounts(&body.compose).is_none_or(|mounts| !mounts.is_empty()) {
        Some("a Host mount")
    } else {
        None
    };
    if let Some(reason) = reaches_host
        && !audit::allows(auth::Scope::Host)
    {
        return needs_host(reason);
    }
    let options = apps::DeployOptions {
        hostname: body.hostname,
        aliases: body.aliases,
        runtime: body.runtime,
        publication: body.publication,
        variable_delivery: body.variable_delivery,
        route_rules: body.route_rules,
        network_policy: body.network_policy,
    };

    if is_native && body.git.is_none() {
        if body.source_revision.is_some()
            || !body.image.is_empty()
            || !body.path.is_empty()
            || !body.compose.is_empty()
            || body.development.is_some()
            || body.web_service.is_some()
            || body.web_port.is_some()
        {
            return deploy_error_response(DeployError::InvalidNative(
                "native Runtime accepts no image, path, Compose file or container Web Target"
                    .into(),
            ));
        }
        let _namespace = state.dns_records.lock_namespace().await;
        return match apps::prepare_deploy_native(
            &state.store,
            &body.name,
            options,
            body.environment.into_iter().collect(),
        )
        .await
        {
            Ok(pending) => accept_deploy(&state, pending, "create").await,
            Err(error) => deploy_error_response(error),
        };
    }
    if is_external {
        if body.git.is_some()
            || body.source_revision.is_some()
            || !body.image.is_empty()
            || !body.path.is_empty()
            || !body.compose.is_empty()
            || body.development.is_some()
            || body.web_service.is_some()
            || body.web_port.is_some()
            || !body.environment.is_empty()
        {
            return deploy_error_response(DeployError::InvalidExternal(
                "the external Runtime accepts no image, path, Compose file, Git source, Web Target or environment"
                    .into(),
            ));
        }
        let _namespace = state.dns_records.lock_namespace().await;
        return match apps::prepare_deploy_external(&state.store, &body.name, options).await {
            Ok(pending) => accept_deploy(&state, pending, "create").await,
            Err(error) => deploy_error_response(error),
        };
    }
    if !body.environment.is_empty() && !is_native {
        return deploy_error_response(DeployError::InvalidNative("environment on create requires native Runtime; use Application Variables for containers".into()));
    }
    if let Some(source) = body.git {
        if is_native
            && let Err(error) = native::lifecycle::validate_new_environment(
                &body
                    .environment
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect::<Vec<_>>(),
            )
        {
            return deploy_error_response(DeployError::InvalidNative(error.to_string()));
        }
        if !body.image.is_empty()
            || !body.path.is_empty()
            || !body.compose.is_empty()
            || body.development.is_some()
        {
            return source_error_response(source::SourceError::Invalid("send a Git source without an image, Host path, inline Compose or development definition".into()));
        }
        let _namespace = state.dns_records.lock_namespace().await;
        return match apps::prepare_git_create_reviewed(
            &state.store,
            &body.name,
            source,
            body.web_service,
            body.web_port,
            options,
            body.source_revision,
        )
        .await
        {
            Ok(pending) => {
                for (key, value) in body.environment {
                    if let Err(error) = state.store.set_env(&pending.record.id, &key, &value).await
                    {
                        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error);
                    }
                }
                accept_git_deploy(&state, pending, "create").await
            }
            Err(error) => deploy_error_response(error),
        };
    }
    if body.source_revision.is_some() {
        return source_error_response(source::SourceError::Invalid(
            "a reviewed source revision requires a Git source".into(),
        ));
    }
    let development = match body.development.as_ref() {
        Some(request) => match validate_development_image(&state, request, None).await {
            Ok(settings) => Some(settings),
            Err(error) => return deploy_error_response(error),
        },
        None => None,
    };
    let namespace = state.dns_records.lock_namespace().await;
    let prepared = match (
        &body.image[..],
        &body.path[..],
        &body.compose[..],
        development,
    ) {
        ("", "", "", Some(settings)) => {
            apps::prepare_deploy_from_development(&state.store, &body.name, settings, options).await
        }
        ("", "", "", None) => Err(apps::DeployError::MissingImage),
        (image, "", "", None) => {
            apps::prepare_deploy_from_image(&state.store, &body.name, image, body.web_port, options)
                .await
        }
        ("", path, "", None) => {
            apps::prepare_deploy_from_path(&state.store, &body.name, path, options).await
        }
        ("", "", compose, None) => {
            apps::prepare_deploy_from_compose(
                &state.store,
                &body.name,
                compose,
                body.web_service.as_deref(),
                body.web_port,
                options,
            )
            .await
        }
        _ => Err(apps::DeployError::InvalidDevelopment(
            "send either development settings or an image, path, or Compose definition".into(),
        )),
    };

    let response = match prepared {
        Ok(pending) => accept_deploy(&state, pending, "create").await,
        Err(err) => deploy_error_response(err),
    };
    drop(namespace);
    response
}

/// A saved Application may keep an older tag after a later build changes the
/// image record. Reusing that exact persisted tag remains valid; selecting any
/// other tag must name a currently successful build.
async fn validate_development_image<S: StateStore>(
    state: &AppState<S>,
    request: &DevelopmentApplicationRequest,
    current: Option<&DevelopmentApplication>,
) -> Result<DevelopmentApplication, apps::DeployError> {
    let settings = DevelopmentApplication::from(request);
    if current.is_some_and(|saved| saved.image_id == settings.image_id && saved.tag == settings.tag)
    {
        return Ok(settings);
    }
    match custom_images::ready_image(state, &settings.image_id, &settings.tag).await {
        Ok(Some(_)) => Ok(settings),
        Ok(None) => Err(apps::DeployError::InvalidDevelopment(
            "select a successful custom image build".into(),
        )),
        Err(error) => Err(apps::DeployError::InvalidDevelopment(format!(
            "could not read custom images: {error}"
        ))),
    }
}

async fn list_apps<S: StateStore>(state: axum::extract::State<AppState<S>>) -> Response {
    match apps::list_applications(&state.store).await {
        Ok(apps) => {
            let mut body = Vec::with_capacity(apps.len());
            for app in apps {
                body.push(observed(&state, app).await);
            }
            (StatusCode::OK, Json(body)).into_response()
        }
        Err(err) => deploy_error_response(err),
    }
}

/// What `prune` would remove now, and the space it would free.
async fn prune_plan<S: StateStore>(state: axum::extract::State<AppState<S>>) -> Response {
    match prune::plan(&state.store, state.docker.as_ref()).await {
        Ok(plan) => Json(plan).into_response(),
        Err(error) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &*error),
    }
}

/// Runs `prune` as a task; the event lists what it removed.
async fn prune_run<S: StateStore>(state: axum::extract::State<AppState<S>>) -> Response {
    let subject = schedules::prune_subject();
    accepted_task(tasks::enqueue(&state, "prune", subject, tasks::Work::Prune).await)
}

async fn list_schedules<S: StateStore>(state: axum::extract::State<AppState<S>>) -> Response {
    match schedules::list(&state.store).await {
        Ok(views) => Json(views).into_response(),
        Err(error) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &error),
    }
}

fn schedule_error(error: schedules::Error) -> Response {
    let status = match error {
        schedules::Error::NotFound(_) => StatusCode::NOT_FOUND,
        schedules::Error::InvalidHour(_) => StatusCode::UNPROCESSABLE_ENTITY,
        schedules::Error::Store(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    error_response(status, &error)
}

async fn update_schedule<S: StateStore>(
    state: axum::extract::State<AppState<S>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(change): Json<schedules::Change>,
) -> Response {
    match schedules::update(&state.store, &id, change).await {
        Ok(view) => Json(view).into_response(),
        Err(error) => schedule_error(error),
    }
}

async fn run_schedule<S: StateStore>(
    state: axum::extract::State<AppState<S>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    match schedules::run(&state, &id).await {
        Ok(task_id) => (StatusCode::ACCEPTED, Json(tasks::Accepted { task_id })).into_response(),
        Err(error) => schedule_error(error),
    }
}

/// `?delete_data=true` also deletes what the Application stored.
#[derive(Deserialize, Default)]
struct RemoveAppQuery {
    #[serde(default)]
    delete_data: bool,
}

async fn remove_app<S: StateStore>(
    state: axum::extract::State<AppState<S>>,
    axum::extract::Path(name): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<RemoveAppQuery>,
) -> Response {
    let app = match application_named(&state, &name).await {
        Ok(app) => app,
        Err(e) => return remove_error_response(e),
    };
    remove_app_record(state, app, query.delete_data).await
}

async fn remove_app_record<S: StateStore>(
    state: axum::extract::State<AppState<S>>,
    app: apps::ApplicationRecord,
    delete_data: bool,
) -> Response {
    if postgres::metadata(&state.store, &app.id)
        .await
        .ok()
        .flatten()
        .is_some()
    {
        return postgres::api::failure(postgres::Error::Conflict(
            "Remove PostgreSQL through its database controls and choose whether to keep its data"
                .into(),
        ));
    }
    if let Err(error) = apps::require_removable(&state.store, &app).await {
        return remove_error_response(error);
    }
    let subject = audit::Subject::new("application", app.id.clone(), app.name);
    accepted_task(
        tasks::enqueue(
            &state,
            "delete",
            subject,
            tasks::Work::RemoveApplication {
                id: app.id,
                delete_data,
            },
        )
        .await,
    )
}

async fn remove_app_by_id<S: StateStore>(
    state: axum::extract::State<AppState<S>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<RemoveAppQuery>,
) -> Response {
    match apps::get_application(&state.store, &id).await {
        Ok(app) => remove_app_record(state, app, query.delete_data).await,
        Err(error) => deploy_error_response(error),
    }
}

/// The Application a name refers to, or why there is none. Checked before
/// the task is queued, so a typo is refused now and not later.
async fn application_named<S: StateStore>(
    state: &AppState<S>,
    name: &str,
) -> Result<apps::ApplicationRecord, RemoveError> {
    if !state.store.is_initialized().await? {
        return Err(RemoveError::NotInitialized);
    }
    state
        .store
        .find_application_by_name(name)
        .await?
        .ok_or_else(|| RemoveError::NotFound(name.into()))
}

/// `202` with the task, or the reason the task could not be recorded.
fn accepted_task(task: Result<String, StoreError>) -> Response {
    match task {
        Ok(task_id) => (StatusCode::ACCEPTED, Json(tasks::Accepted { task_id })).into_response(),
        Err(e) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

/// Every error leaves the API as `{"error": ..., "caused_by": [...]}`, so a
/// client never has to split one sentence back into layers.
fn error_response(status: StatusCode, err: &dyn std::error::Error) -> Response {
    (status, Json(ErrorReport::new(err))).into_response()
}

fn remove_error_response(err: RemoveError) -> Response {
    let status = match &err {
        RemoveError::ConnectionsExist | RemoveError::ManagedDatabase => StatusCode::CONFLICT,
        RemoveError::NotFound(_) => StatusCode::NOT_FOUND,
        RemoveError::NotInitialized => StatusCode::PRECONDITION_FAILED,
        RemoveError::Docker(_) | RemoveError::Store(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    error_response(status, &err)
}

#[derive(Deserialize)]
struct SetEnvRequest {
    key: String,
    value: String,
}

async fn set_env_by_id<S: StateStore>(
    state: axum::extract::State<AppState<S>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    body: Json<SetEnvRequest>,
) -> Response {
    match apps::get_application(&state.store, &id).await {
        Ok(app) => set_env_record(state, app, body.0).await,
        Err(error) => deploy_error_response(error),
    }
}

async fn get_env_by_id<S: StateStore>(
    state: axum::extract::State<AppState<S>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    match apps::get_application(&state.store, &id).await {
        Ok(app) => match state.store.get_all_env(&app.id).await {
            Ok(env) => Json(env).into_response(),
            Err(error) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &error),
        },
        Err(error) => deploy_error_response(error),
    }
}

async fn unset_env_by_id<S: StateStore>(
    state: axum::extract::State<AppState<S>>,
    axum::extract::Path((id, key)): axum::extract::Path<(String, String)>,
) -> Response {
    match apps::get_application(&state.store, &id).await {
        Ok(app) => unset_env_record(state, app, key).await,
        Err(error) => deploy_error_response(error),
    }
}

async fn set_env<S: StateStore>(
    state: axum::extract::State<AppState<S>>,
    axum::extract::Path(name): axum::extract::Path<String>,
    Json(body): Json<SetEnvRequest>,
) -> Response {
    let app = match application_named(&state, &name).await {
        Ok(app) => app,
        Err(e) => return remove_error_response(e),
    };
    set_env_record(state, app, body).await
}

async fn set_env_record<S: StateStore>(
    state: axum::extract::State<AppState<S>>,
    app: apps::ApplicationRecord,
    body: SetEnvRequest,
) -> Response {
    let name = app.name.clone();
    if !audit::allows(auth::Scope::Host) && mounts_read_variables(&app) {
        return needs_host("a Variable that a mount path reads");
    }
    match postgres::managed_variable(&state.store, &app.id, &body.key).await {
        Ok(true) => {
            return postgres::api::failure(postgres::Error::Conflict(
                "Disconnect the managed database connection before editing this Variable".into(),
            ));
        }
        Err(error) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error),
        _ => {}
    }
    if app.runtime.is_external() {
        return external_refusal("it has no Variables");
    }
    if matches!(app.runtime, Runtime::Native(_))
        && let Err(error) =
            native::lifecycle::validate_new_environment(&[(body.key.clone(), body.value.clone())])
    {
        return deploy_error_response(DeployError::InvalidNative(error.to_string()));
    }
    accepted_task(
        tasks::enqueue(
            &state,
            "configure",
            audit::Subject::new("application", app.id, app.name),
            tasks::Work::SetEnvironment {
                name,
                key: body.key,
                value: body.value,
            },
        )
        .await,
    )
}

/// Forms and the Summary read names only, for every Runtime. The explicit
/// env endpoint remains the Operator's deliberate value reveal.
async fn variable_names<S: StateStore>(
    state: axum::extract::State<AppState<S>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    if let Err(error) = apps::get_application(&state.store, &id).await {
        return deploy_error_response(error);
    }
    match state.store.get_all_env(&id).await {
        Ok(env) => Json(env.into_iter().map(|(key, _)| key).collect::<Vec<_>>()).into_response(),
        Err(error) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &error),
    }
}

async fn get_env<S: StateStore>(
    state: axum::extract::State<AppState<S>>,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> Response {
    match apps::get_all_env(&state.store, &name).await {
        Ok(env) => (StatusCode::OK, Json(env)).into_response(),
        Err(err) => env_error_response(err),
    }
}

async fn unset_env<S: StateStore>(
    state: axum::extract::State<AppState<S>>,
    axum::extract::Path((name, key)): axum::extract::Path<(String, String)>,
) -> Response {
    let app = match application_named(&state, &name).await {
        Ok(app) => app,
        Err(e) => return remove_error_response(e),
    };
    unset_env_record(state, app, key).await
}

async fn unset_env_record<S: StateStore>(
    state: axum::extract::State<AppState<S>>,
    app: apps::ApplicationRecord,
    key: String,
) -> Response {
    let name = app.name.clone();
    if app.runtime.is_external() {
        return external_refusal("it has no Variables");
    }
    if !audit::allows(auth::Scope::Host) && mounts_read_variables(&app) {
        return needs_host("a Variable that a mount path reads");
    }
    match postgres::managed_variable(&state.store, &app.id, &key).await {
        Ok(true) => {
            return postgres::api::failure(postgres::Error::Conflict(
                "Disconnect the managed database connection before removing this Variable".into(),
            ));
        }
        Err(error) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error),
        _ => {}
    }
    accepted_task(
        tasks::enqueue(
            &state,
            "configure",
            audit::Subject::new("application", app.id, app.name),
            tasks::Work::UnsetEnvironment { name, key },
        )
        .await,
    )
}

fn env_error_response(err: apps::EnvError) -> Response {
    let status = match &err {
        apps::EnvError::NotFound(_) => StatusCode::NOT_FOUND,
        apps::EnvError::NotInitialized => StatusCode::PRECONDITION_FAILED,
        apps::EnvError::Docker(_) | apps::EnvError::Definition(_) | apps::EnvError::Store(_) => {
            StatusCode::INTERNAL_SERVER_ERROR
        }
    };
    error_response(status, &err)
}

async fn list_app_containers<S: StateStore>(
    state: axum::extract::State<AppState<S>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    match state.store.get_application(&id).await {
        Ok(Some(app)) if matches!(app.runtime, Runtime::Native(_) | Runtime::External(_)) => {
            Json(Vec::<String>::new()).into_response()
        }
        Ok(Some(_)) => match state.docker.application_containers(&id).await {
            Ok(names) => Json(names).into_response(),
            Err(err) => logs_error_response(&apps::LogsError::Docker(err)),
        },
        Ok(None) => logs_error_response(&apps::LogsError::NotFound(id)),
        Err(err) => logs_error_response(&apps::LogsError::Store(err)),
    }
}

/// The processes of one container, or of a native Application's tree.
#[derive(Serialize)]
struct ProcessGroup {
    name: String,
    processes: Vec<processes::Process>,
}

/// What an Application runs right now, by container. A native Application
/// is one group named `process`. A stopped container lists nothing.
async fn list_app_processes<S: StateStore>(
    state: axum::extract::State<AppState<S>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    let app = match apps::get_application(&state.store, &id).await {
        Ok(app) => app,
        Err(error) => return deploy_error_response(error),
    };
    let mut groups = Vec::new();
    if matches!(app.runtime, Runtime::Native(_)) {
        match state.native.processes(&app).await {
            Ok(processes) => groups.push(ProcessGroup {
                name: "process".into(),
                processes,
            }),
            Err(error) => return error_response(StatusCode::SERVICE_UNAVAILABLE, error.as_ref()),
        }
    } else if !app.runtime.is_external() {
        let names = match state.docker.application_containers(&id).await {
            Ok(names) => names,
            Err(error) => return logs_error_response(&apps::LogsError::Docker(error)),
        };
        for name in names {
            let processes = match state.docker.container_running(&name).await {
                Ok(true) => match state.docker.container_processes(&name).await {
                    Ok(processes) => processes,
                    Err(error) => return logs_error_response(&apps::LogsError::Docker(error)),
                },
                Ok(false) => Vec::new(),
                Err(error) => return logs_error_response(&apps::LogsError::Docker(error)),
            };
            groups.push(ProcessGroup { name, processes });
        }
    }
    let environment = match state.store.get_all_env(&id).await {
        Ok(environment) => environment,
        Err(error) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error),
    };
    for group in &mut groups {
        processes::redact(&mut group.processes, &environment);
    }
    Json(groups).into_response()
}

#[derive(Serialize)]
struct HttpStatusResponse {
    readiness: String,
}

async fn http_status<S: StateStore>(
    state: axum::extract::State<AppState<S>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    match apps::get_application(&state.store, &id).await {
        Ok(app) => {
            let Some(app) = apps::serving_definition(&state.store, &app).await else {
                return Json(HttpStatusResponse {
                    readiness: HttpReadiness::Unknown.into(),
                })
                .into_response();
            };
            let services = if app.runtime.is_external() {
                Vec::new()
            } else if matches!(app.runtime, Runtime::Native(_)) {
                native::lifecycle::service_states(state.native.as_ref(), &app).await
            } else {
                apps::service_states(state.docker.as_ref(), &app).await
            };
            (
                StatusCode::OK,
                Json(HttpStatusResponse {
                    readiness: http_readiness(&app, &services).await.into(),
                }),
            )
                .into_response()
        }
        Err(err) => deploy_error_response(err),
    }
}

#[derive(serde::Deserialize)]
struct FingerprintRequest {
    upstream: String,
}

async fn fetch_fingerprint(Json(body): Json<FingerprintRequest>) -> Response {
    match external::fetch_certificate(&body.upstream).await {
        Ok(certificate) => (StatusCode::OK, Json(certificate)).into_response(),
        Err(external::FetchError::Refused(reason)) => {
            (StatusCode::BAD_REQUEST, Json(ErrorReport::plain(reason.0))).into_response()
        }
        Err(external::FetchError::Unreachable(reason)) => {
            (StatusCode::BAD_GATEWAY, Json(ErrorReport::plain(reason))).into_response()
        }
    }
}

#[derive(serde::Deserialize)]
struct LogQuery {
    container: Option<String>,
    slot: Option<u32>,
}

/// The CLI still addresses logs by name; the console addresses them by id.
async fn stream_logs<S: StateStore>(
    state: axum::extract::State<AppState<S>>,
    axum::extract::Path(name): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<LogQuery>,
) -> Response {
    let Ok(Some(app)) = state.store.find_application_by_name(&name).await else {
        return logs_error_response(&apps::LogsError::NotFound(name));
    };
    stream_logs_for(state, app, query.container, query.slot).await
}

async fn stream_logs_by_id<S: StateStore>(
    state: axum::extract::State<AppState<S>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<LogQuery>,
) -> Response {
    match state.store.get_application(&id).await {
        Ok(Some(app)) => stream_logs_for(state, app, query.container, query.slot).await,
        Ok(None) => logs_error_response(&apps::LogsError::NotFound(id)),
        Err(err) => logs_error_response(&apps::LogsError::Store(err)),
    }
}

/// The one place a log stream is opened. The name is the mutable field
/// (ADR-0008), so a cached name can point at the wrong container; the id never
/// does.
async fn stream_logs_for<S: StateStore>(
    state: axum::extract::State<AppState<S>>,
    app: apps::ApplicationRecord,
    container: Option<String>,
    slot: Option<u32>,
) -> Response {
    if app.runtime.is_external() {
        return external_refusal("its logs stay on the device");
    }
    if matches!(app.runtime, Runtime::Native(_)) {
        if container.is_some() {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorReport::plain("native Application has no containers")),
            )
                .into_response();
        }
        if let Err(error) = native::lifecycle::validate_slot_target(&app, slot) {
            return deploy_error_response(DeployError::InvalidNative(error.to_string()));
        }
        let mut values = match state.store.get_all_env(&app.id).await {
            Ok(env) => env
                .into_iter()
                .map(|(_, value)| value)
                .filter(|value| !value.is_empty())
                .collect::<Vec<_>>(),
            Err(error) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error),
        };
        values.sort_by_key(|value| std::cmp::Reverse(value.len()));
        return match state.native.logs(&app, slot).await {
            Ok(receiver) => {
                let stream =
                    tokio_stream::wrappers::ReceiverStream::new(receiver).map(move |mut line| {
                        for value in &values {
                            line = line.replace(value, "[redacted]");
                        }
                        Ok::<_, std::convert::Infallible>(sse::Event::default().data(line))
                    });
                sse::Sse::new(stream)
                    .keep_alive(sse::KeepAlive::default())
                    .into_response()
            }
            Err(error) => deploy_error_response(DeployError::Native(error)),
        };
    }
    if slot.is_some() {
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorReport::plain(
                "slot targeting is only supported for native Applications",
            )),
        )
            .into_response();
    }
    let containers = match state.docker.application_containers(&app.id).await {
        Ok(names) => names,
        Err(err) => return logs_error_response(&apps::LogsError::Docker(err)),
    };
    let requested_container = container.is_some();
    let container_name = container.unwrap_or_else(|| containers[0].clone());
    if !containers.contains(&container_name) {
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorReport::plain(
                "container does not belong to this Application",
            )),
        )
            .into_response();
    }

    if let Some(message) = nothing_to_stream(&state, &app, &container_name).await {
        let stream = tokio_stream::once(Ok::<_, std::convert::Infallible>(
            sse::Event::default().event("notice").data(message),
        ));
        return sse::Sse::new(stream).into_response();
    }

    let logs = if app.compose.is_some() && !requested_container {
        match apps::project_for(&state.store, &app).await {
            Ok(project) => state.docker.stream_compose_logs(&project).await,
            Err(err) => return deploy_error_response(err),
        }
    } else {
        state.docker.stream_logs(&container_name).await
    };

    match logs {
        Ok(rx) => {
            let stream = tokio_stream::wrappers::ReceiverStream::new(rx).map(|line| {
                Ok::<_, std::convert::Infallible>(axum::response::sse::Event::default().data(line))
            });
            sse::Sse::new(stream)
                .keep_alive(
                    sse::KeepAlive::new()
                        .interval(std::time::Duration::from_secs(15))
                        .text("keepalive"),
                )
                .into_response()
        }
        Err(err) => logs_error_response(&apps::LogsError::Docker(err)),
    }
}

/// A sentence for when there is no container to stream from, rather than
/// silence or Docker's own "no such container" error dressed up as the
/// Application's output.
///
/// A container that exited still has its output, and that output is exactly
/// what says why it exited — so only a container that is not there at all
/// gets the sentence.
async fn nothing_to_stream<S: StateStore>(
    state: &AppState<S>,
    app: &apps::ApplicationRecord,
    container_name: &str,
) -> Option<String> {
    if app.status == apps::STATUS_PENDING {
        return Some(
            "This application is deploying; logs will appear once the container starts.".into(),
        );
    }
    if !matches!(state.docker.container_state(container_name).await, Ok(None)) {
        return None;
    }

    if app.status == apps::STATUS_FAILED {
        return Some("This application failed to deploy, so there are no logs to stream.".into());
    }
    Some("This application has no container, so there are no logs to stream.".into())
}

fn logs_error_response(err: &apps::LogsError) -> Response {
    let status = match err {
        apps::LogsError::NotFound(_) => StatusCode::NOT_FOUND,
        apps::LogsError::NotInitialized => StatusCode::PRECONDITION_FAILED,
        apps::LogsError::Docker(_) | apps::LogsError::Store(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    error_response(status, err)
}

#[derive(Deserialize)]
struct CreateKeyRequest {
    label: String,
    #[serde(default)]
    kind: Option<auth::Kind>,
    #[serde(default)]
    scopes: Option<Vec<String>>,
    #[serde(default)]
    expires_in_days: Option<Value>,
    #[serde(default)]
    node_id: Option<String>,
    #[serde(default)]
    step_up: Option<account::StepUpProof>,
}

const AGENT_DEFAULT_DAYS: i64 = 30;
const AGENT_MAX_DAYS: i64 = 365;

#[derive(Serialize)]
struct ApiKeyResponse {
    id: String,
    label: String,
    created_at: String,
    kind: auth::Kind,
    scopes: Vec<auth::Scope>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    node_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_used_at: Option<String>,
    /// The Platform's own key, which `init` made and cannot be revoked.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    primary: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    authorized_by: Option<auth::AuthorizedBy>,
}

#[derive(Serialize)]
struct CreateKeyResponse {
    #[serde(flatten)]
    key: ApiKeyResponse,
    #[serde(rename = "key")]
    secret: String,
}

fn key_scopes(record: &store::ApiKeyRecord) -> std::collections::BTreeSet<auth::Scope> {
    match &record.scopes {
        None => auth::Scope::ALL.into_iter().collect(),
        Some(names) => names.iter().filter_map(|n| auth::Scope::parse(n)).collect(),
    }
}

fn key_kind(record: &store::ApiKeyRecord) -> auth::Kind {
    if record.kind == "agent" {
        auth::Kind::Agent
    } else {
        auth::Kind::Human
    }
}

fn describe_key(record: store::ApiKeyRecord) -> ApiKeyResponse {
    ApiKeyResponse {
        kind: key_kind(&record),
        scopes: key_scopes(&record).into_iter().collect(),
        id: record.id,
        label: record.label,
        created_at: record.created_at,
        expires_at: record.expires_at,
        node_id: record.node_id,
        last_used_at: record.last_used_at,
        primary: false,
        authorized_by: None,
    }
}

async fn list_keys<S: StateStore>(state: axum::extract::State<AppState<S>>) -> Response {
    match state.store.list_api_keys().await {
        Ok(keys) => {
            let root = auth::Principal::root();
            let mut body: Vec<ApiKeyResponse> = std::iter::once(ApiKeyResponse {
                id: audit::ADMIN.into(),
                label: audit::ADMIN.into(),
                created_at: String::new(),
                kind: root.kind,
                scopes: root.scopes.into_iter().collect(),
                expires_at: None,
                node_id: None,
                last_used_at: None,
                primary: true,
                authorized_by: None,
            })
            .chain(
                keys.into_iter()
                    .filter(|k| k.revoked_at.is_none())
                    .map(describe_key),
            )
            .collect();
            if account::root_retired(&state.store).await {
                body.remove(0);
            }
            for key in body.iter_mut().filter(|key| !key.primary) {
                key.authorized_by = state
                    .store
                    .get_state(&format!("api_key_authorized_by:{}", key.id))
                    .await
                    .ok()
                    .flatten()
                    .and_then(|by| serde_json::from_str(&by).ok());
            }
            (StatusCode::OK, Json(body)).into_response()
        }
        Err(e) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

fn unprocessable(message: impl Into<String>) -> account::Refusal {
    account::Refusal::new(StatusCode::UNPROCESSABLE_ENTITY, message)
}

#[derive(Serialize)]
struct KeyPlan {
    label: String,
    kind: auth::Kind,
    scopes: std::collections::BTreeSet<auth::Scope>,
    days: Option<i64>,
    node_id: Option<String>,
}

impl KeyPlan {
    fn needs_passkey(&self) -> bool {
        self.kind == auth::Kind::Human || self.scopes.contains(&auth::Scope::Host)
    }
}

fn plan_key(body: CreateKeyRequest) -> Result<KeyPlan, account::Refusal> {
    let label = body.label.trim().to_owned();
    if audit::reserved_actor(&label) {
        return Err(unprocessable(format!(
            "'{label}' is reserved: admin is the Platform's own key, operator is the passkey account and system is what the Platform does on its own"
        )));
    }
    if label.is_empty() {
        return Err(unprocessable("Name the key"));
    }
    let kind = body.kind.unwrap_or(auth::Kind::Human);
    let scopes: std::collections::BTreeSet<auth::Scope> = match (&body.scopes, kind) {
        (None, auth::Kind::Agent) => auth::Scope::AGENT_DEFAULT.into_iter().collect(),
        (None, auth::Kind::Human) => auth::Scope::ALL.into_iter().collect(),
        (Some(names), _) => {
            let mut scopes = std::collections::BTreeSet::new();
            for name in names {
                match auth::Scope::parse(name) {
                    Some(scope) => scopes.insert(scope),
                    None => return Err(unprocessable(format!("'{name}' is not a scope"))),
                };
            }
            scopes
        }
    };
    if !scopes.contains(&auth::Scope::Read) {
        return Err(unprocessable(
            "Every key needs the 'read' scope, which /mcp and /whoami answer to",
        ));
    }
    if kind == auth::Kind::Agent
        && let Some(scope) = scopes
            .iter()
            .find(|scope| !auth::Scope::AGENT_ALLOWED.contains(scope))
    {
        return Err(unprocessable(format!(
            "An agent key cannot hold '{}'. Agent keys may hold {}",
            scope.name(),
            auth::Scope::AGENT_ALLOWED
                .iter()
                .map(|scope| scope.name())
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    let days = match (&body.expires_in_days, kind) {
        (None | Some(Value::Null), auth::Kind::Agent) => Some(AGENT_DEFAULT_DAYS),
        (None | Some(Value::Null), auth::Kind::Human) => None,
        (Some(Value::String(never)), auth::Kind::Human) if never == "never" => None,
        (Some(Value::String(never)), auth::Kind::Agent) if never == "never" => {
            return Err(unprocessable(format!(
                "An agent key must expire, in at most {AGENT_MAX_DAYS} days"
            )));
        }
        (Some(Value::Number(n)), _) => match n.as_i64() {
            Some(days) if days >= 1 => Some(days),
            _ => {
                return Err(unprocessable(
                    "Expiry is a whole number of days, at least 1",
                ));
            }
        },
        _ => return Err(unprocessable("Expiry is a number of days or \"never\"")),
    };
    if kind == auth::Kind::Agent && days.is_some_and(|days| days > AGENT_MAX_DAYS) {
        return Err(unprocessable(format!(
            "An agent key lasts at most {AGENT_MAX_DAYS} days"
        )));
    }
    let node_id = body.node_id.filter(|node| !node.trim().is_empty());
    Ok(KeyPlan {
        label,
        kind,
        scopes,
        days,
        node_id,
    })
}

fn key_plan_fingerprint(request: Value) -> Result<String, account::Refusal> {
    let body: CreateKeyRequest = serde_json::from_value(request)
        .map_err(|error| unprocessable(format!("The key request is not valid: {error}")))?;
    Ok(account::fingerprint("create_key", &plan_key(body)?))
}

async fn create_key<S: StateStore>(
    state: axum::extract::State<AppState<S>>,
    Json(mut body): Json<CreateKeyRequest>,
) -> Response {
    let keys = match state.store.list_api_keys().await {
        Ok(keys) => keys,
        Err(e) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e),
    };
    let wanted = body.label.trim().to_owned();
    if !wanted.is_empty()
        && keys
            .iter()
            .any(|k| k.revoked_at.is_none() && k.label.eq_ignore_ascii_case(&wanted))
    {
        return (
            StatusCode::CONFLICT,
            Json(ErrorReport::plain(format!(
                "A key named '{wanted}' exists. Pick another name, so the history can tell them apart"
            ))),
        )
            .into_response();
    }
    let proof = body.step_up.take();
    let plan = match plan_key(body) {
        Ok(plan) => plan,
        Err(refused) => return refused.into_response(),
    };
    let authorized_by = if plan.needs_passkey() {
        match account::confirm_step_up(
            &state,
            proof.as_ref(),
            &account::fingerprint("create_key", &plan),
        )
        .await
        {
            Ok(by) => Some(by),
            Err(refused) => return refused.into_response(),
        }
    } else {
        None
    };
    let KeyPlan {
        label,
        kind,
        scopes,
        days,
        node_id,
    } = plan;

    let key_bytes: [u8; 32] = rand::rng().random();
    let key: String = key_bytes.iter().map(|b| format!("{b:02x}")).collect();
    let id = format!("sk-{}", &key[..12]);

    use sha2::{Digest, Sha256};
    let digest = format!("{:x}", Sha256::digest(key.as_bytes()));
    if let Err(error) = state
        .store
        .store_state(&format!("api_key_digest:{id}"), &digest)
        .await
    {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error);
    }
    let record = store::ApiKeyRecord {
        id,
        label,
        created_at: auth::now(),
        kind: kind.name().into(),
        scopes: Some(scopes.iter().map(|s| s.name().to_owned()).collect()),
        expires_at: days.map(auth::days_from_now),
        node_id,
        last_used_at: None,
        revoked_at: None,
    };
    if let Some(by) = &authorized_by {
        let body = serde_json::to_string(by).unwrap_or_default();
        if let Err(error) = state
            .store
            .store_state(&format!("api_key_authorized_by:{}", record.id), &body)
            .await
        {
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error);
        }
    }
    match state.store.create_api_key(&record).await {
        Ok(()) => {
            let mut key_response = describe_key(record);
            key_response.authorized_by = authorized_by;
            let response = CreateKeyResponse {
                key: key_response,
                secret: key,
            };
            (StatusCode::CREATED, Json(response)).into_response()
        }
        Err(e) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

async fn revoke_key<S: StateStore>(
    state: axum::extract::State<AppState<S>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    if id == audit::ADMIN {
        return (
            StatusCode::CONFLICT,
            Json(ErrorReport::plain(
                "the admin key is the Platform's own and cannot be revoked",
            )),
        )
            .into_response();
    }
    match state.store.revoke_api_key(&id, &auth::now()).await {
        Ok(()) => {
            if let Err(error) = state
                .store
                .store_state(&format!("api_key_digest:{id}"), "")
                .await
            {
                tracing::warn!(%error, key = %id, "could not clear a revoked key's digest");
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Err(StoreError::NotFound(_)) => {
            error_response(StatusCode::NOT_FOUND, &StoreError::NotFound("key".into()))
        }
        Err(e) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

#[derive(Serialize)]
struct WhoamiResponse {
    label: String,
    kind: auth::Kind,
    scopes: Vec<auth::Scope>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_at: Option<String>,
}

async fn whoami() -> Response {
    let principal = audit::principal().unwrap_or_else(auth::Principal::root);
    Json(WhoamiResponse {
        label: principal.label,
        kind: principal.kind,
        scopes: principal.scopes.into_iter().collect(),
        expires_at: principal.expires_at,
    })
    .into_response()
}

async fn tailnet_status() -> Response {
    match tailnet::status().await {
        Some(status) => Json(status).into_response(),
        None => Json(serde_json::json!({ "name": null, "nodes": [] })).into_response(),
    }
}

fn external_refusal(reason: &str) -> Response {
    (
        StatusCode::CONFLICT,
        Json(ErrorReport::plain(format!(
            "An External Application runs outside the Platform; {reason}"
        ))),
    )
        .into_response()
}

fn deploy_error_response(err: DeployError) -> Response {
    let status = match &err {
        DeployError::AlreadyExists(_) | DeployError::PublicationFixed => StatusCode::CONFLICT,
        DeployError::NativeUnavailable => StatusCode::NOT_IMPLEMENTED,
        DeployError::Route(crate::routes::RouteError::Conflict(_)) => StatusCode::CONFLICT,
        DeployError::Route(crate::routes::RouteError::Invalid(_)) => StatusCode::BAD_REQUEST,
        DeployError::Connectivity(_) => StatusCode::BAD_REQUEST,
        DeployError::Readiness(_) => StatusCode::CONFLICT,
        DeployError::Source(source::SourceError::Invalid(_)) => StatusCode::BAD_REQUEST,
        DeployError::InvalidNative(_)
        | DeployError::InvalidExternal(_)
        | DeployError::InvalidName(_)
        | DeployError::InvalidHostname(_)
        | DeployError::MissingImage
        | DeployError::MissingPath
        | DeployError::MissingCompose
        | DeployError::InvalidDevelopment(_)
        | DeployError::InvalidCompose(_) => StatusCode::BAD_REQUEST,
        DeployError::NotFound(_) => StatusCode::NOT_FOUND,
        DeployError::NotInitialized => StatusCode::PRECONDITION_FAILED,
        DeployError::Native(_)
        | DeployError::Docker(_)
        | DeployError::NoWebTargetPort(_)
        | DeployError::Store(_)
        | DeployError::Source(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    error_response(status, &err)
}

fn host_mounts(compose: &str) -> Option<std::collections::BTreeSet<String>> {
    if compose.trim().is_empty() {
        return Some(Default::default());
    }
    let definition = compose_app::ComposeDefinition::parse(compose).ok()?;
    let mut found = std::collections::BTreeSet::new();
    for service in &definition.services {
        for (index, mount) in service.mounts.iter().enumerate() {
            if let Some(written) = definition.mount_as_written(&service.name, index) {
                found.insert(format!("{} {written}", service.name));
            } else if mount.kind == compose_app::MountKind::Host {
                let access = if mount.read_only { "ro" } else { "rw" };
                found.insert(format!(
                    "{} {}:{}:{access}",
                    service.name, mount.source, mount.target
                ));
            }
        }
    }
    Some(found)
}

fn mounts_read_variables(app: &apps::ApplicationRecord) -> bool {
    let compose = app.compose.as_deref().unwrap_or_default();
    compose_app::ComposeDefinition::parse(compose).map_or(
        !compose.trim().is_empty(),
        |definition| {
            definition.services.iter().any(|service| {
                (0..service.mounts.len())
                    .any(|index| definition.mount_as_written(&service.name, index).is_some())
            })
        },
    )
}

fn needs_host(reason: &str) -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(ErrorReport::plain(format!(
            "This key lacks the 'host' scope that {reason} needs"
        ))),
    )
        .into_response()
}

fn unauthorized(message: &str) -> Response {
    (StatusCode::UNAUTHORIZED, Json(ErrorReport::plain(message))).into_response()
}

async fn require_api_key<S: StateStore>(
    state: axum::extract::State<AppState<S>>,
    req: Request,
    next: Next,
) -> Response {
    let bearer = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|key| !key.is_empty())
        .map(str::to_owned);
    let arrival = req.extensions().get::<tailnet::Arrival>().cloned();
    let via = req
        .extensions()
        .get::<auth::Via>()
        .cloned()
        .unwrap_or(auth::Via::Api);

    let mut principal = match bearer {
        Some(key) => {
            let expected_key = state
                .store
                .get_api_key()
                .await
                .ok()
                .flatten()
                .unwrap_or_default();
            if !expected_key.is_empty() && constant_time_eq(&key, &expected_key) {
                auth::Principal::root()
            } else {
                match resolve_key(&state.store, &key, arrival.as_ref()).await {
                    Ok(principal) => principal,
                    Err(message) => return unauthorized(message),
                }
            }
        }
        None => match account::authenticate_session(&state, req.headers(), req.method()).await {
            Ok(Some(principal)) => principal,
            Ok(None) => return unauthorized("invalid api key"),
            Err(refused) => return refused.into_response(),
        },
    };
    principal.via = via;

    let route = req
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map(|p| p.as_str().to_owned())
        .unwrap_or_default();
    let needed = auth::required(req.method(), &route);
    if !principal.allows(needed) {
        return (
            StatusCode::FORBIDDEN,
            Json(ErrorReport::plain(format!(
                "This key lacks the '{}' scope that {} {route} needs",
                needed.name(),
                req.method()
            ))),
        )
            .into_response();
    }
    let actor = Some(principal.label.clone());
    audit::PRINCIPAL
        .scope(principal, audit::ACTOR.scope(actor, next.run(req)))
        .await
}

async fn resolve_key<S: StateStore>(
    store: &S,
    key: &str,
    arrival: Option<&tailnet::Arrival>,
) -> Result<auth::Principal, &'static str> {
    const INVALID: &str = "invalid api key";
    let prefix = key.get(..12).ok_or(INVALID)?;
    let id = format!("sk-{prefix}");
    let record = store
        .find_api_key(&id)
        .await
        .ok()
        .flatten()
        .ok_or(INVALID)?;
    use sha2::{Digest, Sha256};
    let digest = format!("{:x}", Sha256::digest(key.as_bytes()));
    let expected = store
        .get_state(&format!("api_key_digest:{id}"))
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    if expected.is_empty() || !constant_time_eq(&digest, &expected) {
        return Err(INVALID);
    }
    if record.revoked_at.is_some() {
        return Err("this api key was revoked");
    }
    let now = auth::now();
    if record
        .expires_at
        .as_deref()
        .is_some_and(|at| at <= now.as_str())
    {
        return Err("this api key expired");
    }
    let kind = key_kind(&record);
    let node = if kind == auth::Kind::Agent || record.node_id.is_some() {
        let Some(arrival) = arrival else {
            return Err(if kind == auth::Kind::Agent {
                "agent keys work only on the Host's tailnet name"
            } else {
                "this api key works only from its tailnet device"
            });
        };
        let found = arrival
            .nodes
            .node_of(arrival.peer)
            .await
            .ok_or("this api key works only from a device on the tailnet")?;
        if record.node_id.as_ref().is_some_and(|bound| *bound != found) {
            return Err("this api key works only from its tailnet device");
        }
        Some(found)
    } else {
        None
    };
    if record
        .last_used_at
        .as_deref()
        .is_none_or(|at| at < auth::seconds_ago(60).as_str())
        && let Err(error) = store.touch_api_key(&id, &now).await
    {
        tracing::warn!(%error, key = %id, "could not record when a key was last used");
    }
    Ok(auth::Principal {
        label: record.label.clone(),
        kind,
        scopes: key_scopes(&record),
        key_id: Some(id),
        expires_at: record.expires_at.clone(),
        node,
        via: auth::Via::Api,
        session: None,
    })
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();

    if a.len() != b.len() {
        return false;
    }

    a.iter().zip(b.iter()).fold(0, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, header};
    use axum::response::Response;
    use docker::FakeDocker;
    use serde_json::{Value, json};
    use store::FakeStateStore;
    use tower::ServiceExt;

    pub(super) fn ran_in_child_process() -> bool {
        const CHILD: &str = "SELF_HOST_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            return false;
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap()])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success(), "child test failed: {status}");
        true
    }

    async fn send(app: &Router, uri: &str, api_key: Option<&str>) -> Response {
        let mut req = Request::builder().uri(uri);
        if let Some(key) = api_key {
            req = req.header(header::AUTHORIZATION, format!("Bearer {key}"));
        }
        app.clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn provider_authorization_routes_require_operator_authentication() {
        let (app, store) = setup_initialized_app("test-key", "home.lan").await;
        for (method, uri) in [
            ("GET", "/source/integrations"),
            ("PUT", "/source/integrations/gitlab"),
            ("POST", "/source/integrations/github/register"),
            ("POST", "/source/authorization/start"),
            ("POST", "/source/authorization/complete"),
            ("POST", "/source/authorization/cancel"),
        ] {
            let request = Request::builder()
                .method(method)
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"state":"untrusted-state","client_secret":"untrusted-secret"}"#,
                ))
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {uri}"
            );
        }
        assert_eq!(
            send(
                &app,
                "/source/authorization/callback?state=unknown-state&error=access_denied",
                None
            )
            .await
            .status(),
            StatusCode::BAD_REQUEST
        );
        assert!(audit::read(&store).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn provider_callback_invalid_states_are_public_and_never_reflect_query_values() {
        let root = std::env::temp_dir().join(format!(
            "self-host-callback-{:032x}",
            rand::random::<u128>()
        ));
        let app = source_callback_router(root.clone());
        for uri in [
            "/source/authorization/callback",
            "/source/authorization/callback?state=unknown-state&code=synthetic-sensitive-code&error=synthetic-sensitive-error",
            "/source/authorization/callback?state=unknown-state&state=other-state",
            "/source/authorization/callback?state=unknown-state&installation_id=not-a-number",
            "/source/authorization/callback?state=unknown-state&code=%3Cscript%3Ealert(1)%3C%2Fscript%3E",
        ] {
            let response = send(&app, uri, None).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            assert_eq!(response.headers()["referrer-policy"], "no-referrer");
            let body =
                String::from_utf8(to_bytes(response.into_body(), 4096).await.unwrap().to_vec())
                    .unwrap();
            for reflected in [
                "unknown-state",
                "synthetic-sensitive-code",
                "synthetic-sensitive-error",
                "alert(1)",
                "<script",
            ] {
                assert!(!body.contains(reflected));
            }
        }
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/source/authorization/callback")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert!(
            !root.exists(),
            "the public bridge must not create private state"
        );
    }

    #[tokio::test]
    async fn provider_callback_bridge_escapes_data_uses_nonce_and_exact_origin() {
        let code = "</script><script>alert('synthetic')</script>&\u{2028}\u{2029}";
        let callback = ProviderCallback {
            message_type: "self-host-git-callback",
            state: "fixture-state".into(),
            code: Some(code.into()),
            installation_id: Some(1234),
            error: Some("access_denied".into()),
        };
        let response = provider_callback_page("https://console.example.invalid", &callback);
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(response.headers()["referrer-policy"], "no-referrer");
        assert_eq!(response.headers()["x-content-type-options"], "nosniff");
        let csp = response.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .to_owned();
        let body = String::from_utf8(
            to_bytes(response.into_body(), 16384)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        let nonce = body
            .split("<script nonce=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        assert_eq!(nonce.len(), 32);
        assert!(csp.contains(&format!("script-src 'nonce-{nonce}'")));
        assert!(csp.contains("default-src 'none'"));
        assert!(csp.contains("frame-ancestors 'none'"));
        assert_eq!(body.matches("<script").count(), 1);
        assert_eq!(body.matches("</script>").count(), 1);
        assert!(!body.contains(code));
        assert!(body.contains("\\u003c/script\\u003e"));
        assert!(body.contains("\\u2028\\u2029"));
        assert!(body.contains("const origin = \"https://console.example.invalid\""));
        assert!(body.contains("window.opener.postMessage(message, origin)"));
        assert!(!body.contains("postMessage(message, '*')"));
        let payload = body
            .split("const message = ")
            .nth(1)
            .unwrap()
            .split("; const origin")
            .next()
            .unwrap();
        let payload: Value = serde_json::from_str(payload).unwrap();
        assert_eq!(payload["code"], code);
        assert_eq!(payload["installation_id"], json!(1234));
        assert_eq!(payload["type"], "self-host-git-callback");
    }

    #[test]
    fn provider_callback_accepts_provider_denial_and_installation_before_oauth_code() {
        let denied = parse_provider_callback(
            "state=fixture-state&error=access_denied&error_description=untrusted-description",
        )
        .unwrap();
        assert_eq!(denied.error.as_deref(), Some("access_denied"));
        assert!(denied.code.is_none());
        let installation =
            parse_provider_callback("state=fixture-state&installation_id=42&setup_action=install")
                .unwrap();
        assert_eq!(installation.installation_id, Some(42));
        assert!(installation.code.is_none());
        for query in [
            "state=&code=a",
            "state=a&code=",
            "state=a&installation_id=0",
            "state=a&installation_id=-1",
            "state=a&installation_id=18446744073709551616",
            "state=a&code=%00",
        ] {
            assert!(parse_provider_callback(query).is_none());
        }
    }

    #[tokio::test]
    async fn provider_authorization_audit_excludes_state_code_and_provider_errors() {
        let (app, store) = setup_initialized_app("test-key", "home.lan").await;
        let response = post_json(&app, "/source/authorization/complete", Some("test-key"),
            json!({"state":"synthetic-sensitive-state","code":"synthetic-sensitive-code","error":"synthetic-sensitive-provider-error"})).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let events = audit::read(&store).await.unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].subject.kind, "git-provider");
        assert_eq!(events[0].status, "failed");
        let recorded = serde_json::to_string(&events).unwrap();
        for sensitive in [
            "synthetic-sensitive-state",
            "synthetic-sensitive-code",
            "synthetic-sensitive-provider-error",
        ] {
            assert!(!recorded.contains(sensitive));
        }
    }

    #[tokio::test]
    async fn provider_authorization_malformed_json_is_audited_without_its_body() {
        let (app, store) = setup_initialized_app("test-key", "home.lan").await;
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/source/authorization/start")
                    .header(header::AUTHORIZATION, "Bearer test-key")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"provider":"github","name":"synthetic-sensitive-malformed-body""#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let events = audit::read(&store).await.unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].status, "failed");
        assert!(
            !serde_json::to_string(&events)
                .unwrap()
                .contains("synthetic-sensitive-malformed-body")
        );
    }

    #[tokio::test]
    async fn certificate_status_requires_operator_authentication() {
        if ran_in_child_process() {
            return;
        }
        let (router, _) = setup_initialized_app("test-key", "home.lan").await;
        assert_eq!(
            send(&router, "/certificates", None).await.status(),
            StatusCode::UNAUTHORIZED
        );
        let response = send(&router, "/certificates", Some("test-key")).await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 1 << 16).await.unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), json!([]));
    }

    #[tokio::test]
    async fn acme_settings_are_saved_validated_renewed_and_removed_through_the_api() {
        let (router, store) = setup_initialized_app("test-key", "home.lan").await;
        let response = send(&router, "/certificates/acme", None).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let settings = json!({"directory_url": "https://acme-staging-v02.api.letsencrypt.org/directory", "email": "operator@example.invalid"});
        let response = put_json(
            &router,
            "/certificates/acme",
            Some("test-key"),
            settings.clone(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 1 << 16).await.unwrap();
        let expected = json!({"directory_url": "https://acme-staging-v02.api.letsencrypt.org/directory", "email": "operator@example.invalid", "dns": null});
        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), expected);
        let response = send(&router, "/certificates/acme", Some("test-key")).await;
        let bytes = to_bytes(response.into_body(), 1 << 16).await.unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), expected);

        let renew = json!({"hostname": "blog.example.invalid"});
        let response = post_json(&router, "/certificates/renew", None, renew.clone()).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        crate::agent_tests::insert_key(
            &store,
            "readonly0000-secret",
            crate::store::ApiKeyRecord {
                label: "viewer".into(),
                kind: "human".into(),
                scopes: Some(vec!["read".into()]),
                ..Default::default()
            },
        )
        .await;
        let response = post_json(
            &router,
            "/certificates/renew",
            Some("readonly0000-secret"),
            renew.clone(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let response = post_json(
            &router,
            "/certificates/renew",
            Some("test-key"),
            renew.clone(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let dir = file_store::state_dir().join("certificates");
        let mut public: Value =
            serde_json::from_slice(&std::fs::read(dir.join("public.json")).unwrap()).unwrap();
        public["hostnames"] = json!(["blog.example.invalid"]);
        std::fs::write(dir.join("public.json"), public.to_string()).unwrap();
        let response = post_json(
            &router,
            "/certificates/renew",
            Some("test-key"),
            renew.clone(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let bytes = to_bytes(response.into_body(), 1 << 16).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            json!({"hostnames": ["blog.example.invalid"]})
        );
        let events: Vec<Value> = store
            .list_audit_events()
            .await
            .unwrap()
            .iter()
            .map(|body| serde_json::from_str(body).unwrap())
            .collect();
        let renewal = events
            .iter()
            .find(|event| {
                event["description"] == "Certificate renewal requested."
                    && event["status"] == "completed"
            })
            .expect("the renewal request is audited");
        assert_eq!(renewal["action"], "configure");
        assert_eq!(renewal["subject"]["id"], "public-certificates");
        assert_eq!(renewal["apiName"], "admin");
        assert_eq!(
            renewal["changes"],
            json!([{"setting": "renewal", "from": "blog.example.invalid", "to": "queued blog.example.invalid"}])
        );
        let refused = events
            .iter()
            .filter(|event| event["subject"]["id"] == "public-certificates")
            .filter(|event| event["status"] == "failed")
            .count();
        assert_eq!(
            refused, 1,
            "the refused request for an unknown name is audited"
        );
        let mut status: Value = json!({"blog.example.invalid": {
            "hostname": "blog.example.invalid", "state": "renewal_failed",
            "not_before": null, "expires_at": null, "renew_at": null,
            "last_attempt": 1, "retry_at": i64::MAX / 2, "last_error": "rate limited"}});
        std::fs::write(dir.join("status.json"), status.to_string()).unwrap();
        let response = post_json(
            &router,
            "/certificates/renew",
            Some("test-key"),
            renew.clone(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        let response = post_json(&router, "/certificates/renew", Some("test-key"), json!({})).await;
        let bytes = to_bytes(response.into_body(), 1 << 16).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            json!({"hostnames": []}),
            "a name in backoff is left out of a renewal of every name"
        );
        status["blog.example.invalid"]["retry_at"] = Value::Null;
        status["gone.example.invalid"] = status["blog.example.invalid"].clone();
        status["gone.example.invalid"]["hostname"] = json!("gone.example.invalid");
        std::fs::write(dir.join("status.json"), status.to_string()).unwrap();
        let response = post_json(
            &router,
            "/certificates/renew",
            Some("test-key"),
            json!({"hostname": "gone.example.invalid"}),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "a name no Application or setting manages is refused"
        );
        let response = post_json(&router, "/certificates/renew", Some("test-key"), json!({})).await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let bytes = to_bytes(response.into_body(), 1 << 16).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            json!({"hostnames": ["blog.example.invalid"]}),
            "a stale status entry is left out of a renewal of every name"
        );
        assert!(dir.join("renew.json").exists());
        std::fs::remove_file(dir.join("renew.json")).unwrap();
        std::fs::remove_file(dir.join("status.json")).unwrap();

        let with_dns = json!({"directory_url": "https://acme-staging-v02.api.letsencrypt.org/directory", "email": "operator@example.invalid", "dns": {"provider": "desec", "zone": "int.example.invalid", "token": "super-secret-token"}});
        let response = put_json(&router, "/certificates/acme", Some("test-key"), with_dns).await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 1 << 16).await.unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("super-secret-token"));
        let saved_dns =
            json!({"provider": "desec", "zone": "int.example.invalid", "token_set": true});
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["dns"],
            saved_dns
        );
        let response = send(&router, "/certificates/acme", Some("test-key")).await;
        let bytes = to_bytes(response.into_body(), 1 << 16).await.unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("super-secret-token"));
        let keep = json!({"directory_url": "https://acme-staging-v02.api.letsencrypt.org/directory", "email": "operator@example.invalid", "dns": {"provider": "desec", "zone": "int.example.invalid"}});
        let response = put_json(&router, "/certificates/acme", Some("test-key"), keep).await;
        let bytes = to_bytes(response.into_body(), 1 << 16).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["dns"],
            saved_dns
        );
        let response = put_json(
            &router,
            "/certificates/acme",
            Some("test-key"),
            settings.clone(),
        )
        .await;
        let bytes = to_bytes(response.into_body(), 1 << 16).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["dns"],
            saved_dns,
            "no dns key keeps it"
        );
        let remove = json!({"directory_url": "https://acme-staging-v02.api.letsencrypt.org/directory", "email": "operator@example.invalid", "dns": null});
        let response = put_json(&router, "/certificates/acme", Some("test-key"), remove).await;
        let bytes = to_bytes(response.into_body(), 1 << 16).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["dns"],
            Value::Null
        );

        let response = put_json(
            &router,
            "/certificates/acme",
            Some("test-key"),
            json!({"directory_url": "http://acme.example.invalid/directory", "email": "operator@example.invalid"}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let response = put_json(
            &router,
            "/certificates/acme",
            Some("test-key"),
            json!({"directory_url": certificates::LETS_ENCRYPT_DIRECTORY, "email": "operator@example.invalid", "hostnames": []}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);

        let response = delete_req(&router, "/certificates/acme", Some("test-key")).await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let response = post_json(&router, "/certificates/renew", Some("test-key"), json!({})).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let response = send(&router, "/certificates/acme", Some("test-key")).await;
        let bytes = to_bytes(response.into_body(), 1 << 16).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            Value::Null
        );

        let events = store.list_audit_events().await.unwrap();
        let recorded: Vec<audit::Event> = events
            .iter()
            .map(|event| serde_json::from_str(event).unwrap())
            .collect();
        let certificates: Vec<_> = recorded
            .iter()
            .filter(|event| event.subject.id == "public-certificates")
            .collect();
        assert_eq!(certificates.len(), 15, "{recorded:?}");
        assert!(
            certificates
                .iter()
                .all(|event| event.subject.kind == "settings"
                    && event.subject.name == "Public certificates"
                    && event.action == "configure")
        );
    }

    #[tokio::test]
    async fn route_rules_round_trip_update_without_redeploy_and_reject_conflicts() {
        let (router, store) = setup_initialized_app("test-key", "home.lan").await;
        let rule = json!({"hostname":"blog.home.lan","path_prefix":"/app",
            "target":"127.0.0.1:29001","strip_prefix":true});
        let response = post_json(
            &router,
            "/apps",
            Some("test-key"),
            json!({
                "name":"blog", "image":"nginx:alpine", "route_rules":[rule.clone()]
            }),
        )
        .await;
        let (created, event) = accepted_and_finished(&store, response).await;
        assert_eq!(event.status, "completed");
        assert_eq!(created["route_rules"], json!([rule.clone()]));
        assert_eq!(
            created["network_policy"],
            json!({"kind":"private","consumers":[]})
        );
        let id = created["id"].as_str().unwrap();
        let update = put_json(&router, &format!("/apps/id/{id}"), Some("test-key"), json!({
            "route_rules":[{"hostname":"blog.home.lan","path_prefix":"/assets","target":"127.0.0.1:29001","strip_prefix":true}], "pull":false
        })).await;
        assert_eq!(update.status(), StatusCode::OK);
        assert_eq!(
            store
                .get_application(id)
                .await
                .unwrap()
                .unwrap()
                .route_rules[0]
                .path_prefix,
            "/assets"
        );
        let shared = post_json(
            &router,
            "/apps",
            Some("test-key"),
            json!({
                "name":"api", "image":"nginx:alpine", "route_rules":[rule.clone()]
            }),
        )
        .await;
        let (_, event) = accepted_and_finished(&store, shared).await;
        assert_eq!(event.status, "completed");
        let conflict = post_json(
            &router,
            "/apps",
            Some("test-key"),
            json!({
                "name":"other", "image":"nginx:alpine", "route_rules":[rule]
            }),
        )
        .await;
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
        assert!(
            store
                .find_application_by_name("other")
                .await
                .unwrap()
                .is_none()
        );
        for invalid in [
            json!({"hostname":"blog.home.lan","path_prefix":"/bad","target":"192.0.2.1:8080"}),
            json!({"hostname":"console.home.lan","path_prefix":"/","target":"127.0.0.1:8080"}),
            json!({"hostname":"admin.home.lan","path_prefix":"/","target":"127.0.0.1:8080"}),
            json!({"hostname":"blog.home.lan","path_prefix":"/.well-known/acme-challenge","target":"127.0.0.1:8080"}),
        ] {
            let response = put_json(
                &router,
                &format!("/apps/id/{id}"),
                Some("test-key"),
                json!({"route_rules":[invalid],"pull":false}),
            )
            .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
    }

    #[tokio::test]
    async fn private_grants_validate_references_and_guard_removal() {
        let (router, store) = setup_initialized_app("test-key", "home.lan").await;
        let response = post_json(
            &router,
            "/apps",
            Some("test-key"),
            json!({"name":"api","image":"nginx:alpine"}),
        )
        .await;
        let (consumer, _) = accepted_and_finished(&store, response).await;
        let id = consumer["id"].as_str().unwrap();
        let compose = "services:\n  db:\n    image: postgres:17\n";
        let response = post_json(
            &router,
            "/apps",
            Some("test-key"),
            json!({
                "name":"database", "compose":compose, "publication":{"kind":"unpublished"},
                "network_policy":{"kind":"private","consumers":[id]}
            }),
        )
        .await;
        let (provider, event) = accepted_and_finished(&store, response).await;
        assert_eq!(event.status, "completed");
        assert_eq!(provider["hostname"], "");
        for name in ["api", "database"] {
            assert_eq!(
                delete_req(&router, &format!("/apps/{name}"), Some("test-key"))
                    .await
                    .status(),
                StatusCode::CONFLICT
            );
        }
        let invalid = put_json(
            &router,
            &format!("/apps/id/{}", provider["id"].as_str().unwrap()),
            Some("test-key"),
            json!({
                "network_policy":{"kind":"private","consumers":["missing"]},"pull":false
            }),
        )
        .await;
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
        assert!(store.get_all_env(id).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn public_ca_can_be_downloaded_without_an_api_key() {
        let path =
            std::env::temp_dir().join(format!("self-host-public-ca-{}.pem", std::process::id()));
        std::fs::write(&path, b"public ca").unwrap();

        let response = public_ca_router(path.clone())
            .oneshot(
                Request::builder()
                    .uri("/ca.pem")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        std::fs::remove_file(path).unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/x-pem-file"
        );
        assert_eq!(
            to_bytes(response.into_body(), 1024).await.unwrap(),
            "public ca"
        );
    }

    #[tokio::test]
    async fn http_status_requires_authentication() {
        let (app, _store) = setup_initialized_app("test-key", "home.lan").await;
        let response = send(&app, "/apps/id/example/http-status", None).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn http_status_returns_not_found_for_unknown_application() {
        let (app, _store) = setup_initialized_app("test-key", "home.lan").await;
        let response = send(&app, "/apps/id/example/http-status", Some("test-key")).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn fetching_a_fingerprint_needs_the_host_scope() {
        let (app, store) = setup_initialized_app("test-key", "home.lan").await;
        crate::agent_tests::insert_key(
            &store,
            "readonly0000-secret",
            crate::store::ApiKeyRecord {
                label: "viewer".into(),
                kind: "human".into(),
                scopes: Some(vec!["read".into(), "apps:write".into()]),
                ..Default::default()
            },
        )
        .await;
        let response = post_json(
            &app,
            "/external/fingerprint",
            Some("readonly0000-secret"),
            json!({"upstream": "https://192.168.1.1"}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn fetching_a_fingerprint_refuses_what_an_external_app_refuses() {
        let (app, _store) = setup_initialized_app("test-key", "home.lan").await;
        for (upstream, reason) in [
            ("http://192.168.1.1", "only from an https://"),
            ("https://8.8.8.8", "public address"),
            ("https://router.lan", "names are not supported"),
        ] {
            let response = post_json(
                &app,
                "/external/fingerprint",
                Some("test-key"),
                json!({"upstream": upstream}),
            )
            .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{upstream}");
            let body = to_bytes(response.into_body(), 1 << 16).await.unwrap();
            let text = String::from_utf8(body.to_vec()).unwrap();
            assert!(text.contains(reason), "{upstream}: {text}");
        }
    }

    async fn post_json(app: &Router, uri: &str, api_key: Option<&str>, body: Value) -> Response {
        let mut req = Request::builder().method("POST").uri(uri);
        if let Some(key) = api_key {
            req = req.header(header::AUTHORIZATION, format!("Bearer {key}"));
        }
        req = req.header(header::CONTENT_TYPE, "application/json");
        app.clone()
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap()
    }

    async fn put_json(app: &Router, uri: &str, api_key: Option<&str>, body: Value) -> Response {
        let mut req = Request::builder().method("PUT").uri(uri);
        if let Some(key) = api_key {
            req = req.header(header::AUTHORIZATION, format!("Bearer {key}"));
        }
        req = req.header(header::CONTENT_TYPE, "application/json");
        app.clone()
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap()
    }

    async fn delete_req(app: &Router, uri: &str, api_key: Option<&str>) -> Response {
        let mut req = Request::builder().method("DELETE").uri(uri);
        if let Some(key) = api_key {
            req = req.header(header::AUTHORIZATION, format!("Bearer {key}"));
        }
        app.clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    /// A deploy finishes on a task now, so a test that wants to see its
    /// outcome has to wait for it the same way the console does.
    /// The task's event once the scheduler has run it, whichever way it went.
    async fn finished(store: &FakeStateStore, task_id: &str) -> audit::Event {
        for _ in 0..200 {
            if let Some(event) = audit::read(store).await.unwrap().into_iter().find(|event| {
                event.id == task_id && matches!(event.status.as_str(), "completed" | "failed")
            }) {
                return event;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("task '{task_id}' never finished");
    }

    /// Answers with the task id of a `202`, once the task has finished.
    async fn accepted_and_finished(
        store: &FakeStateStore,
        response: Response,
    ) -> (Value, audit::Event) {
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let body = to_bytes(response.into_body(), 1 << 16).await.unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        let task_id = parsed["task_id"].as_str().expect("a 202 names its task");
        let event = finished(store, task_id).await;
        (parsed, event)
    }

    async fn settle(store: &FakeStateStore, name: &str) -> apps::ApplicationRecord {
        for _ in 0..200 {
            let found = store.find_application_by_name(name).await.unwrap();
            if let Some(app) = found
                && app.status != apps::STATUS_PENDING
            {
                return app;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("the deploy of '{name}' never left pending");
    }

    async fn setup_app(api_key: &str) -> (Router, FakeStateStore, FakeDocker) {
        let store = FakeStateStore::new();
        store.store_state("api_key", api_key).await.unwrap();
        let docker = FakeDocker::new();
        let app = build_app(
            store.clone(),
            Arc::new(docker.clone()),
            Arc::new(routes::FakeRoutes::new()),
            metrics::Metrics::new(),
        );
        (app, store, docker)
    }

    async fn setup_initialized_app(api_key: &str, dns_suffix: &str) -> (Router, FakeStateStore) {
        let store = FakeStateStore::new();
        store.store_state("api_key", api_key).await.unwrap();
        store.store_state("dns_suffix", dns_suffix).await.unwrap();
        let docker = FakeDocker::new();
        let app = build_app(
            store.clone(),
            Arc::new(docker),
            Arc::new(routes::FakeRoutes::new()),
            metrics::Metrics::new(),
        );
        (app, store)
    }

    const HERMES: &str = "services:\n  hermes:\n    image: nousresearch/hermes-agent:latest\n    command: gateway run\n    ports:\n      - \"9119:9119\"\n    volumes:\n      - ~/.hermes:/opt/data\n";

    #[tokio::test]
    async fn deploying_from_compose_records_the_definition_and_its_web_target() {
        let (app, store) = setup_initialized_app("test-key", "home.lan").await;

        let response = post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({"name": "hermes", "compose": HERMES, "web_port": 9119}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["source"], json!("compose"));
        assert_eq!(parsed["image"], json!("nousresearch/hermes-agent:latest"));
        assert_eq!(parsed["web_service"], json!("hermes"));
        assert_eq!(parsed["web_port"], json!(9119));
        assert_eq!(parsed["compose"], json!(HERMES));

        let record = settle(&store, "hermes").await;
        assert_eq!(record.status, apps::STATUS_RUNNING);

        let response = send(&app, &format!("/apps/id/{}", record.id), Some("test-key")).await;
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["status"], json!("running"));
        assert_eq!(parsed["services"][0]["service"], json!("hermes"));
        assert_eq!(
            parsed["services"][0]["container"],
            json!(format!("sf-app-{}-hermes", record.id))
        );
        assert_eq!(parsed["services"][0]["state"], json!("running"));
    }

    /// The daemon samples Docker and folds its own counters on a minute
    /// (ADR-0020); the API answers what it holds. One tick here stands in
    /// for the collector's timer.
    #[tokio::test]
    async fn metrics_serve_application_samples_and_platform_counters() {
        let store = FakeStateStore::new();
        store.store_state("api_key", "test-key").await.unwrap();
        store.store_state("dns_suffix", "home.lan").await.unwrap();
        let docker = FakeDocker::new();
        let metrics = metrics::Metrics::new();
        let app = build_app(
            store.clone(),
            Arc::new(docker.clone()),
            Arc::new(routes::FakeRoutes::new()),
            metrics.clone(),
        );

        post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({"name": "hermes", "compose": HERMES}),
        )
        .await;
        let record = settle(&store, "hermes").await;

        metrics::collect_once(
            &store,
            &docker,
            &environments::FakeVmRuntime,
            &native::lifecycle::HostRuntime::default(),
            &metrics,
        )
        .await;

        let response = send(&app, "/metrics", Some("test-key")).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 16384).await.unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            parsed["interval_seconds"],
            json!(metrics::DEFAULT_INTERVAL.as_secs())
        );
        assert_eq!(parsed["proxy"], json!([]));
        let series = &parsed["applications"][0];
        assert_eq!(series["id"], json!(record.id));
        let sample = &series["samples"][0];
        assert_eq!(sample["cpu_percent"], json!(1.25));
        assert_eq!(sample["memory_bytes"], json!(32 * 1024 * 1024));
        assert_eq!(sample["rx_bytes"], json!(1024));
        // Every container of the Application is charted on its own, keyed by
        // the name the Services table shows.
        let containers = series["containers"].as_array().unwrap();
        assert!(!containers.is_empty());
        assert!(containers.iter().all(|container| {
            container["container"]
                .as_str()
                .is_some_and(|name| !name.is_empty())
                && container["samples"]
                    .as_array()
                    .is_some_and(|s| s.len() == 1)
        }));
        assert_eq!(parsed["platform"].as_array().map(Vec::len), Some(1));

        let response = send(&app, "/metrics", None).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn inspecting_a_compose_file_lists_its_services_and_ports() {
        let (app, _) = setup_initialized_app("test-key", "home.lan").await;

        let response = post_json(
            &app,
            "/compose/inspect",
            Some("test-key"),
            json!({"compose": "services:\n  hermes:\n    image: x\n    ports:\n      - \"8642:8642\"\n      - \"9119:9119\"\n    volumes:\n      - ~/.hermes:/opt/data\n  db:\n    image: postgres\n    command: [\"postgres\", \"-c\", \"max_connections=50\"]\n    volumes:\n      - pgdata:/var/lib/postgresql\n"}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            parsed,
            json!({
                "services": [
                    {"name": "hermes", "image": "x", "ports": [
                        {"host": 8642, "container": 8642},
                        {"host": 9119, "container": 9119}
                    ], "volumes": [
                        {"source": "~/.hermes", "target": "/opt/data", "kind": "data", "data_path": "data/.hermes"}
                    ]},
                    {"name": "db", "image": "postgres", "command": "postgres -c max_connections=50", "ports": [], "volumes": [
                        {"source": "pgdata", "target": "/var/lib/postgresql", "kind": "named"}
                    ]}
                ],
                "web_service": "hermes",
                "web_port": 8642
            })
        );

        let response = post_json(
            &app,
            "/compose/inspect",
            Some("test-key"),
            json!({"compose": "services: ["}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn an_unsupported_compose_key_is_a_bad_request_that_names_it() {
        let (app, store) = setup_initialized_app("test-key", "home.lan").await;

        let response = post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({"name": "hermes", "compose": "services:\n  h:\n    image: x\n    network_mode: host\n", "web_port": 80}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["error"], json!("invalid Compose definition"));
        assert_eq!(
            parsed["caused_by"],
            json!(["service 'h': 'network_mode' is not supported"])
        );
        assert!(store.list_applications().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn stop_start_and_restart_are_tasks_that_leave_the_application_as_asked() {
        let (app, store) = setup_initialized_app("test-key", "home.lan").await;
        post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({"name": "hermes", "compose": HERMES}),
        )
        .await;
        let record = settle(&store, "hermes").await;

        let response = post_json(
            &app,
            &format!("/apps/id/{}/stop", record.id),
            Some("test-key"),
            json!({}),
        )
        .await;
        let (parsed, event) = accepted_and_finished(&store, response).await;
        assert_eq!(parsed["id"], json!(record.id));
        assert_eq!(event.status, "completed");
        assert_eq!(event.action, "stop");
        let response = send(&app, &format!("/apps/id/{}", record.id), Some("test-key")).await;
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["status"], json!("stopped"));
        assert_eq!(parsed["services"][0]["state"], json!("exited"));

        for verb in ["start", "restart"] {
            let response = post_json(
                &app,
                &format!("/apps/id/{}/{verb}", record.id),
                Some("test-key"),
                json!({}),
            )
            .await;
            let (_, event) = accepted_and_finished(&store, response).await;
            assert_eq!(event.status, "completed", "{verb}");
            let response = send(&app, &format!("/apps/id/{}", record.id), Some("test-key")).await;
            let body = to_bytes(response.into_body(), 4096).await.unwrap();
            let parsed: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(parsed["status"], json!("running"), "{verb}");
        }

        let response = post_json(&app, "/apps/id/nope/start", Some("test-key"), json!({})).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    async fn setup_external() -> (Router, FakeStateStore, FakeDocker, Arc<routes::FakeRoutes>) {
        let store = FakeStateStore::new();
        store.store_state("api_key", "test-key").await.unwrap();
        store.store_state("dns_suffix", "home.lan").await.unwrap();
        let docker = FakeDocker::new();
        let route_store = Arc::new(routes::FakeRoutes::new());
        let app = build_app(
            store.clone(),
            Arc::new(docker.clone()),
            route_store.clone(),
            metrics::Metrics::new(),
        );
        (app, store, docker, route_store)
    }

    #[tokio::test]
    async fn an_external_application_is_routed_and_its_lifecycle_never_reaches_docker() {
        let (app, store, docker, route_store) = setup_external().await;
        let pin = "ab".repeat(32);
        let response = post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({
                "name": "router",
                "hostname": "router.home.lan",
                "runtime": {"kind": "external", "upstream": "https://192.168.1.1", "pin": pin},
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let record = store
            .find_application_by_name("router")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record.status, apps::STATUS_RUNNING);
        assert_eq!(record.source, apps::SOURCE_EXTERNAL);
        assert_eq!(record.web_target_port, None);
        assert_eq!(
            record.runtime,
            Runtime::External(store::ExternalDefinition {
                upstream: "https://192.168.1.1:443".into(),
                pin: Some(["AB"; 32].join(":")),
            })
        );
        let published = route_store.get(&record.id).unwrap();
        assert_eq!(published.hostnames, ["router.home.lan"]);
        assert_eq!(published.target, Some("192.168.1.1:443".parse().unwrap()));

        let response = post_json(
            &app,
            &format!("/apps/id/{}/stop", record.id),
            Some("test-key"),
            json!({}),
        )
        .await;
        let (_, event) = accepted_and_finished(&store, response).await;
        assert_eq!(event.status, "completed");
        assert_eq!(
            store
                .get_application(&record.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            apps::STATUS_STOPPED
        );
        assert_eq!(route_store.get(&record.id), None);

        for verb in ["start", "restart"] {
            let response = post_json(
                &app,
                &format!("/apps/id/{}/{verb}", record.id),
                Some("test-key"),
                json!({}),
            )
            .await;
            let (_, event) = accepted_and_finished(&store, response).await;
            assert_eq!(event.status, "completed", "{verb}");
            assert_eq!(
                store
                    .get_application(&record.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                apps::STATUS_RUNNING,
                "{verb}"
            );
            assert!(route_store.get(&record.id).is_some(), "{verb}");
        }

        let response = send(
            &app,
            &format!("/apps/id/{}/logs", record.id),
            Some("test-key"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("External Application"));
        for path in ["containers", "processes"] {
            let response = send(
                &app,
                &format!("/apps/id/{}/{path}", record.id),
                Some("test-key"),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            let body = to_bytes(response.into_body(), 4096).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&body).unwrap(),
                json!([]),
                "{path}"
            );
        }
        let response = post_json(
            &app,
            "/apps/router/env",
            Some("test-key"),
            json!({"key": "A", "value": "b"}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);

        let response = delete_req(&app, "/apps/router", Some("test-key")).await;
        let (_, event) = accepted_and_finished(&store, response).await;
        assert_eq!(event.status, "completed");
        assert!(store.list_applications().await.unwrap().is_empty());
        assert_eq!(route_store.get(&record.id), None);

        assert!(docker.apps.lock().unwrap().is_empty());
        assert!(docker.pulled.lock().unwrap().is_empty());
        assert!(docker.projects.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_external_upstream_off_the_private_lan_is_refused_by_rule() {
        let (app, store, _, _) = setup_external().await;
        for (upstream, rule) in [
            ("http://127.0.0.1:8080", "loopback"),
            ("http://[::1]:8080", "loopback"),
            ("http://169.254.169.254", "link-local"),
            ("https://8.8.8.8", "public"),
            ("https://[2001:db8::1]", "public"),
            ("https://router.lan", "names are not supported"),
            ("http://172.17.0.2", "Docker bridge"),
        ] {
            let response = post_json(
                &app,
                "/apps",
                Some("test-key"),
                json!({"name": "router", "runtime": {"kind": "external", "upstream": upstream}}),
            )
            .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{upstream}");
            let body = to_bytes(response.into_body(), 4096).await.unwrap();
            let parsed: Value = serde_json::from_slice(&body).unwrap();
            let error = parsed["error"].as_str().unwrap();
            assert!(error.contains(rule), "{upstream}: {error}");
        }
        let response = post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({
                "name": "router",
                "image": "nginx",
                "runtime": {"kind": "external", "upstream": "https://192.168.1.1"},
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(store.list_applications().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_restart_pulls_when_asked_or_when_the_setting_says_so() {
        let (app, store, docker) = setup_app("test-key").await;
        store.store_state("dns_suffix", "home.lan").await.unwrap();
        post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({"name": "hermes", "compose": HERMES}),
        )
        .await;
        let record = settle(&store, "hermes").await;
        let image = "nousresearch/hermes-agent:latest";
        docker
            .registry
            .lock()
            .unwrap()
            .insert(image.into(), format!("sha256:{}", "b".repeat(64)));
        let restart = format!("/apps/id/{}/restart", record.id);
        let pulls = || docker.pulled.lock().unwrap().len();

        // The setting is off, so a restart that does not say does not pull.
        let response = post_json(&app, &restart, Some("test-key"), json!({})).await;
        let (_, event) = accepted_and_finished(&store, response).await;
        assert_eq!(event.status, "completed");
        assert_eq!(pulls(), 0);
        assert_eq!(event.changes, None);

        let response = post_json(&app, &restart, Some("test-key"), json!({"pull": true})).await;
        let (_, event) = accepted_and_finished(&store, response).await;
        assert_eq!(event.status, "completed");
        assert_eq!(pulls(), 1);
        assert_eq!(
            event.changes,
            Some(vec![audit::Change {
                setting: image.into(),
                from: "none".into(),
                to: "sha256:bbbbbbbbbbbb".into(),
            }])
        );

        put_json(
            &app,
            "/settings",
            Some("test-key"),
            json!({"pullNewerImages": true}),
        )
        .await;
        let response = post_json(&app, &restart, Some("test-key"), json!({})).await;
        accepted_and_finished(&store, response).await;
        assert_eq!(pulls(), 2);

        // The request overrides the setting either way.
        let response = post_json(&app, &restart, Some("test-key"), json!({"pull": false})).await;
        accepted_and_finished(&store, response).await;
        assert_eq!(pulls(), 2);
    }

    #[tokio::test]
    async fn saving_and_redeploying_pulls_when_asked() {
        let (app, store, docker) = setup_app("test-key").await;
        store.store_state("dns_suffix", "home.lan").await.unwrap();
        post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({"name": "hermes", "compose": HERMES}),
        )
        .await;
        let record = settle(&store, "hermes").await;
        docker.registry.lock().unwrap().insert(
            "nousresearch/hermes-agent:latest".into(),
            format!("sha256:{}", "e".repeat(64)),
        );

        let response = put_json(
            &app,
            &format!("/apps/id/{}", record.id),
            Some("test-key"),
            json!({"pull": true}),
        )
        .await;
        let (_, event) = accepted_and_finished(&store, response).await;
        assert_eq!(event.action, "configure");
        assert_eq!(event.status, "completed");
        assert_eq!(docker.pulled.lock().unwrap().len(), 1);
        assert_eq!(
            event.changes.map(|changes| changes[0].to.clone()),
            Some("sha256:eeeeeeeeeeee".into())
        );
    }

    #[tokio::test]
    async fn a_service_that_exited_is_reported_as_failed_and_its_logs_still_stream() {
        let store = FakeStateStore::new();
        store.store_state("api_key", "test-key").await.unwrap();
        store.store_state("dns_suffix", "home.lan").await.unwrap();
        let docker = FakeDocker::new();
        let app = build_app(
            store.clone(),
            Arc::new(docker.clone()),
            Arc::new(routes::FakeRoutes::new()),
            metrics::Metrics::new(),
        );
        post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({"name": "hermes", "compose": HERMES}),
        )
        .await;
        let record = settle(&store, "hermes").await;

        docker.exit_container(&format!("sf-app-{}-hermes", record.id), 137);

        let response = send(&app, "/apps", Some("test-key")).await;
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed[0]["status"], json!("failed"));
        assert_eq!(
            parsed[0]["last_error"]["error"],
            json!("the Application is not running")
        );
        assert_eq!(
            parsed[0]["last_error"]["caused_by"][0],
            json!("service 'hermes' exited with code 137 after 3 restarts")
        );
        assert_eq!(parsed[0]["services"][0]["exit_code"], json!(137));

        // What the container printed before it died is the whole story.
        let response = send(
            &app,
            &format!("/apps/id/{}/logs", record.id),
            Some("test-key"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let text = String::from_utf8_lossy(&body).to_string();
        assert!(text.contains("hermes  | [fake] log line 1"), "{text}");
        assert!(!text.contains("event: notice"));
    }

    #[tokio::test]
    async fn failed_deploy_still_records_the_application() {
        let store = FakeStateStore::new();
        store.store_state("api_key", "test-key").await.unwrap();
        store.store_state("dns_suffix", "home.lan").await.unwrap();
        let docker = FakeDocker::failing_pull("no such image: nginx:typo");
        let app = build_app(
            store.clone(),
            Arc::new(docker),
            Arc::new(routes::FakeRoutes::new()),
            metrics::Metrics::new(),
        );

        let response = post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({"name": "blog", "image": "nginx:typo"}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);

        // The deploy failed, but the Application is on record — otherwise the
        // operator would have to retype it instead of fixing the image.
        let saved = settle(&store, "blog").await;
        assert_eq!(saved.status, apps::STATUS_FAILED);
        assert_eq!(saved.image, "nginx:typo");
        // The Platform's framing and what Docker said stay apart, so the
        // console can put one in the alert's title and the other in its body.
        let report = saved.last_error.unwrap();
        assert_eq!(report.error, "failed to deploy the Application");
        assert!(report.caused_by.iter().any(|c| c.contains("nginx:typo")));
    }

    #[tokio::test]
    async fn renaming_an_application_leaves_its_container_alone() {
        let store = FakeStateStore::new();
        store.store_state("api_key", "test-key").await.unwrap();
        store.store_state("dns_suffix", "home.lan").await.unwrap();
        let docker = FakeDocker::new();
        let apps_handle = docker.apps.clone();
        let app = build_app(
            store.clone(),
            Arc::new(docker),
            Arc::new(routes::FakeRoutes::new()),
            metrics::Metrics::new(),
        );

        post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({"name": "blog", "image": "nginx:alpine"}),
        )
        .await;
        settle(&store, "blog").await;
        let before = apps_handle.lock().unwrap().len();
        let id = store
            .find_application_by_name("blog")
            .await
            .unwrap()
            .unwrap()
            .id;

        let response = put_json(
            &app,
            &format!("/apps/id/{id}"),
            Some("test-key"),
            json!({"name": "weblog"}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);

        // A rename is a row update. Docker must not have been asked to start
        // anything a second time.
        assert_eq!(apps_handle.lock().unwrap().len(), before);
        let renamed = store.get_application(&id).await.unwrap().unwrap();
        assert_eq!(renamed.name, "weblog");
        assert_eq!(renamed.status, apps::STATUS_RUNNING);
    }

    #[tokio::test]
    async fn logs_by_id_streams_the_application_container() {
        let (app, store) = setup_initialized_app("test-key", "home.lan").await;

        let _ = post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({"name": "blog", "image": "nginx:alpine"}),
        )
        .await;
        let record = settle(&store, "blog").await;
        assert_eq!(record.status, apps::STATUS_RUNNING);

        let response = send(
            &app,
            &format!("/apps/id/{}/logs", record.id),
            Some("test-key"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);

        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let text = String::from_utf8_lossy(&body).to_string();
        assert!(text.contains("[fake] log line 1"));
        assert!(text.contains("[fake] log line 3"));
        assert!(!text.contains("event: notice"));
    }

    #[tokio::test]
    async fn logs_by_id_finds_a_compose_service_by_application_identity() {
        let store = FakeStateStore::new();
        store.store_state("api_key", "test-key").await.unwrap();
        let record = apps::ApplicationRecord {
            id: "compose-app".into(),
            name: "hermes".into(),
            hostname: "hermes.home.lan".into(),
            aliases: vec![],
            image: "hermes:latest".into(),
            status: apps::STATUS_RUNNING.into(),
            source: "image".into(),
            git: None,
            git_build: None,
            last_error: None,
            compose: None,
            web_service: None,
            web_port: None,
            web_target_port: None,
            development: None,
            runtime: Default::default(),
            publication: Default::default(),
            variable_delivery: VariableDelivery::Referenced,
            route_rules: Vec::new(),
            redirects: Vec::new(),
            rewrite_host: None,
            network_policy: Default::default(),
        };
        store.insert_application(&record).await.unwrap();
        let docker = FakeDocker::new();
        docker
            .apps
            .lock()
            .unwrap()
            .push(crate::docker::ApplicationContainer {
                name: "sf-app-compose-app-hermes".into(),
                image: record.image.clone(),
                labels: apps::identity_labels(&record.id, &record.name),
                network: crate::docker::APP_NETWORK.into(),
                additional_networks: Vec::new(),
                ports: vec![],
                env: vec![],
            });
        {
            let mut containers = docker.apps.lock().unwrap();
            let mut worker = containers[0].clone();
            worker.name = "sf-app-compose-app-worker".into();
            containers.push(worker);
            let mut other = containers[0].clone();
            other.name = "sf-app-other-hermes".into();
            other.labels = apps::identity_labels("other", "other");
            containers.push(other);
        }
        let app = build_app(
            store,
            Arc::new(docker),
            Arc::new(routes::FakeRoutes::new()),
            metrics::Metrics::new(),
        );
        let response = send(&app, "/apps/id/compose-app/containers", Some("test-key")).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Vec<String>>(&body).unwrap(),
            ["sf-app-compose-app-hermes", "sf-app-compose-app-worker"]
        );
        let response = send(
            &app,
            "/apps/id/compose-app/logs?container=sf-app-compose-app-worker",
            Some("test-key"),
        )
        .await;
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("from sf-app-compose-app-worker"));
        for container in ["sf-app-other-hermes", "sf-system-db"] {
            let response = send(
                &app,
                &format!("/apps/id/compose-app/logs?container={container}"),
                Some("test-key"),
            )
            .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
        let response = send(&app, "/apps/id/compose-app/logs", Some("test-key")).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("[fake] log line 1"), "{text}");
        assert!(!text.contains("not running"), "{text}");
    }

    #[tokio::test]
    async fn logs_by_id_says_when_there_is_nothing_to_stream() {
        let store = FakeStateStore::new();
        store.store_state("api_key", "test-key").await.unwrap();
        store.store_state("dns_suffix", "home.lan").await.unwrap();
        let docker = FakeDocker::failing_pull("no such image: nginx:typo");
        let app = build_app(
            store.clone(),
            Arc::new(docker),
            Arc::new(routes::FakeRoutes::new()),
            metrics::Metrics::new(),
        );

        let _ = post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({"name": "blog", "image": "nginx:typo"}),
        )
        .await;
        let record = settle(&store, "blog").await;
        assert_eq!(record.status, apps::STATUS_FAILED);

        let response = send(
            &app,
            &format!("/apps/id/{}/logs", record.id),
            Some("test-key"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);

        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let text = String::from_utf8_lossy(&body).to_string();
        assert!(text.contains("event: notice"));
        assert!(text.contains("failed to deploy"));
        assert!(!text.contains("[fake] log line"));
    }

    #[tokio::test]
    async fn logs_by_id_returns_404_for_an_unknown_id() {
        let (app, _) = setup_initialized_app("test-key", "home.lan").await;

        let response = send(&app, "/apps/id/does-not-exist/logs", Some("test-key")).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    /// The Platform ran its state store and then its proxy in containers, and
    /// the console listed them here. It runs neither now; the endpoints that
    /// served that list are gone with it.
    #[tokio::test]
    async fn nothing_of_the_platform_runs_in_a_container_any_more() {
        let (app, _) = setup_initialized_app("test-key", "home.lan").await;

        let response = send(&app, "/system", Some("test-key")).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        let response = send(&app, "/system/proxy/logs", Some("test-key")).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn health_returns_200_with_valid_api_key() {
        let (app, _, _) = setup_app("secret-key").await;
        let response = send(&app, "/health", Some("secret-key")).await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn health_returns_401_without_api_key() {
        let (app, _, _) = setup_app("secret-key").await;
        let response = send(&app, "/health", None).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn health_returns_401_with_invalid_api_key() {
        let (app, _, _) = setup_app("secret-key").await;
        let response = send(&app, "/health", Some("wrong-key")).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn health_returns_json_status_ok_with_valid_api_key() {
        let (app, _, _) = setup_app("secret-key").await;
        let response = send(&app, "/health", Some("secret-key")).await;
        assert_eq!(response.status(), StatusCode::OK);

        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            parsed,
            json!({"status": "ok", "version": env!("CARGO_PKG_VERSION")})
        );
    }

    #[tokio::test]
    async fn health_is_degraded_and_names_each_failed_workload() {
        let (app, store, _) = setup_app("secret-key").await;
        for (id, name, status) in [
            ("web", "web", apps::STATUS_FAILED),
            ("db", "teste", apps::STATUS_FAILED),
            ("idle", "idle", apps::STATUS_STOPPED),
        ] {
            store
                .insert_application(&apps::ApplicationRecord {
                    id: id.into(),
                    name: name.into(),
                    hostname: String::new(),
                    aliases: vec![],
                    image: "nginx:alpine".into(),
                    status: status.into(),
                    source: "image".into(),
                    git: None,
                    git_build: None,
                    last_error: None,
                    compose: None,
                    web_service: None,
                    web_port: None,
                    web_target_port: None,
                    development: None,
                    runtime: Default::default(),
                    publication: Default::default(),
                    variable_delivery: VariableDelivery::Referenced,
                    route_rules: Vec::new(),
                    redirects: Vec::new(),
                    rewrite_host: None,
                    network_policy: Default::default(),
                })
                .await
                .unwrap();
        }
        postgres::DATABASES
            .upsert(
                &store,
                &postgres::Database {
                    application_id: "db".into(),
                    major: 18,
                    volume: "teste_data".into(),
                    native_port: None,
                    custom_image: None,
                },
            )
            .await
            .unwrap();

        let response = send(&app, "/health", Some("secret-key")).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let mut parsed: Value = serde_json::from_slice(&body).unwrap();
        parsed["failing"]
            .as_array_mut()
            .unwrap()
            .sort_by_key(|workload| workload["id"].as_str().unwrap().to_owned());
        assert_eq!(
            parsed,
            json!({
                "status": "degraded",
                "version": env!("CARGO_PKG_VERSION"),
                "failing": [
                    {"id": "db", "name": "teste", "kind": "database"},
                    {"id": "web", "name": "web", "kind": "application"}
                ]
            })
        );
    }

    #[tokio::test]
    async fn variable_names_list_a_container_application_without_its_values() {
        let (app, store, _) = setup_app("secret-key").await;
        store
            .insert_application(&apps::ApplicationRecord {
                id: "web".into(),
                name: "web".into(),
                hostname: String::new(),
                aliases: vec![],
                image: "nginx:alpine".into(),
                status: apps::STATUS_RUNNING.into(),
                source: "image".into(),
                git: None,
                git_build: None,
                last_error: None,
                compose: None,
                web_service: None,
                web_port: None,
                web_target_port: None,
                development: None,
                runtime: Default::default(),
                publication: Default::default(),
                variable_delivery: VariableDelivery::Referenced,
                route_rules: Vec::new(),
                redirects: Vec::new(),
                rewrite_host: None,
                network_policy: Default::default(),
            })
            .await
            .unwrap();
        store.set_env("web", "API_KEY", "sk-secret").await.unwrap();
        store.set_env("web", "LOG_LEVEL", "info").await.unwrap();

        let response = send(&app, "/apps/id/web/variable-names", Some("secret-key")).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        assert!(!String::from_utf8_lossy(&body).contains("sk-secret"));
        let mut names: Vec<String> = serde_json::from_slice(&body).unwrap();
        names.sort();
        assert_eq!(names, ["API_KEY", "LOG_LEVEL"]);
    }

    #[tokio::test]
    async fn a_route_change_rewrites_the_routes_without_rebuilding_a_git_application() {
        let store = FakeStateStore::new();
        store.store_state("api_key", "test-key").await.unwrap();
        store.store_state("dns_suffix", "home.lan").await.unwrap();
        let docker = FakeDocker::new();
        let route_store = Arc::new(routes::FakeRoutes::new());
        let app = build_app(
            store.clone(),
            Arc::new(docker.clone()),
            route_store.clone(),
            metrics::Metrics::new(),
        );
        let git: source::GitSource =
            serde_json::from_value(json!({"repository": "https://git.example.invalid/blog.git"}))
                .unwrap();
        store
            .insert_application(&apps::ApplicationRecord {
                id: "blog".into(),
                name: "blog".into(),
                hostname: "blog.home.lan".into(),
                aliases: vec![],
                image: "self-host-blog:built".into(),
                status: apps::STATUS_RUNNING.into(),
                source: apps::SOURCE_GIT.into(),
                git: Some(git),
                git_build: None,
                last_error: None,
                compose: None,
                web_service: None,
                web_port: None,
                web_target_port: Some(20001),
                development: None,
                runtime: Default::default(),
                publication: Default::default(),
                variable_delivery: VariableDelivery::Referenced,
                route_rules: Vec::new(),
                redirects: Vec::new(),
                rewrite_host: None,
                network_policy: Default::default(),
            })
            .await
            .unwrap();

        let redirect = json!({"pattern": "^https://www\\.home\\.lan/(.*)$", "replacement": "https://blog.home.lan/${1}", "permanent": true});
        let response = put_json(
            &app,
            "/apps/id/blog/routes",
            Some("test-key"),
            json!({
                "aliases": ["www.home.lan"],
                "route_rules": [{"hostname": "blog.home.lan", "path_prefix": "/api", "strip_prefix": true}],
                "rewrite_host": true,
                "redirects": [redirect.clone()],
            }),
        )
        .await;

        // Answered at once: no task, no build, no pull.
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 1 << 16).await.unwrap();
        let answered: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(answered["redirects"], json!([redirect]));
        assert!(docker.built.lock().unwrap().is_empty());
        assert!(docker.pulled.lock().unwrap().is_empty());
        let saved = store.get_application("blog").await.unwrap().unwrap();
        assert_eq!(saved.status, apps::STATUS_RUNNING);
        assert_eq!(saved.aliases, ["www.home.lan"]);
        assert_eq!(saved.rewrite_host, Some(true));
        assert_eq!(saved.redirects[0].replacement, "https://blog.home.lan/${1}");

        // A redirect that does not compile is refused without touching the saved ones.
        let response = put_json(
            &app,
            "/apps/id/blog/routes",
            Some("test-key"),
            json!({"redirects": [{"pattern": "^https://(", "replacement": "https://blog.home.lan/"}]}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            store
                .get_application("blog")
                .await
                .unwrap()
                .unwrap()
                .redirects,
            saved.redirects
        );
        let published = route_store.get("blog").unwrap();
        assert!(published.answers_on("www.home.lan"));
        assert_eq!(published.route_rules, saved.route_rules);
        assert_eq!(published.route_rules[0].target, None);
        assert!(audit::read(&store).await.unwrap().iter().any(|event| {
            event.action == "configure" && event.subject.id == "blog" && event.status == "completed"
        }));
    }

    #[tokio::test]
    async fn unknown_route_returns_401_without_api_key() {
        let (app, _, _) = setup_app("secret-key").await;
        let response = send(&app, "/nonexistent", None).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn unknown_route_returns_404_with_valid_api_key() {
        let (app, _, _) = setup_app("secret-key").await;
        let response = send(&app, "/nonexistent", Some("secret-key")).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn constant_time_eq_matches_identical_strings() {
        assert!(constant_time_eq("secret", "secret"));
    }

    #[test]
    fn constant_time_eq_rejects_different_strings() {
        assert!(!constant_time_eq("secret", "wrong"));
    }

    #[test]
    fn constant_time_eq_rejects_different_lengths() {
        assert!(!constant_time_eq("short", "longer"));
    }

    #[tokio::test]
    async fn bootstrap_status_returns_initialized_false_when_not_initialized() {
        let store = FakeStateStore::new();
        let docker = FakeDocker::new();
        let app = build_app(
            store.clone(),
            Arc::new(docker),
            Arc::new(routes::FakeRoutes::new()),
            metrics::Metrics::new(),
        );

        // Store an API key so auth passes
        store.store_state("api_key", "test-key").await.unwrap();

        let response = send(&app, "/bootstrap/status", Some("test-key")).await;
        assert_eq!(response.status(), StatusCode::OK);

        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["initialized"], json!(false));
        assert_eq!(parsed["dns_suffix"], json!(null));
        assert_eq!(parsed.get("host_ip"), Some(&Value::Null));
    }

    #[tokio::test]
    async fn bootstrap_status_returns_initialized_true_with_dns_suffix() {
        let store = FakeStateStore::new();
        store.store_state("api_key", "test-key").await.unwrap();
        store.store_state("dns_suffix", "home.lan").await.unwrap();

        let docker = FakeDocker::new();
        let app = build_app(
            store,
            Arc::new(docker),
            Arc::new(routes::FakeRoutes::new()),
            metrics::Metrics::new(),
        );

        let response = send(&app, "/bootstrap/status", Some("test-key")).await;
        assert_eq!(response.status(), StatusCode::OK);

        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["initialized"], json!(true));
        assert_eq!(parsed["dns_suffix"], json!("home.lan"));
        assert_eq!(parsed.get("host_ip"), Some(&Value::Null));
    }

    #[tokio::test]
    async fn bootstrap_status_returns_401_without_api_key() {
        let store = FakeStateStore::new();
        store.store_state("api_key", "test-key").await.unwrap();
        let docker = FakeDocker::new();
        let app = build_app(
            store,
            Arc::new(docker),
            Arc::new(routes::FakeRoutes::new()),
            metrics::Metrics::new(),
        );

        let response = send(&app, "/bootstrap/status", None).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn bootstrap_init_persists_state_and_is_visible_through_api() {
        let store = FakeStateStore::new();

        let result = bootstrap::BootstrapResult {
            dns_suffix: "myhost.lan".into(),
            api_key: "generated-key".into(),
            api_listen_addr: "192.168.1.100:3721".into(),
            host_ip: "192.168.1.100".into(),
            host_addresses: vec!["192.168.1.100".parse().unwrap()],
            execution_unavailable: None,
        };

        bootstrap::persist_bootstrap_state(&store, &result)
            .await
            .expect("persist should succeed");

        let docker = FakeDocker::new();
        let app = build_app(
            store,
            Arc::new(docker),
            Arc::new(routes::FakeRoutes::new()),
            metrics::Metrics::new(),
        );

        let response = send(&app, "/bootstrap/status", Some("generated-key")).await;
        assert_eq!(response.status(), StatusCode::OK);

        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["initialized"], json!(true));
        assert_eq!(parsed["dns_suffix"], json!("myhost.lan"));
        assert_eq!(parsed["host_ip"], json!("192.168.1.100"));
    }

    #[tokio::test]
    async fn persist_bootstrap_state_fails_when_already_initialized() {
        let store = FakeStateStore::new();

        let result1 = bootstrap::BootstrapResult {
            dns_suffix: "first.lan".into(),
            api_key: "key1".into(),
            api_listen_addr: "127.0.0.1:3721".into(),
            host_ip: "127.0.0.1".into(),
            host_addresses: vec![],
            execution_unavailable: None,
        };

        bootstrap::persist_bootstrap_state(&store, &result1)
            .await
            .expect("first persist should succeed");

        let result2 = bootstrap::BootstrapResult {
            dns_suffix: "second.lan".into(),
            api_key: "key2".into(),
            api_listen_addr: "127.0.0.1:3721".into(),
            host_ip: "127.0.0.1".into(),
            host_addresses: vec![],
            execution_unavailable: None,
        };

        let err = bootstrap::persist_bootstrap_state(&store, &result2)
            .await
            .expect_err("second persist should fail");

        assert!(matches!(err, bootstrap::BootstrapError::AlreadyInitialized));
    }

    #[tokio::test]
    async fn deploy_application_from_image_returns_hostname_under_dns_suffix() {
        let (app, store) = setup_initialized_app("test-key", "home.lan").await;

        let response = post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({"name": "blog", "image": "nginx:alpine"}),
        )
        .await;

        // Accepted, not done: the answer comes back with the row as written,
        // before Docker has been asked for anything.
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["name"], json!("blog"));
        assert_eq!(parsed["hostname"], json!("blog.home.lan"));
        assert_eq!(parsed["image"], json!("nginx:alpine"));
        assert_eq!(parsed["status"], json!("pending"));

        assert_eq!(settle(&store, "blog").await.status, apps::STATUS_RUNNING);
    }

    #[tokio::test]
    async fn deploy_application_accepts_hostname_aliases() {
        let (app, store) = setup_initialized_app("test-key", "home.lan").await;

        let response = post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({
                "name": "blog",
                "image": "nginx:alpine",
                "hostname": "writing.home.lan",
                "aliases": ["blog.home.lan"]
            }),
        )
        .await;

        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["hostname"], json!("writing.home.lan"));
        assert_eq!(parsed["aliases"], json!(["blog.home.lan"]));
        assert_eq!(settle(&store, "blog").await.status, apps::STATUS_RUNNING);
    }

    #[tokio::test]
    async fn a_request_that_predates_runtime_and_publication_answers_with_the_defaults() {
        let (app, _store) = setup_initialized_app("test-key", "home.lan").await;

        let response = post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({"name": "blog", "image": "nginx"}),
        )
        .await;

        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["hostname"], json!("blog.home.lan"));
        assert_eq!(parsed["runtime"], json!({"kind": "container"}));
        assert_eq!(parsed["publication"], json!({"kind": "web"}));
        assert_eq!(parsed["variable_delivery"], json!("referenced"));
    }

    #[tokio::test]
    async fn an_unpublished_request_answers_with_an_empty_hostname_and_no_route() {
        let store = FakeStateStore::new();
        store.store_state("api_key", "test-key").await.unwrap();
        store.store_state("dns_suffix", "home.lan").await.unwrap();
        let routes = Arc::new(routes::FakeRoutes::new());
        let app = build_app(
            store.clone(),
            Arc::new(FakeDocker::new()),
            routes.clone(),
            metrics::Metrics::new(),
        );

        let response = post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({
                "name": "worker",
                "compose": "services:\n  worker:\n    image: alpine\n    command: sleep infinity\n",
                "publication": {"kind": "unpublished"}
            }),
        )
        .await;

        let (parsed, event) = accepted_and_finished(&store, response).await;
        assert_eq!(event.status, "completed", "{:?}", event.error);
        assert_eq!(parsed["hostname"], json!(""));
        assert_eq!(parsed["aliases"], json!([]));
        assert_eq!(parsed["publication"], json!({"kind": "unpublished"}));
        assert_eq!(parsed["runtime"], json!({"kind": "container"}));
        assert!(parsed.get("web_service").is_none(), "{parsed}");
        assert!(parsed.get("web_port").is_none(), "{parsed}");
        let record = settle(&store, "worker").await;
        assert_eq!(record.status, apps::STATUS_RUNNING);
        assert_eq!(record.web_target_port, None);
        assert_eq!(routes.get(&record.id), None, "no route, no Host port");
    }

    #[tokio::test]
    async fn an_unpublished_request_with_a_hostname_is_refused() {
        let (app, store) = setup_initialized_app("test-key", "home.lan").await;

        let response = post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({
                "name": "worker",
                "image": "alpine",
                "hostname": "worker.home.lan",
                "publication": {"kind": "unpublished"}
            }),
        )
        .await;

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            parsed["error"],
            json!("invalid Application Hostname: an unpublished Application has no Hostname")
        );
        assert!(store.list_applications().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_native_request_with_a_foreign_account_is_refused_and_records_nothing() {
        let (app, store) = setup_initialized_app("test-key", "home.lan").await;

        let response = post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({
                "name": "api",
                "runtime": {
                    "kind": "native",
                    "account": "sf-app-api",
                    "command": ["/opt/api/bin/serve"],
                    "port": 8080,
                    "limits": {"memory_bytes": 268435456}
                }
            }),
        )
        .await;

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert!(
            parsed["error"].as_str().unwrap().starts_with(
                "invalid native Application: native Application Account must be sf-app-"
            )
        );
        assert!(store.list_applications().await.unwrap().is_empty());

        // The same with a definition beside it.
        let response = post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({
                "name": "api",
                "image": "nginx",
                "runtime": {"kind": "native", "account": "sf-app-api", "command": ["/opt/api/bin/serve"]}
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(store.list_applications().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_update_that_changes_publication_is_refused_with_409() {
        let (app, store) = setup_initialized_app("test-key", "home.lan").await;
        let response = post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({"name": "blog", "image": "nginx:alpine"}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let blog = settle(&store, "blog").await;
        let uri = format!("/apps/id/{}", blog.id);

        let response = put_json(
            &app,
            &uri,
            Some("test-key"),
            json!({"publication": {"kind": "unpublished"}}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            parsed["error"],
            json!("publication cannot be changed after creation yet")
        );

        // The same Publication is a no-op, answered inline.
        let response = put_json(
            &app,
            &uri,
            Some("test-key"),
            json!({"publication": {"kind": "web"}}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);

        // A native Runtime on an update is refused the way a create is.
        let response = put_json(
            &app,
            &uri,
            Some("test-key"),
            json!({"runtime": {"kind": "native", "account": "sf-app-blog", "command": ["/bin/true"]}}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let saved = store.get_application(&blog.id).await.unwrap().unwrap();
        assert_eq!(saved.publication, Publication::Web);
        assert_eq!(saved.runtime, Runtime::Container);
        assert_eq!(saved.status, apps::STATUS_RUNNING);
    }

    #[tokio::test]
    async fn variable_delivery_round_trips_through_create_and_update() {
        let (app, store) = setup_initialized_app("test-key", "home.lan").await;

        let response = post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({
                "name": "hermes",
                "compose": HERMES,
                "web_port": 9119,
                "variable_delivery": "broadcast"
            }),
        )
        .await;
        let (parsed, event) = accepted_and_finished(&store, response).await;
        assert_eq!(event.status, "completed", "{:?}", event.error);
        assert_eq!(parsed["variable_delivery"], json!("broadcast"));
        let id = parsed["id"].as_str().unwrap().to_string();

        // The rendered project changes with the delivery, so Docker is asked.
        let response = put_json(
            &app,
            &format!("/apps/id/{id}"),
            Some("test-key"),
            json!({"variable_delivery": "referenced"}),
        )
        .await;
        let (parsed, event) = accepted_and_finished(&store, response).await;
        assert_eq!(event.status, "completed", "{:?}", event.error);
        assert_eq!(parsed["variable_delivery"], json!("referenced"));

        let response = send(&app, &format!("/apps/id/{id}"), Some("test-key")).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 1 << 16).await.unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["variable_delivery"], json!("referenced"));
    }

    #[tokio::test]
    async fn deploy_rejects_an_alias_answered_by_another_application() {
        let (app, store) = setup_initialized_app("test-key", "home.lan").await;

        let first = post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({"name": "blog", "image": "nginx:alpine"}),
        )
        .await;
        assert_eq!(first.status(), StatusCode::ACCEPTED);
        settle(&store, "blog").await;

        let response = post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({
                "name": "notes",
                "image": "nginx:alpine",
                "aliases": ["blog.home.lan"]
            }),
        )
        .await;

        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            parsed["error"],
            json!("route conflict: 'blog.home.lan' at '/' is already owned by Application 'blog'")
        );
    }

    #[tokio::test]
    async fn list_applications_includes_deployed_app() {
        let (app, store) = setup_initialized_app("test-key", "home.lan").await;

        let deploy = post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({"name": "blog", "image": "nginx:alpine"}),
        )
        .await;
        assert_eq!(deploy.status(), StatusCode::ACCEPTED);
        settle(&store, "blog").await;

        let response = send(&app, "/apps", Some("test-key")).await;
        assert_eq!(response.status(), StatusCode::OK);

        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        let mut parsed: Value = serde_json::from_slice(&body).unwrap();

        // The id is random; assert it is there and shaped right, then drop it
        // so the rest of the payload can be compared literally.
        let id = parsed[0]["id"].take();
        assert_eq!(id.as_str().unwrap().len(), 12);
        parsed[0].as_object_mut().unwrap().remove("id");

        assert_eq!(
            parsed,
            json!([{
                "name": "blog",
                "hostname": "blog.home.lan",
                "aliases": [],
                "image": "nginx:alpine",
                "status": "running",
                "readiness": "unknown",
                "source": "image",
                "restarts": 0,
                "runtime": {"kind": "container"},
                "publication": {"kind": "web"},
                "variable_delivery": "referenced",
                "route_rules": [],
                "redirects": [],
                "rewrite_host": null,
                "network_policy": {"kind":"private","consumers":[]},
                "services": [{
                    "service": "app",
                    "container": format!("sf-app-{}", id.as_str().unwrap()),
                    "state": "running",
                    "exit_code": 0,
                    "restarts": 0
                }]
            }])
        );
    }

    #[tokio::test]
    async fn deploy_duplicate_application_name_returns_conflict() {
        let (app, _) = setup_initialized_app("test-key", "home.lan").await;

        let first = post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({"name": "blog", "image": "nginx:alpine"}),
        )
        .await;
        assert_eq!(first.status(), StatusCode::ACCEPTED);

        let second = post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({"name": "blog", "image": "nginx:alpine"}),
        )
        .await;
        assert_eq!(second.status(), StatusCode::ACCEPTED);
    }

    #[tokio::test]
    async fn resolved_id_mutations_stay_on_the_same_application_after_name_reuse() {
        let store = FakeStateStore::new();
        store.store_state("dns_suffix", "home.lan").await.unwrap();
        store.store_state("api_key", "fixture").await.unwrap();
        let docker = Arc::new(FakeDocker::new());
        let routes = Arc::new(routes::FakeRoutes::new());
        let (_, state) = build_platform(
            store.clone(),
            docker.clone(),
            routes.clone(),
            metrics::Metrics::new(),
            Arc::new(vms::LimaRuntime::default()),
            Arc::new(dns_records::UnservedZone),
            None,
        );
        let resolved = apps::deploy_from_image(
            &store,
            docker.as_ref(),
            routes.as_ref(),
            "Original / Name",
            "nginx",
            apps::DeployOptions::default(),
        )
        .await
        .unwrap();
        apps::update_application(
            &store,
            docker.as_ref(),
            routes.as_ref(),
            &resolved.id,
            apps::ApplicationUpdate {
                name: Some("Renamed".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let other = apps::deploy_from_image(
            &store,
            docker.as_ref(),
            routes.as_ref(),
            "Original / Name",
            "nginx",
            apps::DeployOptions::default(),
        )
        .await
        .unwrap();
        store
            .set_env(&other.id, "CHECK", "other-app")
            .await
            .unwrap();

        let response = set_env_record(
            axum::extract::State(state.clone()),
            resolved.clone(),
            SetEnvRequest {
                key: "CHECK".into(),
                value: "original-app".into(),
            },
        )
        .await;
        let accepted: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 1024).await.unwrap()).unwrap();
        assert_eq!(
            finished(&store, accepted["task_id"].as_str().unwrap())
                .await
                .status,
            "completed"
        );
        assert_eq!(
            store
                .get_env(&resolved.id, "CHECK")
                .await
                .unwrap()
                .as_deref(),
            Some("original-app")
        );
        assert_eq!(
            store.get_env(&other.id, "CHECK").await.unwrap().as_deref(),
            Some("other-app")
        );

        let response = unset_env_record(
            axum::extract::State(state.clone()),
            resolved.clone(),
            "CHECK".into(),
        )
        .await;
        let accepted: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 1024).await.unwrap()).unwrap();
        assert_eq!(
            finished(&store, accepted["task_id"].as_str().unwrap())
                .await
                .status,
            "completed"
        );
        assert!(
            store
                .get_env(&resolved.id, "CHECK")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store.get_env(&other.id, "CHECK").await.unwrap().as_deref(),
            Some("other-app")
        );

        let response =
            remove_app_record(axum::extract::State(state), resolved.clone(), false).await;
        let accepted: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 1024).await.unwrap()).unwrap();
        assert_eq!(
            finished(&store, accepted["task_id"].as_str().unwrap())
                .await
                .status,
            "completed"
        );
        assert!(store.get_application(&resolved.id).await.unwrap().is_none());
        assert!(store.get_application(&other.id).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn deploy_requires_api_key() {
        let (app, _) = setup_initialized_app("test-key", "home.lan").await;

        let response = post_json(
            &app,
            "/apps",
            None,
            json!({"name": "blog", "image": "nginx:alpine"}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn deploy_publishes_the_web_target_on_loopback_only() {
        let store = FakeStateStore::new();
        store.store_state("api_key", "test-key").await.unwrap();
        store.store_state("dns_suffix", "home.lan").await.unwrap();
        let docker = FakeDocker::new();
        let route_store = Arc::new(routes::FakeRoutes::new());
        let app = build_app(
            store.clone(),
            Arc::new(docker.clone()),
            route_store.clone(),
            metrics::Metrics::new(),
        );

        let response = post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({"name": "blog", "image": "nginx:alpine"}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        settle(&store, "blog").await;

        assert_eq!(docker.pulled.lock().unwrap().as_slice(), ["nginx:alpine"]);

        let deployed_app = store
            .find_application_by_name("blog")
            .await
            .unwrap()
            .unwrap();
        let id = deployed_app.id.clone();
        let host_port = deployed_app.web_target_port.expect("a Web Target port");

        {
            let deployed = docker.apps.lock().unwrap();
            assert_eq!(deployed.len(), 1);
            // The Web Target is reachable by the proxy on the Host, and by
            // nothing on the LAN.
            assert_eq!(deployed[0].ports, [format!("127.0.0.1:{host_port}:80")]);
            // Routing is decided by the route table, not a label on the
            // container.
            assert!(
                !deployed[0]
                    .labels
                    .iter()
                    .any(|(k, _)| k.starts_with("traefik."))
            );
        }
        let published = route_store.get(&id).unwrap();
        assert!(published.answers_on("blog.home.lan"));
        assert_eq!(
            published.target,
            Some(std::net::SocketAddr::from(([127, 0, 0, 1], host_port)))
        );
    }

    #[tokio::test]
    async fn each_application_keeps_its_own_web_target_port_across_redeploys() {
        let (app, store) = setup_initialized_app("test-key", "home.lan").await;

        for name in ["blog", "wiki"] {
            post_json(
                &app,
                "/apps",
                Some("test-key"),
                json!({"name": name, "image": "nginx:alpine"}),
            )
            .await;
            settle(&store, name).await;
        }

        let blog = store
            .find_application_by_name("blog")
            .await
            .unwrap()
            .unwrap();
        let wiki = store
            .find_application_by_name("wiki")
            .await
            .unwrap()
            .unwrap();
        let blog_port = blog.web_target_port.expect("a Web Target port");
        assert_ne!(blog_port, wiki.web_target_port.unwrap());

        // A redeploy is the same Application at the same address. Nothing
        // outside the Platform depends on the number, but an Operator reading
        // `docker ps` should not find it different every time.
        put_json(
            &app,
            &format!("/apps/id/{}", blog.id),
            Some("test-key"),
            json!({"image": "nginx:latest"}),
        )
        .await;
        settle(&store, "blog").await;
        assert_eq!(
            store
                .get_application(&blog.id)
                .await
                .unwrap()
                .unwrap()
                .web_target_port,
            Some(blog_port)
        );
    }

    #[tokio::test]
    async fn deploy_duplicate_returns_clear_error_message() {
        let (app, _) = setup_initialized_app("test-key", "home.lan").await;

        let _ = post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({"name": "blog", "image": "nginx:alpine"}),
        )
        .await;

        let second = post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({"name": "blog", "image": "nginx:alpine"}),
        )
        .await;
        assert_eq!(second.status(), StatusCode::ACCEPTED);
        let body = to_bytes(second.into_body(), 1024).await.unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["name"], json!("blog"));
        assert_eq!(parsed["source"], json!("image"));
    }

    #[tokio::test]
    async fn two_apps_on_different_hostnames_do_not_interfere() {
        let store = FakeStateStore::new();
        store.store_state("api_key", "test-key").await.unwrap();
        store.store_state("dns_suffix", "home.lan").await.unwrap();
        let docker = FakeDocker::new();
        let app = build_app(
            store.clone(),
            Arc::new(docker.clone()),
            Arc::new(routes::FakeRoutes::new()),
            metrics::Metrics::new(),
        );

        // Deploy two apps
        let r1 = post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({"name": "blog", "image": "nginx:alpine"}),
        )
        .await;
        assert_eq!(r1.status(), StatusCode::ACCEPTED);

        let r2 = post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({"name": "files", "image": "filebrowser/filebrowser"}),
        )
        .await;
        assert_eq!(r2.status(), StatusCode::ACCEPTED);
        settle(&store, "blog").await;
        settle(&store, "files").await;

        // Both appear in list
        let list = send(&app, "/apps", Some("test-key")).await;
        let body = to_bytes(list.into_body(), 1024).await.unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        let names: Vec<&str> = parsed
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["blog", "files"]);

        // Each has its own hostname
        let hostnames: Vec<&str> = parsed
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["hostname"].as_str().unwrap())
            .collect();
        assert_eq!(hostnames, vec!["blog.home.lan", "files.home.lan"]);
    }

    /// Two actions on one Application run in the order they arrived, each
    /// with its own task, and the second waits for the first.
    #[tokio::test]
    async fn actions_on_one_application_run_in_order() {
        let (app, store) = setup_initialized_app("test-key", "home.lan").await;
        post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({"name": "hermes", "compose": HERMES}),
        )
        .await;
        let record = settle(&store, "hermes").await;
        let mut ids = vec![];
        for verb in ["stop", "start"] {
            let response = post_json(
                &app,
                &format!("/apps/id/{}/{verb}", record.id),
                Some("test-key"),
                json!({}),
            )
            .await;
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            let body = to_bytes(response.into_body(), 1 << 16).await.unwrap();
            let parsed: Value = serde_json::from_slice(&body).unwrap();
            ids.push(parsed["task_id"].as_str().unwrap().to_owned());
        }
        assert_ne!(ids[0], ids[1]);
        let stop = finished(&store, &ids[0]).await;
        let start = finished(&store, &ids[1]).await;
        assert_eq!(
            (stop.status.as_str(), start.status.as_str()),
            ("completed", "completed")
        );
        assert!(stop.finished_at.unwrap() <= start.started_at.unwrap());
        let response = send(&app, &format!("/apps/id/{}", record.id), Some("test-key")).await;
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["status"], json!("running"));
    }

    #[tokio::test]
    async fn remove_application_is_a_task_that_cleans_docker() {
        let store = FakeStateStore::new();
        store.store_state("api_key", "test-key").await.unwrap();
        store.store_state("dns_suffix", "home.lan").await.unwrap();
        let docker = FakeDocker::new();
        let app = build_app(
            store.clone(),
            Arc::new(docker.clone()),
            Arc::new(routes::FakeRoutes::new()),
            metrics::Metrics::new(),
        );

        let deploy = post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({"name": "blog", "image": "nginx:alpine"}),
        )
        .await;
        assert_eq!(deploy.status(), StatusCode::ACCEPTED);
        settle(&store, "blog").await;

        let response = delete_req(&app, "/apps/blog", Some("test-key")).await;
        let (_, event) = accepted_and_finished(&store, response).await;
        assert_eq!(event.status, "completed");

        let list = send(&app, "/apps", Some("test-key")).await;
        let body = to_bytes(list.into_body(), 1024).await.unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed, json!([]));
    }

    #[tokio::test]
    async fn remove_nonexistent_application_returns_404() {
        let (app, _) = setup_initialized_app("test-key", "home.lan").await;

        let response = delete_req(&app, "/apps/nonexistent", Some("test-key")).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_failure_answers_with_the_error_and_its_causes() {
        let (app, _) = setup_initialized_app("test-key", "home.lan").await;

        let response = delete_req(&app, "/apps/nonexistent", Some("test-key")).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            parsed,
            json!({"error": "Application 'nonexistent' not found", "caused_by": []})
        );
    }

    /// Every name the Platform once reserved belonged to a container it ran
    /// for itself. It runs none, so an Application may be called anything and
    /// a name nothing answers to is simply not found.
    #[tokio::test]
    async fn no_application_name_is_reserved_any_more() {
        let (app, _) = setup_initialized_app("test-key", "home.lan").await;

        for name in &["traefik", "postgres", "coredns"] {
            let response = delete_req(&app, &format!("/apps/{name}"), Some("test-key")).await;
            assert_eq!(
                response.status(),
                StatusCode::NOT_FOUND,
                "'{name}' is still reserved for Platform Infra that no longer exists"
            );
        }
    }

    #[tokio::test]
    async fn remove_requires_api_key() {
        let (app, _) = setup_initialized_app("test-key", "home.lan").await;

        let response = delete_req(&app, "/apps/blog", None).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn remove_cleans_container_from_docker() {
        let store = FakeStateStore::new();
        store.store_state("api_key", "test-key").await.unwrap();
        store.store_state("dns_suffix", "home.lan").await.unwrap();
        let docker = FakeDocker::new();
        let app = build_app(
            store.clone(),
            Arc::new(docker.clone()),
            Arc::new(routes::FakeRoutes::new()),
            metrics::Metrics::new(),
        );

        let _ = post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({"name": "blog", "image": "nginx:alpine"}),
        )
        .await;
        settle(&store, "blog").await;

        let deployed = docker.deployed_apps();
        assert_eq!(deployed.len(), 1);
        assert!(deployed[0].starts_with(apps::APP_PREFIX));

        let response = delete_req(&app, "/apps/blog", Some("test-key")).await;
        let (_, event) = accepted_and_finished(&store, response).await;
        assert_eq!(event.status, "completed");

        assert!(docker.deployed_apps().is_empty());
    }

    #[tokio::test]
    async fn remove_not_initialized_returns_412() {
        let store = FakeStateStore::new();
        store.store_state("api_key", "test-key").await.unwrap();
        let docker = FakeDocker::new();
        let app = build_app(
            store,
            Arc::new(docker),
            Arc::new(routes::FakeRoutes::new()),
            metrics::Metrics::new(),
        );

        let response = delete_req(&app, "/apps/blog", Some("test-key")).await;
        assert_eq!(response.status(), StatusCode::PRECONDITION_FAILED);
    }
}

#[cfg(test)]
mod bootstrap_tests {
    use super::bootstrap;
    use super::docker::FakeDocker;

    #[test]
    fn validate_dns_suffix_rejects_local() {
        assert!(bootstrap::validate_dns_suffix(".local").is_err());
        assert!(bootstrap::validate_dns_suffix("my.local").is_err());
        assert!(bootstrap::validate_dns_suffix("local").is_err());
    }

    #[test]
    fn validate_dns_suffix_rejects_empty() {
        assert!(bootstrap::validate_dns_suffix("").is_err());
    }

    #[test]
    fn validate_dns_suffix_rejects_bare_name() {
        assert!(bootstrap::validate_dns_suffix("lan").is_err());
    }

    #[test]
    fn validate_dns_suffix_accepts_valid_suffixes() {
        assert!(bootstrap::validate_dns_suffix("home.lan").is_ok());
        assert!(bootstrap::validate_dns_suffix("myhost.internal").is_ok());
        assert!(bootstrap::validate_dns_suffix("example.com").is_ok());
    }

    #[test]
    fn default_dns_suffix_is_home_lan() {
        assert_eq!(bootstrap::DEFAULT_DNS_SUFFIX, "home.lan");
    }

    #[tokio::test]
    async fn run_bootstrap_with_fake_docker_succeeds() {
        let docker = FakeDocker::new();
        // An explicit address, so the test does not depend on the machine
        // having a LAN one to detect.
        let result =
            bootstrap::run_bootstrap(&docker, bootstrap::DEFAULT_DNS_SUFFIX, Some("192.168.1.10"))
                .await
                .expect("bootstrap should succeed with fake docker");

        assert_eq!(result.dns_suffix, bootstrap::DEFAULT_DNS_SUFFIX);
        assert_eq!(result.host_ip, "192.168.1.10");
        let dns = crate::dns::Config::load().expect("Bootstrap saves DNS configuration");
        assert_eq!(dns.dns_suffix, result.dns_suffix);
        assert!(
            dns.host_addresses
                .include
                .contains(&"192.168.1.10".parse().unwrap())
        );
        assert!(result.api_key.len() >= 64); // 32 bytes = 64 hex chars
        assert!(result.api_listen_addr.contains(":3721"));
    }

    #[tokio::test]
    async fn run_bootstrap_rejects_a_host_ip_that_is_not_one() {
        let docker = FakeDocker::new();
        let err = bootstrap::run_bootstrap(&docker, "test.lan", Some("the-mac"))
            .await
            .expect_err("should reject a name");

        assert!(matches!(err, bootstrap::BootstrapError::InvalidHostIp(_)));
    }

    #[tokio::test]
    async fn run_bootstrap_rejects_invalid_dns_suffix() {
        let docker = FakeDocker::new();
        let err = bootstrap::run_bootstrap(&docker, ".local", None)
            .await
            .expect_err("should reject .local");

        assert!(matches!(
            err,
            bootstrap::BootstrapError::InvalidDnsSuffix(_)
        ));
    }
}

#[cfg(test)]
mod deploy_path_tests {
    use super::*;
    use crate::docker::FakeDocker;
    use crate::store::FakeStateStore;
    use axum::body::to_bytes;
    use axum::http::StatusCode;
    use serde_json::{Value, json};
    use std::sync::Arc;
    use tower::ServiceExt;

    async fn post_json(
        app: &axum::Router,
        uri: &str,
        api_key: Option<&str>,
        body: Value,
    ) -> axum::response::Response {
        use axum::body::Body;
        use axum::http::{Request, header};

        let mut req = Request::builder()
            .method("POST")
            .uri(uri)
            .header("Content-Type", "application/json");
        if let Some(key) = api_key {
            req = req.header(header::AUTHORIZATION, format!("Bearer {key}"));
        }
        app.clone()
            .oneshot(
                req.body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn deploy_application_from_path_builds_and_runs() {
        let store = FakeStateStore::new();
        store.store_state("api_key", "test-key").await.unwrap();
        store.store_state("dns_suffix", "home.lan").await.unwrap();
        let docker = FakeDocker::new();
        let app = build_app(
            store.clone(),
            Arc::new(docker.clone()),
            Arc::new(routes::FakeRoutes::new()),
            metrics::Metrics::new(),
        );

        let response = post_json(
            &app,
            "/apps",
            Some("test-key"),
            json!({"name": "api", "path": "./myapp"}),
        )
        .await;

        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["name"], json!("api"));
        assert_eq!(parsed["hostname"], json!("api.home.lan"));
        let image_tag = format!("self-host-{}:latest", parsed["id"].as_str().unwrap());
        assert_eq!(parsed["image"], json!(image_tag));
        assert_eq!(parsed["status"], json!("pending"));

        // The build runs on a task; wait for it before asking Docker what it
        // was told to do.
        for _ in 0..200 {
            let app = store.find_application_by_name("api").await.unwrap();
            if app.is_some_and(|a| a.status == apps::STATUS_RUNNING) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        let built = docker.built.lock().unwrap();
        assert_eq!(built.len(), 1);
        assert_eq!(built[0].0, "./myapp");
        assert_eq!(built[0].1, image_tag);

        let deployed = docker.apps.lock().unwrap();
        assert_eq!(deployed.len(), 1);
        assert_eq!(deployed[0].image, image_tag);
    }
}
