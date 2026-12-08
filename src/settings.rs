//! The Operator's settings, and where each value comes from.
//!
//! Precedence is PostgreSQL's, reduced to the levels that exist here: a
//! built-in default, the Operator's setting (what `ALTER SYSTEM` is there),
//! and the command line, which wins when given. A setting written while the
//! flag pins the value is kept and inert, and applies again once the flag is
//! gone. The API always says which level produced the effective value.

use std::time::Duration;

use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Deserializer, Serialize};

use crate::{AppState, error::ErrorReport, metrics::parse_duration, store::StateStore};

/// How long audit history is kept when neither the flag nor a setting says.
pub const DEFAULT_AUDIT_EVENTS_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 3600);
/// The shortest retention accepted. Below a day the history stops being one.
pub const MIN_AUDIT_EVENTS_MAX_AGE: Duration = Duration::from_secs(24 * 3600);
pub const AUDIT_EVENTS_MAX_AGE_KEY: &str = "audit_events_max_age";
/// The audit subject id for a change to this setting.
pub const AUDIT_EVENTS_MAX_AGE_SUBJECT: &str = "audit-events-max-age";
pub const PULL_NEWER_IMAGES_KEY: &str = "pull_newer_images";
pub const PULL_NEWER_IMAGES_SUBJECT: &str = "pull-newer-images";
pub const REWRITE_HOST_KEY: &str = "rewrite_host";
pub const REWRITE_HOST_SUBJECT: &str = "rewrite-host";
pub const REMOTE_SCREEN_KEY: &str = "remote_screen";
pub const REMOTE_SCREEN_SUBJECT: &str = "remote-screen";
pub const HOST_TERMINAL_KEY: &str = "host_terminal";
pub const HOST_TERMINAL_SUBJECT: &str = "host-terminal";
pub const DEFAULT_BUILD_TIMEOUT: Duration = Duration::from_secs(15 * 60);
pub const DEFAULT_IMAGE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
pub const MIN_SOURCE_TIMEOUT: Duration = Duration::from_secs(60);
pub const MAX_SOURCE_TIMEOUT: Duration = Duration::from_secs(6 * 3600);
pub const BUILD_TIMEOUT_KEY: &str = "build_timeout";
pub const BUILD_TIMEOUT_SUBJECT: &str = "build-timeout";
pub const IMAGE_TIMEOUT_KEY: &str = "image_timeout";
pub const IMAGE_TIMEOUT_SUBJECT: &str = "image-timeout";

#[derive(Debug, Clone, Copy, Default)]
pub struct SourceTimeoutFlags {
    pub build: Option<Duration>,
    pub image: Option<Duration>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceTimeouts {
    pub build: Duration,
    pub image: Duration,
}

impl Default for SourceTimeouts {
    fn default() -> Self {
        Self {
            build: DEFAULT_BUILD_TIMEOUT,
            image: DEFAULT_IMAGE_TIMEOUT,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Source {
    CommandLine,
    Operator,
    Default,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Retention {
    pub effective: String,
    pub source: Source,
    /// The Operator's setting, whether or not it is the effective value.
    pub setting: Option<String>,
}

/// A setting that is on or off. There is no flag for these, so the source
/// is the Operator or the default.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Toggle {
    pub effective: bool,
    pub source: Source,
    pub setting: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    pub native_build_limits: Option<crate::native::git::BuildLimits>,
    pub audit_events_max_age: Retention,
    /// Whether a restart or a redeploy pulls newer images when the request does
    /// not say.
    pub pull_newer_images: Toggle,
    /// Whether an Application that does not choose gets its target's
    /// address as `Host` instead of its Hostname.
    pub rewrite_host: Toggle,
    /// Whether the console may open the Host's screen.
    pub remote_screen: Toggle,
    /// Whether the console may open a shell on the Host.
    pub host_terminal: Toggle,
    pub build_timeout: Retention,
    pub image_timeout: Retention,
}

/// Only the settings present change. `null` removes one, and the default
/// applies again.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Update {
    pub native_build_limits: Option<crate::native::git::BuildLimits>,
    /// A duration like `45d`.
    #[serde(default, deserialize_with = "present")]
    pub audit_events_max_age: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    pub pull_newer_images: Option<Option<bool>>,
    #[serde(default, deserialize_with = "present")]
    pub rewrite_host: Option<Option<bool>>,
    #[serde(default, deserialize_with = "present")]
    pub remote_screen: Option<Option<bool>>,
    #[serde(default, deserialize_with = "present")]
    pub host_terminal: Option<Option<bool>>,
    #[serde(default, deserialize_with = "present")]
    pub build_timeout: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    pub image_timeout: Option<Option<String>>,
}

/// Tells a field set to `null` apart from a field left out.
pub(crate) fn present<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// The audit subject a change to the settings is recorded under, from the
/// request body.
pub(crate) fn subject(payload: &serde_json::Value) -> (&'static str, &'static str) {
    subject_for(
        payload.get("auditEventsMaxAge").is_some(),
        payload.get("pullNewerImages").is_some(),
        payload.get("rewriteHost").is_some(),
        payload.get("remoteScreen").is_some(),
        payload.get("hostTerminal").is_some(),
        payload.get("buildTimeout").is_some(),
        payload.get("imageTimeout").is_some(),
    )
}

/// The setting a change touched, or the audit history when it touched more
/// than one.
fn subject_for(
    retention: bool,
    pull: bool,
    rewrite: bool,
    screen: bool,
    terminal: bool,
    build: bool,
    image: bool,
) -> (&'static str, &'static str) {
    let touched: Vec<_> = [
        (retention, (AUDIT_EVENTS_MAX_AGE_SUBJECT, "Audit history")),
        (pull, (PULL_NEWER_IMAGES_SUBJECT, "Image pulls")),
        (rewrite, (REWRITE_HOST_SUBJECT, "Host header")),
        (screen, (REMOTE_SCREEN_SUBJECT, "Remote screen")),
        (terminal, (HOST_TERMINAL_SUBJECT, "Host terminal")),
        (build, (BUILD_TIMEOUT_SUBJECT, "Build timeout")),
        (image, (IMAGE_TIMEOUT_SUBJECT, "Image timeout")),
    ]
    .into_iter()
    .filter_map(|(on, subject)| on.then_some(subject))
    .collect();
    match touched[..] {
        [one] => one,
        _ => (AUDIT_EVENTS_MAX_AGE_SUBJECT, "Audit history"),
    }
}

/// Whether a restart or a redeploy pulls newer images when the request does
/// not say.
pub(crate) async fn pull_newer_images<S: StateStore>(state: &AppState<S>) -> bool {
    pull_setting(state).await.unwrap_or(false)
}

async fn pull_setting<S: StateStore>(state: &AppState<S>) -> Option<bool> {
    toggle_setting(&state.store, PULL_NEWER_IMAGES_KEY).await
}

/// Whether an Application that does not choose gets its target's address as
/// `Host`. The proxy holds it in memory, so the daemon reads it once at
/// start and every change after that.
pub async fn rewrite_host(store: &impl StateStore) -> bool {
    toggle_setting(store, REWRITE_HOST_KEY)
        .await
        .unwrap_or(false)
}

/// Whether the console may open the Host's screen. Off unless the Operator
/// turns it on.
pub(crate) async fn remote_screen(store: &impl StateStore) -> bool {
    toggle_setting(store, REMOTE_SCREEN_KEY)
        .await
        .unwrap_or(false)
}

/// Whether the console may open a shell on the Host. Off unless the Operator
/// turns it on.
pub(crate) async fn host_terminal(store: &impl StateStore) -> bool {
    toggle_setting(store, HOST_TERMINAL_KEY)
        .await
        .unwrap_or(false)
}

async fn toggle_setting(store: &impl StateStore, key: &str) -> Option<bool> {
    match store.get_state(key).await.ok().flatten().as_deref() {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => None,
    }
}

fn toggle(setting: Option<bool>) -> Toggle {
    Toggle {
        effective: setting.unwrap_or(false),
        source: if setting.is_some() {
            Source::Operator
        } else {
            Source::Default
        },
        setting,
    }
}

/// The retention in force right now: the flag if the daemon has one, else the
/// Operator's setting, else the default.
pub(crate) async fn audit_events_max_age<S: StateStore>(state: &AppState<S>) -> Duration {
    if let Some(flag) = state.audit_events_max_age_flag {
        return flag;
    }
    setting(state)
        .await
        .and_then(|text| parse_duration(&text).ok())
        .unwrap_or(DEFAULT_AUDIT_EVENTS_MAX_AGE)
}

/// The Operator's setting. An empty value is how a removed setting is
/// stored, and reads as none.
async fn setting<S: StateStore>(state: &AppState<S>) -> Option<String> {
    state
        .store
        .get_state(AUDIT_EVENTS_MAX_AGE_KEY)
        .await
        .ok()
        .flatten()
        .filter(|text| !text.is_empty())
}

async fn timeout_setting(store: &impl StateStore, key: &str) -> Option<String> {
    store
        .get_state(key)
        .await
        .ok()
        .flatten()
        .filter(|text| !text.is_empty())
}

fn resolve_timeout(
    flag: Option<Duration>,
    setting: Option<&str>,
    default: Duration,
) -> (Duration, Source) {
    match (flag, setting.map(|text| validate_timeout("timeout", text))) {
        (Some(flag), _) => (flag, Source::CommandLine),
        (None, Some(Ok(value))) => (value, Source::Operator),
        _ => (default, Source::Default),
    }
}

fn timeout(flag: Option<Duration>, setting: Option<String>, default: Duration) -> Retention {
    let (effective, source) = resolve_timeout(flag, setting.as_deref(), default);
    Retention {
        effective: format_duration(effective),
        source,
        setting,
    }
}

pub(crate) async fn source_timeouts<S: StateStore>(state: &AppState<S>) -> SourceTimeouts {
    let flags = state.source_timeout_flags;
    let build = timeout_setting(&state.store, BUILD_TIMEOUT_KEY).await;
    let image = timeout_setting(&state.store, IMAGE_TIMEOUT_KEY).await;
    SourceTimeouts {
        build: resolve_timeout(flags.build, build.as_deref(), DEFAULT_BUILD_TIMEOUT).0,
        image: resolve_timeout(flags.image, image.as_deref(), DEFAULT_IMAGE_TIMEOUT).0,
    }
}

pub fn validate_timeout(name: &str, text: &str) -> Result<Duration, String> {
    let value = parse_duration(text)?;
    if value < MIN_SOURCE_TIMEOUT || value > MAX_SOURCE_TIMEOUT {
        return Err(format!(
            "{name} must be between {} and {}",
            format_duration(MIN_SOURCE_TIMEOUT),
            format_duration(MAX_SOURCE_TIMEOUT)
        ));
    }
    Ok(value)
}

async fn current<S: StateStore>(state: &AppState<S>) -> Settings {
    let setting = setting(state).await;
    let (effective, source) = match (state.audit_events_max_age_flag, &setting) {
        (Some(flag), _) => (flag, Source::CommandLine),
        (None, Some(text)) => match parse_duration(text) {
            Ok(value) => (value, Source::Operator),
            Err(_) => (DEFAULT_AUDIT_EVENTS_MAX_AGE, Source::Default),
        },
        (None, None) => (DEFAULT_AUDIT_EVENTS_MAX_AGE, Source::Default),
    };
    let pull = pull_setting(state).await;
    Settings {
        native_build_limits: crate::native::git::build_limits().ok(),
        audit_events_max_age: Retention {
            effective: format_duration(effective),
            source,
            setting,
        },
        pull_newer_images: toggle(pull),
        rewrite_host: toggle(toggle_setting(&state.store, REWRITE_HOST_KEY).await),
        remote_screen: toggle(toggle_setting(&state.store, REMOTE_SCREEN_KEY).await),
        host_terminal: toggle(toggle_setting(&state.store, HOST_TERMINAL_KEY).await),
        build_timeout: timeout(
            state.source_timeout_flags.build,
            timeout_setting(&state.store, BUILD_TIMEOUT_KEY).await,
            DEFAULT_BUILD_TIMEOUT,
        ),
        image_timeout: timeout(
            state.source_timeout_flags.image,
            timeout_setting(&state.store, IMAGE_TIMEOUT_KEY).await,
            DEFAULT_IMAGE_TIMEOUT,
        ),
    }
}

pub(crate) async fn get<S: StateStore>(State(state): State<AppState<S>>) -> Response {
    Json(current(&state).await).into_response()
}

pub(crate) async fn update<S: StateStore>(
    State(state): State<AppState<S>>,
    Json(update): Json<Update>,
) -> Response {
    let before = current(&state).await;
    for (key, value) in [
        (BUILD_TIMEOUT_KEY, &update.build_timeout),
        (IMAGE_TIMEOUT_KEY, &update.image_timeout),
    ] {
        if let Some(Some(text)) = value
            && !text.trim().is_empty()
            && let Err(message) = validate_timeout(key, text)
        {
            return (StatusCode::BAD_REQUEST, Json(ErrorReport::plain(message))).into_response();
        }
    }
    if let Some(limits) = &update.native_build_limits {
        if let Err(error) =
            crate::native::git::BuildLimits::parse(&serde_json::to_vec(limits).unwrap())
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorReport::plain(error.to_string())),
            )
                .into_response();
        }
        if let Err(error) = crate::native::git::save_build_limits(limits) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorReport::plain(format!("{error:#}"))),
            )
                .into_response();
        }
    }
    let result = match update
        .audit_events_max_age
        .as_ref()
        .map(|text| text.as_deref().map(str::trim))
    {
        None => Ok(()),
        Some(Some(text)) if !text.is_empty() => match validate(text) {
            Ok(value) => state
                .store
                .store_state(AUDIT_EVENTS_MAX_AGE_KEY, &format_duration(value))
                .await
                .map_err(|e| e.to_string()),
            Err(message) => {
                return (StatusCode::BAD_REQUEST, Json(ErrorReport::plain(message)))
                    .into_response();
            }
        },
        _ => state
            .store
            .store_state(AUDIT_EVENTS_MAX_AGE_KEY, "")
            .await
            .map_err(|e| e.to_string()),
    };
    let mut result = result;
    for (key, value) in [
        (BUILD_TIMEOUT_KEY, &update.build_timeout),
        (IMAGE_TIMEOUT_KEY, &update.image_timeout),
    ] {
        let Some(value) = value else { continue };
        let text = value
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .and_then(|text| validate_timeout(key, text).ok())
            .map(format_duration)
            .unwrap_or_default();
        result = result.and(
            state
                .store
                .store_state(key, &text)
                .await
                .map_err(|e| e.to_string()),
        );
    }
    let result = result.and(match update.pull_newer_images {
        None => Ok(()),
        Some(value) => state
            .store
            .store_state(
                PULL_NEWER_IMAGES_KEY,
                value.map(|on| on.to_string()).as_deref().unwrap_or(""),
            )
            .await
            .map_err(|e| e.to_string()),
    });
    let result = result.and(match update.rewrite_host {
        None => Ok(()),
        Some(value) => state
            .store
            .store_state(
                REWRITE_HOST_KEY,
                value.map(|on| on.to_string()).as_deref().unwrap_or(""),
            )
            .await
            .map_err(|e| e.to_string()),
    });
    let result = result.and(match update.remote_screen {
        None => Ok(()),
        Some(value) => state
            .store
            .store_state(
                REMOTE_SCREEN_KEY,
                value.map(|on| on.to_string()).as_deref().unwrap_or(""),
            )
            .await
            .map_err(|e| e.to_string()),
    });
    let result = result.and(match update.host_terminal {
        None => Ok(()),
        Some(value) => state
            .store
            .store_state(
                HOST_TERMINAL_KEY,
                value.map(|on| on.to_string()).as_deref().unwrap_or(""),
            )
            .await
            .map_err(|e| e.to_string()),
    });
    if let Err(error) = result {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorReport::plain(error)),
        )
            .into_response();
    }
    // The history is trimmed to the new value at once, and the audit event
    // for this very change is what triggers it. The event carries what
    // changed; the middleware that closes it keeps a description it finds.
    let after = current(&state).await;
    state
        .routes
        .set_rewrite_host_default(after.rewrite_host.effective);
    let mut changes = Vec::new();
    if update.native_build_limits.is_some() {
        changes.push(crate::audit::Change {
            setting: "native_build_limits".into(),
            from: serde_json::to_string(&before.native_build_limits).unwrap(),
            to: serde_json::to_string(&after.native_build_limits).unwrap(),
        });
    }
    if update.audit_events_max_age.is_some() {
        changes.push(crate::audit::Change {
            setting: AUDIT_EVENTS_MAX_AGE_KEY.into(),
            from: describe(&before.audit_events_max_age),
            to: describe(&after.audit_events_max_age),
        });
    }
    if update.pull_newer_images.is_some() {
        changes.push(crate::audit::Change {
            setting: PULL_NEWER_IMAGES_KEY.into(),
            from: describe_toggle(&before.pull_newer_images),
            to: describe_toggle(&after.pull_newer_images),
        });
    }
    if update.rewrite_host.is_some() {
        changes.push(crate::audit::Change {
            setting: REWRITE_HOST_KEY.into(),
            from: describe_toggle(&before.rewrite_host),
            to: describe_toggle(&after.rewrite_host),
        });
    }
    if update.remote_screen.is_some() {
        changes.push(crate::audit::Change {
            setting: REMOTE_SCREEN_KEY.into(),
            from: describe_toggle(&before.remote_screen),
            to: describe_toggle(&after.remote_screen),
        });
    }
    if update.host_terminal.is_some() {
        changes.push(crate::audit::Change {
            setting: HOST_TERMINAL_KEY.into(),
            from: describe_toggle(&before.host_terminal),
            to: describe_toggle(&after.host_terminal),
        });
    }
    if update.build_timeout.is_some() {
        changes.push(crate::audit::Change {
            setting: BUILD_TIMEOUT_KEY.into(),
            from: describe_setting(&before.build_timeout, DEFAULT_BUILD_TIMEOUT),
            to: describe_setting(&after.build_timeout, DEFAULT_BUILD_TIMEOUT),
        });
    }
    if update.image_timeout.is_some() {
        changes.push(crate::audit::Change {
            setting: IMAGE_TIMEOUT_KEY.into(),
            from: describe_setting(&before.image_timeout, DEFAULT_IMAGE_TIMEOUT),
            to: describe_setting(&after.image_timeout, DEFAULT_IMAGE_TIMEOUT),
        });
    }
    let (id, name) = subject_for(
        update.audit_events_max_age.is_some(),
        update.pull_newer_images.is_some(),
        update.rewrite_host.is_some(),
        update.remote_screen.is_some(),
        update.host_terminal.is_some(),
        update.build_timeout.is_some(),
        update.image_timeout.is_some(),
    );
    let mut event = crate::audit::event(
        "configure",
        crate::audit::Subject {
            kind: "settings".into(),
            id: id.into(),
            name: name.into(),
            available: None,
        },
        "completed",
        crate::audit::actor(),
        "Settings changed.",
    );
    event.changes = Some(changes);
    crate::audit::record(&state, event).await;
    Json(after).into_response()
}

/// A retention as the history should read it: the value, and "default" when
/// nothing the Operator set produced it.
fn describe(retention: &Retention) -> String {
    match retention.source {
        Source::Default => format!("{} (default)", retention.effective),
        _ => retention.effective.clone(),
    }
}

fn describe_setting(retention: &Retention, default: Duration) -> String {
    match &retention.setting {
        Some(text) => text.clone(),
        None => format!("{} (default)", format_duration(default)),
    }
}

fn describe_toggle(toggle: &Toggle) -> String {
    let value = if toggle.effective { "on" } else { "off" };
    match toggle.source {
        Source::Default => format!("{value} (default)"),
        _ => value.into(),
    }
}

fn validate(text: &str) -> Result<Duration, String> {
    let value = parse_duration(text)?;
    if value < MIN_AUDIT_EVENTS_MAX_AGE {
        return Err(format!(
            "audit_events_max_age must be at least {}",
            format_duration(MIN_AUDIT_EVENTS_MAX_AGE)
        ));
    }
    Ok(value)
}

/// The shortest text `parse_duration` reads back to the same value.
pub fn format_duration(value: Duration) -> String {
    let seconds = value.as_secs();
    for (unit, size) in [('d', 86_400), ('h', 3600), ('m', 60)] {
        if seconds > 0 && seconds.is_multiple_of(size) {
            return format!("{}{unit}", seconds / size);
        }
    }
    format!("{seconds}s")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        docker::FakeDocker, environments::FakeVmRuntime, metrics::Metrics, routes::FakeRoutes,
        store::FakeStateStore,
    };
    use axum::{
        Router,
        body::{Body, to_bytes},
        http::Request,
    };
    use serde_json::{Value, json};
    use std::sync::Arc;
    use tower::ServiceExt;

    #[tokio::test]
    async fn native_build_limits_are_readable_and_zero_is_refused() {
        let (app, _) = setup(None).await;
        let (status, body) = call(&app, "GET", json!(null)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body["nativeBuildLimits"]["max_source_bytes"]
                .as_u64()
                .unwrap()
                > 0
        );
        let (status, _) = call(&app, "PUT", json!({"nativeBuildLimits":{"max_files":0}})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    async fn setup(flag: Option<Duration>) -> (Router, FakeStateStore) {
        let store = FakeStateStore::new();
        store.store_state("api_key", "root-secret").await.unwrap();
        store.store_state("dns_suffix", "home.lan").await.unwrap();
        let app = crate::build_platform(
            store.clone(),
            Arc::new(FakeDocker::new()),
            Arc::new(FakeRoutes::new()),
            Metrics::new(),
            Arc::new(FakeVmRuntime),
            Arc::new(crate::dns_records::UnservedZone),
            flag,
        )
        .0;
        (app, store)
    }

    async fn call(app: &Router, method: &str, body: Value) -> (StatusCode, Value) {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri("/settings")
                    .header("authorization", "Bearer root-secret")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn the_default_is_reported_when_nothing_is_set() {
        let (app, _) = setup(None).await;
        let (status, body) = call(&app, "GET", Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["auditEventsMaxAge"]["effective"], "30d");
        assert_eq!(body["auditEventsMaxAge"]["source"], "default");
        assert_eq!(body["auditEventsMaxAge"]["setting"], Value::Null);
    }

    #[tokio::test]
    async fn the_operators_setting_wins_over_the_default_and_null_removes_it() {
        let (app, _) = setup(None).await;
        let (status, body) = call(&app, "PUT", json!({"auditEventsMaxAge": "45d"})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["auditEventsMaxAge"]["effective"], "45d");
        assert_eq!(body["auditEventsMaxAge"]["source"], "operator");
        assert_eq!(body["auditEventsMaxAge"]["setting"], "45d");

        let (_, body) = call(&app, "PUT", json!({"auditEventsMaxAge": null})).await;
        assert_eq!(body["auditEventsMaxAge"]["effective"], "30d");
        assert_eq!(body["auditEventsMaxAge"]["source"], "default");
    }

    #[tokio::test]
    async fn the_command_line_pins_the_value_and_is_named_as_the_source() {
        let (app, _) = setup(Some(Duration::from_secs(7 * 86_400))).await;
        let (_, body) = call(&app, "PUT", json!({"auditEventsMaxAge": "45d"})).await;
        assert_eq!(body["auditEventsMaxAge"]["effective"], "7d");
        assert_eq!(body["auditEventsMaxAge"]["source"], "command-line");
        // Kept for when the flag goes away, as ALTER SYSTEM keeps a value a
        // command-line option overrides.
        assert_eq!(body["auditEventsMaxAge"]["setting"], "45d");
    }

    #[tokio::test]
    async fn an_invalid_or_too_short_value_is_refused() {
        let (app, _) = setup(None).await;
        let (status, _) = call(&app, "PUT", json!({"auditEventsMaxAge": "soon"})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = call(&app, "PUT", json!({"auditEventsMaxAge": "12h"})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (_, body) = call(&app, "GET", Value::Null).await;
        assert_eq!(body["auditEventsMaxAge"]["source"], "default");
    }

    #[tokio::test]
    async fn a_change_is_audited_and_a_shorter_value_prunes_at_once() {
        let (app, store) = setup(None).await;
        let old = crate::audit::event(
            "create",
            crate::audit::Subject {
                kind: "application".into(),
                id: "app".into(),
                name: "blog".into(),
                available: None,
            },
            "completed",
            None,
            "Action completed.",
        );
        let mut old = old;
        old.occurred_at = "2026-01-01T00:00:00.000000000Z".into();
        old.updated_at = Some(old.occurred_at.clone());
        crate::audit::Journal::default()
            .upsert(&store, old, Duration::from_secs(365 * 86_400))
            .await
            .unwrap();
        assert_eq!(store.list_audit_events().await.unwrap().len(), 1);

        let (status, _) = call(&app, "PUT", json!({"auditEventsMaxAge": "1d"})).await;
        assert_eq!(status, StatusCode::OK);

        let events: Vec<Value> = store
            .list_audit_events()
            .await
            .unwrap()
            .iter()
            .map(|body| serde_json::from_str(body).unwrap())
            .collect();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0]["subject"]["kind"], "settings");
        assert_eq!(events[0]["subject"]["id"], AUDIT_EVENTS_MAX_AGE_SUBJECT);
        assert_eq!(events[0]["action"], "configure");
        assert_eq!(events[0]["status"], "completed");
        assert_eq!(events[0]["description"], "Settings changed.");
        assert_eq!(
            events[0]["changes"],
            json!([{"setting": "audit_events_max_age", "from": "30d (default)", "to": "1d"}])
        );
    }

    #[tokio::test]
    async fn pulling_newer_images_is_off_until_the_operator_turns_it_on() {
        let (app, store) = setup(None).await;
        let (_, body) = call(&app, "GET", Value::Null).await;
        assert_eq!(
            body["pullNewerImages"],
            json!({"effective": false, "source": "default", "setting": null})
        );

        call(&app, "PUT", json!({"auditEventsMaxAge": "45d"})).await;
        let (status, body) = call(&app, "PUT", json!({"pullNewerImages": true})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["pullNewerImages"],
            json!({"effective": true, "source": "operator", "setting": true})
        );
        // A setting left out of the request stays as it was.
        assert_eq!(body["auditEventsMaxAge"]["setting"], "45d");

        let events: Vec<Value> = store
            .list_audit_events()
            .await
            .unwrap()
            .iter()
            .map(|body| serde_json::from_str(body).unwrap())
            .collect();
        let event = events
            .iter()
            .find(|event| event["subject"]["id"] == PULL_NEWER_IMAGES_SUBJECT)
            .expect("the change is audited under its own subject");
        assert_eq!(event["subject"]["name"], "Image pulls");
        assert_eq!(
            event["changes"],
            json!([{"setting": "pull_newer_images", "from": "off (default)", "to": "on"}])
        );

        let (_, body) = call(&app, "PUT", json!({"pullNewerImages": null})).await;
        assert_eq!(
            body["pullNewerImages"],
            json!({"effective": false, "source": "default", "setting": null})
        );
    }

    #[tokio::test]
    async fn rewriting_the_host_is_off_until_the_operator_turns_it_on() {
        let (app, store) = setup(None).await;
        let (_, body) = call(&app, "GET", Value::Null).await;
        assert_eq!(
            body["rewriteHost"],
            json!({"effective": false, "source": "default", "setting": null})
        );

        let (status, body) = call(&app, "PUT", json!({"rewriteHost": true})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["rewriteHost"],
            json!({"effective": true, "source": "operator", "setting": true})
        );
        assert!(rewrite_host(&store).await);

        call(&app, "PUT", json!({"rewriteHost": null})).await;
        assert!(!rewrite_host(&store).await);
    }

    #[tokio::test]
    async fn the_remote_screen_is_off_until_the_operator_turns_it_on() {
        let (app, store) = setup(None).await;
        let (_, body) = call(&app, "GET", Value::Null).await;
        assert_eq!(
            body["remoteScreen"],
            json!({"effective": false, "source": "default", "setting": null})
        );

        let (status, body) = call(&app, "PUT", json!({"remoteScreen": true})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["remoteScreen"],
            json!({"effective": true, "source": "operator", "setting": true})
        );
        assert!(remote_screen(&store).await);

        call(&app, "PUT", json!({"remoteScreen": null})).await;
        assert!(!remote_screen(&store).await);
    }

    #[tokio::test]
    async fn the_host_terminal_is_off_until_the_operator_turns_it_on() {
        let (app, store) = setup(None).await;
        let (_, body) = call(&app, "GET", Value::Null).await;
        assert_eq!(
            body["hostTerminal"],
            json!({"effective": false, "source": "default", "setting": null})
        );

        let (status, body) = call(&app, "PUT", json!({"hostTerminal": true})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(host_terminal(&store).await);

        call(&app, "PUT", json!({"hostTerminal": null})).await;
        assert!(!host_terminal(&store).await);
    }

    async fn setup_with_timeouts(
        flags: SourceTimeoutFlags,
    ) -> (Router, AppState<FakeStateStore>, FakeStateStore) {
        let store = FakeStateStore::new();
        store.store_state("api_key", "root-secret").await.unwrap();
        store.store_state("dns_suffix", "home.lan").await.unwrap();
        let (app, state) = crate::build_platform_with_native(
            store.clone(),
            Arc::new(FakeDocker::new()),
            Arc::new(FakeRoutes::new()),
            Metrics::new(),
            Arc::new(FakeVmRuntime),
            Arc::new(crate::dns_records::UnservedZone),
            (None, flags),
            crate::ConsoleConfig::default(),
            Arc::new(crate::native::lifecycle::HostRuntime::default()),
        );
        (app, state, store)
    }

    #[tokio::test]
    async fn source_timeouts_default_to_fifteen_and_ten_minutes() {
        let (app, state, _) = setup_with_timeouts(SourceTimeoutFlags::default()).await;
        let (_, body) = call(&app, "GET", Value::Null).await;
        assert_eq!(
            body["buildTimeout"],
            json!({"effective": "15m", "source": "default", "setting": null})
        );
        assert_eq!(
            body["imageTimeout"],
            json!({"effective": "10m", "source": "default", "setting": null})
        );
        assert_eq!(source_timeouts(&state).await, SourceTimeouts::default());
    }

    #[tokio::test]
    async fn the_operators_source_timeouts_win_over_the_default_and_are_audited() {
        let (app, state, store) = setup_with_timeouts(SourceTimeoutFlags::default()).await;
        let (status, body) = call(
            &app,
            "PUT",
            json!({"buildTimeout": "45m", "imageTimeout": "2h"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["buildTimeout"],
            json!({"effective": "45m", "source": "operator", "setting": "45m"})
        );
        assert_eq!(
            body["imageTimeout"],
            json!({"effective": "2h", "source": "operator", "setting": "2h"})
        );
        assert_eq!(
            source_timeouts(&state).await,
            SourceTimeouts {
                build: Duration::from_secs(45 * 60),
                image: Duration::from_secs(2 * 3600),
            }
        );

        call(&app, "PUT", json!({"buildTimeout": "30m"})).await;
        let events: Vec<Value> = store
            .list_audit_events()
            .await
            .unwrap()
            .iter()
            .map(|body| serde_json::from_str(body).unwrap())
            .collect();
        let event = events
            .iter()
            .find(|event| event["subject"]["id"] == BUILD_TIMEOUT_SUBJECT)
            .expect("the change is audited under its own subject");
        assert_eq!(event["subject"]["name"], "Build timeout");
        assert_eq!(
            event["changes"],
            json!([{"setting": "build_timeout", "from": "45m", "to": "30m"}])
        );

        let (_, body) = call(
            &app,
            "PUT",
            json!({"buildTimeout": null, "imageTimeout": null}),
        )
        .await;
        assert_eq!(body["buildTimeout"]["source"], "default");
        assert_eq!(body["imageTimeout"]["effective"], "10m");
    }

    #[tokio::test]
    async fn the_command_line_pins_source_timeouts_over_the_operator() {
        let (app, state, store) = setup_with_timeouts(SourceTimeoutFlags {
            build: Some(Duration::from_secs(3600)),
            image: Some(Duration::from_secs(5 * 60)),
        })
        .await;
        let (_, body) = call(
            &app,
            "PUT",
            json!({"buildTimeout": "45m", "imageTimeout": "20m"}),
        )
        .await;
        assert_eq!(
            body["buildTimeout"],
            json!({"effective": "1h", "source": "command-line", "setting": "45m"})
        );
        assert_eq!(
            body["imageTimeout"],
            json!({"effective": "5m", "source": "command-line", "setting": "20m"})
        );
        assert_eq!(
            source_timeouts(&state).await,
            SourceTimeouts {
                build: Duration::from_secs(3600),
                image: Duration::from_secs(5 * 60),
            }
        );

        call(&app, "PUT", json!({"buildTimeout": "30m"})).await;
        let events: Vec<Value> = store
            .list_audit_events()
            .await
            .unwrap()
            .iter()
            .map(|body| serde_json::from_str(body).unwrap())
            .collect();
        assert!(
            events.iter().any(|event| event["changes"]
                == json!([{"setting": "build_timeout", "from": "45m", "to": "30m"}])),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn an_overflowing_source_timeout_is_refused() {
        let (app, _, _) = setup_with_timeouts(SourceTimeoutFlags::default()).await;
        let (status, body) =
            call(&app, "PUT", json!({"buildTimeout": "307445734561825861m"})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["error"],
            "'307445734561825861m' is not a duration like 30s, 5m, 2h or 30d"
        );
    }

    #[tokio::test]
    async fn a_zero_or_out_of_range_source_timeout_is_refused() {
        let (app, _, _) = setup_with_timeouts(SourceTimeoutFlags::default()).await;
        for value in ["0", "0m", "59s", "7h", "soon"] {
            for field in ["buildTimeout", "imageTimeout"] {
                let (status, body) = call(&app, "PUT", json!({ field: value })).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{field} {value}");
                if value == "0m" {
                    assert_eq!(
                        body["error"],
                        format!(
                            "{} must be between 1m and 6h",
                            if field == "buildTimeout" {
                                "build_timeout"
                            } else {
                                "image_timeout"
                            }
                        )
                    );
                }
            }
        }
        let (status, _) = call(
            &app,
            "PUT",
            json!({"auditEventsMaxAge": "45d", "buildTimeout": "0m"}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (_, body) = call(&app, "GET", Value::Null).await;
        assert_eq!(body["buildTimeout"]["source"], "default");
        assert_eq!(body["imageTimeout"]["source"], "default");
        assert_eq!(body["auditEventsMaxAge"]["source"], "default");
    }

    #[test]
    fn durations_format_to_the_shortest_text_that_reads_back() {
        for (seconds, text) in [
            (30 * 86_400, "30d"),
            (36 * 3600, "36h"),
            (90 * 60, "90m"),
            (45, "45s"),
        ] {
            let value = Duration::from_secs(seconds);
            assert_eq!(format_duration(value), text);
            assert_eq!(parse_duration(text).unwrap(), value);
        }
    }
}
