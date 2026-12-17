use crate::compose_app::{
    self, ComposeDefinition, ComposeDefinitionError, ComposeProject, Resolution,
};
use crate::docker::{AppNetwork, ApplicationContainer, DockerError, DockerRuntime};
use crate::error::ErrorReport;
use crate::ports;
use crate::routes::RouteStore;
use crate::store::{
    DevelopmentApplication, Publication, Runtime, StateStore, StoreError, VariableDelivery,
};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;

pub const APP_CONTAINER_PORT: u16 = 80;

/// Container name prefixes. Applications are keyed by their surrogate id, so a
/// rename never touches Docker; Platform Infra uses fixed, well-known names.
pub const APP_PREFIX: &str = "sf-app-";
pub const SYSTEM_PREFIX: &str = "sf-system-";

const ID_ALPHABET: &[u8] = b"abcdefghijkmnpqrstuvwxyz23456789";
const ID_LEN: usize = 12;

/// A short, stable, random identity. Lowercase base32 without the characters
/// that read ambiguously in a terminal (l/1, o/0), so an id copied out of
/// `docker ps` by eye lands correctly.
pub fn generate_app_id() -> String {
    use rand::Rng;
    let mut rng = rand::rng();
    (0..ID_LEN)
        .map(|_| ID_ALPHABET[rng.random_range(0..ID_ALPHABET.len())] as char)
        .collect()
}

/// Whether a name is shaped like an id `generate_app_id` makes. Cleanup
/// only touches what carries such an id, so anything else on the Host stays.
pub fn is_app_id(text: &str) -> bool {
    text.len() == ID_LEN && text.bytes().all(|byte| ID_ALPHABET.contains(&byte))
}

pub use crate::store::ApplicationRecord;

/// The states an Application row can be in. `pending` is written before any
/// Docker work starts, so a crash mid-deploy is visible rather than silent.
/// `stopped` is the Operator's doing and survives a Platform restart: a
/// stopped Application is not brought back until asked.
pub const STATUS_PENDING: &str = "pending";
pub const STATUS_RUNNING: &str = "running";
pub const STATUS_FAILED: &str = "failed";
pub const STATUS_STOPPED: &str = "stopped";

/// How an Application was defined. A Compose Application (ADR-0014) carries
/// its definition on the row; the other two carry an image reference.
pub const SOURCE_IMAGE: &str = "image";
pub const SOURCE_PATH: &str = "path";
pub const SOURCE_COMPOSE: &str = "compose";
pub const SOURCE_GIT: &str = "git";
pub const SOURCE_NATIVE: &str = "native";
pub const SOURCE_EXTERNAL: &str = "external";

/// Names reserved for Platform Infra — remove must reject these. Only the
/// proxy is left: DNS moved into the binary (ADR-0017) and the state store
/// into files (ADR-0018), so "coredns" and "postgres" are names an Operator
/// may now give an Application of their own.

#[derive(Debug)]
pub enum DeployError {
    NotInitialized,
    AlreadyExists(String),
    NotFound(String),
    InvalidName(String),
    InvalidHostname(String),
    MissingImage,
    MissingPath,
    MissingCompose,
    Readiness(String),
    InvalidDevelopment(String),
    InvalidCompose(ComposeDefinitionError),
    Docker(DockerError),
    /// No Host port left for the Application's Web Target to answer on.
    NoWebTargetPort(crate::ports::NoPortAvailable),
    /// The request asked for a native Runtime, which the Platform records
    /// but cannot run yet (ADR-0028).
    NativeUnavailable,
    InvalidNative(String),
    InvalidExternal(String),
    Native(anyhow::Error),
    /// The request asked to change a Publication chosen at creation.
    PublicationFixed,
    Route(crate::routes::RouteError),
    Connectivity(crate::connectivity::ConnectivityError),
    Store(StoreError),
    Source(crate::source::SourceError),
}

/// Why an unpublished Application refuses a Hostname, an alias or a Web
/// Target in a request.
const UNPUBLISHED_HAS_NO_HOSTNAME: &str = "an unpublished Application has no Hostname";

impl std::fmt::Display for DeployError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeployError::NotInitialized => {
                write!(f, "platform is not initialized; run 'self-host init' first")
            }
            DeployError::AlreadyExists(name) => {
                write!(f, "Application '{name}' already exists")
            }
            DeployError::NotFound(id) => write!(f, "Application '{id}' not found"),
            DeployError::InvalidName(msg) => write!(f, "invalid Application name: {msg}"),
            DeployError::InvalidHostname(msg) => {
                write!(f, "invalid Application Hostname: {msg}")
            }
            DeployError::MissingImage => write!(f, "image is required"),
            DeployError::MissingPath => write!(f, "path is required"),
            DeployError::Readiness(message) => write!(f, "{message}"),
            DeployError::MissingCompose => write!(f, "a Compose definition is required"),
            DeployError::InvalidDevelopment(message) => {
                write!(f, "invalid custom image: {message}")
            }
            DeployError::InvalidCompose(_) => write!(f, "invalid Compose definition"),
            DeployError::Docker(_) => write!(f, "failed to deploy the Application"),
            DeployError::NoWebTargetPort(_) => {
                write!(f, "failed to publish the Application on the LAN")
            }
            DeployError::InvalidNative(message) => {
                write!(f, "invalid native Application: {message}")
            }
            DeployError::InvalidExternal(message) => {
                write!(f, "invalid External Application: {message}")
            }
            DeployError::Native(_) => write!(f, "native Application operation failed"),
            DeployError::NativeUnavailable => write!(
                f,
                "native execution is not available yet; the Application runtime must be container"
            ),
            DeployError::PublicationFixed => {
                write!(f, "publication cannot be changed after creation yet")
            }
            DeployError::Route(error) => write!(f, "{error}"),
            DeployError::Connectivity(error) => write!(f, "{error}"),
            DeployError::Store(_) => write!(f, "failed to record the Application"),
            DeployError::Source(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for DeployError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DeployError::InvalidCompose(e) => Some(e),
            DeployError::Native(e) => Some(e.as_ref()),
            DeployError::Docker(e) => Some(e),
            DeployError::NoWebTargetPort(e) => Some(e),
            DeployError::Store(e) => Some(e),
            DeployError::Source(e) => Some(e),
            _ => None,
        }
    }
}

impl From<DockerError> for DeployError {
    fn from(e: DockerError) -> Self {
        DeployError::Docker(e)
    }
}

impl From<StoreError> for DeployError {
    fn from(e: StoreError) -> Self {
        DeployError::Store(e)
    }
}

impl From<crate::source::SourceError> for DeployError {
    fn from(error: crate::source::SourceError) -> Self {
        Self::Source(error)
    }
}

impl From<ComposeDefinitionError> for DeployError {
    fn from(e: ComposeDefinitionError) -> Self {
        DeployError::InvalidCompose(e)
    }
}

pub fn validate_app_name(name: &str) -> Result<(), DeployError> {
    if name.trim().is_empty() {
        return Err(DeployError::InvalidName("must not be blank".into()));
    }
    if name.chars().count() > 63 {
        return Err(DeployError::InvalidName(
            "must be at most 63 characters".into(),
        ));
    }
    if name.chars().any(char::is_control) {
        return Err(DeployError::InvalidName(
            "must not contain control characters".into(),
        ));
    }
    Ok(())
}

pub fn default_hostname(label: &str, dns_suffix: &str) -> String {
    format!("{label}.{dns_suffix}")
}

/// Display names never become machine identifiers verbatim. DNS labels use
/// only ASCII; a name with no ASCII letters or digits uses its stable id.
fn technical_label(name: &str, id: &str) -> String {
    let mut label = String::new();
    let mut separator = false;
    for character in name.chars() {
        if character.is_ascii_alphanumeric() {
            if separator && !label.is_empty() {
                label.push('-');
            }
            label.push(character.to_ascii_lowercase());
            separator = false;
        } else {
            separator = true;
        }
    }
    if label.is_empty() {
        id.into()
    } else {
        label.truncate(63);
        label.trim_end_matches('-').into()
    }
}

/// Called only for a new, published Application with no explicit Hostname.
/// The API holds the shared DNS namespace lock through its record write.
async fn generated_hostname(
    store: &impl StateStore,
    name: &str,
    id: &str,
    suffix: &str,
) -> Result<String, DeployError> {
    let mut occupied =
        std::collections::HashSet::from([format!("console.{suffix}"), format!("admin.{suffix}")]);
    for app in store.list_applications().await? {
        occupied.extend(
            crate::routes::hostnames(&app)
                .into_iter()
                .map(str::to_owned),
        );
    }
    occupied.extend(
        crate::dns_records::load(store)
            .await?
            .into_iter()
            .map(|record| format!("{}.{suffix}", record.name)),
    );
    occupied.extend(
        crate::environments::load(store)
            .await?
            .into_iter()
            .map(|machine| machine.hostname),
    );
    let label = technical_label(name, id);
    for attempt in 0..=occupied.len() {
        let candidate = if attempt == 0 {
            label.clone()
        } else {
            let tail = if attempt == 1 {
                id.into()
            } else {
                format!("{id}-{attempt}")
            };
            let prefix = label.chars().take(63 - tail.len() - 1).collect::<String>();
            format!("{}-{tail}", prefix.trim_end_matches('-'))
        };
        let hostname = default_hostname(&candidate, suffix);
        if !occupied.contains(&hostname) {
            return Ok(hostname);
        }
    }
    unreachable!("there are more candidates than occupied Hostnames")
}

/// A Hostname is matched against the `Host` header of every request, so
/// anything that is
/// not a DNS name is refused here rather than written into the router file.
pub fn validate_hostname(hostname: &str) -> Result<(), DeployError> {
    if hostname.is_empty() {
        return Err(DeployError::InvalidHostname("must not be empty".into()));
    }
    if hostname.len() > 253 {
        return Err(DeployError::InvalidHostname(
            "must be at most 253 characters".into(),
        ));
    }
    let valid = hostname
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '.');
    if !valid {
        return Err(DeployError::InvalidHostname(
            "must be lowercase alphanumeric, hyphens and dots".into(),
        ));
    }
    if hostname.starts_with(['-', '.']) || hostname.ends_with(['-', '.']) {
        return Err(DeployError::InvalidHostname(
            "must not start or end with a hyphen or a dot".into(),
        ));
    }
    Ok(())
}

/// Checks the Hostname and every alias an Application is about to be saved
/// with, and refuses an alias that another Application already answers on.
/// An unpublished Application has nothing to check and takes no name from
/// the Zone (ADR-0028).
pub(crate) async fn validate_routing(
    store: &impl StateStore,
    record: &ApplicationRecord,
) -> Result<(), DeployError> {
    let suffix = store
        .get_state("dns_suffix")
        .await?
        .ok_or(DeployError::NotInitialized)?;
    let records = crate::dns_records::load(store).await?;
    let machines = crate::environments::load(store).await?;
    for hostname in crate::routes::hostnames(record) {
        validate_hostname(hostname)?;
        if hostname == suffix {
            return Err(DeployError::InvalidHostname(format!(
                "'{suffix}' is the apex of the Zone"
            )));
        }
        if let Some(taken) = records
            .iter()
            .find(|existing| hostname == format!("{}.{}", existing.name, suffix))
        {
            return Err(DeployError::InvalidHostname(format!(
                "'{hostname}' is already answered by Record '{}'",
                taken.key()
            )));
        }
        if let Some(machine) = machines.iter().find(|machine| machine.hostname == hostname) {
            return Err(DeployError::InvalidHostname(format!(
                "'{hostname}' is already answered by Virtual machine '{}'",
                machine.config.name
            )));
        }
    }

    crate::routes::validate_rules(
        record,
        &store.list_applications().await?,
        &format!("console.{suffix}"),
    )
    .map_err(DeployError::Route)?;

    Ok(())
}

async fn validate_connectivity(
    store: &impl StateStore,
    record: &ApplicationRecord,
) -> Result<(), DeployError> {
    crate::connectivity::validate(record, &store.list_applications().await?)
        .map_err(DeployError::Connectivity)?;
    if let Some(compose) = &record.compose {
        let env = store.get_all_env(&record.id).await?;
        let definition = ComposeDefinition::parse_with(compose, &env, Resolution::Check)?;
        crate::connectivity::validate_definition(&record.network_policy, &definition)
            .map_err(DeployError::Connectivity)?;
    }
    Ok(())
}

async fn ensure_application_networks(
    store: &impl StateStore,
    docker: &(impl DockerRuntime + ?Sized),
    record: &ApplicationRecord,
) -> Result<crate::connectivity::NetworkPlan, DeployError> {
    let plan = crate::connectivity::plan(record, &store.list_applications().await?);
    for name in &plan.internal_networks {
        docker.ensure_private_network(name).await?;
    }
    if !plan.internal_networks.contains(&plan.primary_network)
        && (record.compose.is_none() || plan.shared)
    {
        docker.ensure_network(&plan.primary_network).await?;
    }
    Ok(plan)
}

async fn reconcile_private_connections(
    store: &impl StateStore,
    docker: &(impl DockerRuntime + ?Sized),
) -> Result<(), DeployError> {
    for consumer in store.list_applications().await? {
        if consumer.runtime != Runtime::Container {
            continue;
        }
        let plan = ensure_application_networks(store, docker, &consumer).await?;
        for (_, container) in containers_of(&consumer) {
            if docker.container_state(&container).await?.is_some() {
                docker
                    .sync_private_networks(&container, &plan.internal_networks)
                    .await?;
            }
        }
    }
    Ok(())
}

/// What the container says about itself. Routing is not in here: it lives in
/// the Platform's route table (ADR-0019), so that changing where an
/// Application answers never has to recreate a container.
pub fn identity_labels(id: &str, name: &str) -> Vec<(String, String)> {
    vec![
        ("sf.app.id".into(), id.to_string()),
        ("sf.app.name".into(), name.to_string()),
    ]
}

fn deploy_failed(app: &ApplicationRecord) -> bool {
    app.status == STATUS_FAILED || (app.status == STATUS_RUNNING && app.last_error.is_some())
}

pub(crate) const SERVING_KIND: &str = "serving-application";

const SERVING: crate::collection::Collection<ApplicationRecord> =
    crate::collection::Collection::new(SERVING_KIND);

impl crate::collection::Keyed for ApplicationRecord {
    fn key(&self) -> String {
        self.id.clone()
    }
}

fn record_serving<'a>(
    store: &'a impl StateStore,
    app: &'a ApplicationRecord,
    status: &'a str,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), StoreError>> + Send + 'a>> {
    Box::pin(async move {
        if app.runtime == Runtime::Container
            && crate::postgres::metadata(store, &app.id).await?.is_none()
        {
            let mut serving = Box::new(app.clone());
            serving.status = status.into();
            serving.last_error = None;
            SERVING.upsert(store, &serving).await?;
        }
        Ok(())
    })
}

pub(crate) fn set_serving_status<'a>(
    store: &'a impl StateStore,
    id: &'a str,
    status: &'a str,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), StoreError>> + Send + 'a>> {
    Box::pin(async move {
        if let Some(mut serving) = SERVING.get(store, id).await?.map(Box::new) {
            serving.status = status.into();
            SERVING.upsert(store, &serving).await?;
        }
        Ok(())
    })
}

pub(crate) async fn clear_serving(store: &impl StateStore, id: &str) -> Result<(), StoreError> {
    SERVING.remove(store, id).await?;
    Ok(())
}

async fn running_serving(store: &impl StateStore, id: &str) -> Option<Box<ApplicationRecord>> {
    SERVING
        .get(store, id)
        .await
        .ok()
        .flatten()
        .filter(|snapshot| snapshot.status == STATUS_RUNNING)
        .map(Box::new)
}

async fn has_serving(store: &impl StateStore, app: &ApplicationRecord) -> bool {
    if app.runtime != Runtime::Container {
        return true;
    }
    if crate::postgres::metadata(store, &app.id)
        .await
        .ok()
        .flatten()
        .is_some()
    {
        return true;
    }
    running_serving(store, &app.id).await.is_some()
}

pub(crate) async fn serving_definition<'a>(
    store: &impl StateStore,
    app: &'a ApplicationRecord,
) -> Option<Cow<'a, ApplicationRecord>> {
    if app.runtime != Runtime::Container || app.status != STATUS_RUNNING || app.last_error.is_none()
    {
        return Some(Cow::Borrowed(app));
    }
    if crate::postgres::metadata(store, &app.id)
        .await
        .ok()?
        .is_some()
    {
        return Some(Cow::Borrowed(app));
    }
    let snapshot = running_serving(store, &app.id).await?;
    Some(Cow::Owned(ApplicationRecord {
        image: snapshot.image,
        compose: snapshot.compose,
        web_service: snapshot.web_service,
        web_port: snapshot.web_port,
        ..app.clone()
    }))
}

struct RunningWorkload {
    snapshot: Option<Box<ApplicationRecord>>,
    containers: std::collections::BTreeMap<String, (String, String)>,
}

impl RunningWorkload {
    async fn instance(
        docker: &(impl DockerRuntime + ?Sized),
        name: &str,
    ) -> Option<(String, String)> {
        let state = docker.container_state(name).await.ok()??;
        (state.is_running()
            && state.health.as_deref() != Some("unhealthy")
            && !state.id.is_empty()
            && !state.started_at.is_empty())
        .then_some((state.id, state.started_at))
    }

    async fn capture(
        docker: &(impl DockerRuntime + ?Sized),
        snapshot: Box<ApplicationRecord>,
        keep_snapshot: bool,
    ) -> Option<Self> {
        let names = docker.application_containers(&snapshot.id).await.ok()?;
        let mut containers = std::collections::BTreeMap::new();
        for (_, name) in containers_of(&snapshot) {
            if !names.contains(&name) {
                return None;
            }
            let instance = Self::instance(docker, &name).await?;
            containers.insert(name, instance);
        }
        (!containers.is_empty()).then_some(Self {
            snapshot: keep_snapshot.then_some(snapshot),
            containers,
        })
    }

    async fn inspect_serving(
        store: &impl StateStore,
        docker: &(impl DockerRuntime + ?Sized),
        id: &str,
    ) -> Option<Self> {
        let snapshot = SERVING.get(store, id).await.ok()??;
        Self::capture(docker, Box::new(snapshot), true).await
    }

    fn inspect<'a>(
        store: &'a impl StateStore,
        docker: &'a (impl DockerRuntime + ?Sized),
        routes: &'a (impl RouteStore + ?Sized),
        app: &'a ApplicationRecord,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<Self>> + Send + 'a>> {
        Box::pin(async move {
            if app.publication == Publication::Web && !routes.is_published(&app.id) {
                return None;
            }
            let managed_postgres = crate::postgres::metadata(store, &app.id)
                .await
                .ok()?
                .is_some();
            let snapshot = if managed_postgres {
                (app.status == STATUS_RUNNING).then(|| Box::new(app.clone()))?
            } else {
                running_serving(store, &app.id).await?
            };
            Self::capture(docker, snapshot, !managed_postgres).await
        })
    }

    async fn unchanged(&self, docker: &(impl DockerRuntime + ?Sized)) -> bool {
        for (name, instance) in &self.containers {
            if Self::instance(docker, name).await.as_ref() != Some(instance) {
                return false;
            }
        }
        true
    }

    async fn restore_if_unchanged(
        self,
        store: &impl StateStore,
        docker: &(impl DockerRuntime + ?Sized),
    ) -> bool {
        if !self.unchanged(docker).await {
            return false;
        }
        match self.snapshot {
            Some(snapshot) => record_serving(store, &snapshot, &snapshot.status)
                .await
                .is_ok(),
            None => true,
        }
    }
}

enum WorkloadChange {
    Up,
    Pinned,
    Recreate,
}

enum PreparedWorkload {
    Compose(Box<ComposeProject>),
    Container(Box<ApplicationContainer>),
}

fn apply_workload<'a>(
    store: &'a impl StateStore,
    docker: &'a (impl DockerRuntime + ?Sized),
    app: &'a ApplicationRecord,
    change: WorkloadChange,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), DeployError>> + Send + 'a>> {
    Box::pin(async move {
        let prepared = if app.compose.is_some() {
            PreparedWorkload::Compose(Box::new(
                render_project(store, app, Some((docker, &change))).await?,
            ))
        } else {
            PreparedWorkload::Container(Box::new(prepare_container(store, docker, app).await?))
        };
        let previous = RunningWorkload::inspect_serving(store, docker, &app.id).await;
        clear_serving(store, &app.id).await?;
        let outcome = match prepared {
            PreparedWorkload::Compose(project) => match change {
                WorkloadChange::Up => docker.compose_up(&project).await,
                WorkloadChange::Pinned => docker.compose_up_pinned(&project).await,
                WorkloadChange::Recreate => docker.compose_recreate(&project).await,
            },
            PreparedWorkload::Container(container) => docker.run_application(*container).await,
        };
        if let Err(error) = outcome {
            if let Some(previous) = previous {
                previous.restore_if_unchanged(store, docker).await;
            }
            return Err(error.into());
        }
        record_serving(store, app, STATUS_PENDING).await?;
        Ok(())
    })
}

async fn record_failure(
    store: &impl StateStore,
    docker: &(impl DockerRuntime + ?Sized),
    routes: &(impl RouteStore + ?Sized),
    record: &ApplicationRecord,
    previous: Option<RunningWorkload>,
    report: Option<ErrorReport>,
) {
    let unchanged = match previous {
        Some(previous)
            if record.publication == Publication::Unpublished
                || routes.is_published(&record.id) =>
        {
            previous.restore_if_unchanged(store, docker).await
        }
        _ => false,
    };
    let status = if unchanged {
        STATUS_RUNNING
    } else {
        let _ = set_serving_status(store, &record.id, STATUS_FAILED).await;
        STATUS_FAILED
    };
    let saved = store
        .set_application_outcome(&record.id, status, report)
        .await;
    if unchanged && let Ok(current) = saved {
        routes.publish(&current);
    } else {
        routes.withdraw(&record.id);
    }
}

async fn proxy_ip(
    docker: &(impl DockerRuntime + ?Sized),
    network: AppNetwork<'_>,
    env: &mut Vec<(String, String)>,
) -> Result<String, DockerError> {
    if let Some((_, value)) = env.iter().find(|(key, _)| key == compose_app::PROXY_IP) {
        return Ok(value.clone());
    }
    let ip = docker.network_gateway(network).await?.to_string();
    env.push((compose_app::PROXY_IP.into(), ip.clone()));
    Ok(ip)
}

async fn prepare_container(
    store: &impl StateStore,
    docker: &(impl DockerRuntime + ?Sized),
    record: &ApplicationRecord,
) -> Result<ApplicationContainer, DeployError> {
    let plan = ensure_application_networks(store, docker, record).await?;
    let mut env = store.get_all_env(&record.id).await?;
    if env.iter().any(|(key, _)| key.contains('=')) {
        return Err(DeployError::Readiness(
            "Variable names cannot contain '='".into(),
        ));
    }
    if !plan.internal_networks.contains(&plan.primary_network) {
        proxy_ip(docker, AppNetwork::Single(&plan.primary_network), &mut env).await?;
    }
    if docker.image_id(&record.image).await?.is_none() {
        if record.source != SOURCE_IMAGE || crate::docker::built_on_host(&record.image) {
            return Err(DeployError::Readiness(format!(
                "image '{}' is unavailable locally",
                record.image
            )));
        }
        docker.pull_image(&record.image).await?;
    }
    let mut labels = identity_labels(&record.id, &record.name);
    if record.git.is_some() {
        labels.push(("sf.source".into(), "git".into()));
    }
    Ok(ApplicationContainer {
        name: container_name_for(&record.id),
        image: record.image.clone(),
        labels,
        network: plan.primary_network,
        additional_networks: plan.additional_networks,
        ports: web_target_publication(record),
        env: env.into_iter().map(|(k, v)| format!("{k}={v}")).collect(),
    })
}

/// What a deploy request says beyond the Application's definition: where it
/// answers and how it runs (ADR-0028). A field left unsaid means what every
/// Application meant before the field existed, except `variable_delivery`,
/// which a new Application reads as `Referenced`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeployOptions {
    /// The Hostname, instead of `<name>.<suffix>`.
    pub hostname: Option<String>,
    /// Extra Hostnames the Application also answers on.
    pub aliases: Option<Vec<String>>,
    pub runtime: Option<Runtime>,
    pub publication: Option<Publication>,
    pub variable_delivery: Option<VariableDelivery>,
    pub route_rules: Option<Vec<crate::store::RouteRule>>,
    pub network_policy: Option<crate::store::NetworkPolicy>,
}

/// Publication is chosen at creation (ADR-0028): a deploy under a name
/// already on record keeps the row's, and one asking for the other kind is
/// refused. A new Application is published unless it says otherwise.
fn settle_publication(
    requested: Option<Publication>,
    current: Option<Publication>,
) -> Result<Publication, DeployError> {
    match (requested, current) {
        (Some(requested), Some(current)) if requested != current => {
            Err(DeployError::PublicationFixed)
        }
        (Some(requested), _) => Ok(requested),
        (None, Some(current)) => Ok(current),
        (None, None) => Ok(Publication::default()),
    }
}

/// The Publication a deploy under `name` ends up with, settled before the
/// definition is checked so an unpublished file is not asked for a Web
/// Target it does not have.
async fn publication_for(
    store: &impl StateStore,
    name: &str,
    options: &DeployOptions,
) -> Result<Publication, DeployError> {
    let current = store
        .find_application_by_name(name)
        .await?
        .map(|app| app.publication);
    settle_publication(options.publication, current)
}

/// An unpublished Application has nothing to route, so a request that names
/// a Hostname, an alias or a Web Target for one is refused rather than
/// recorded and ignored. An empty value is how a form says nothing.
pub(crate) fn refuse_routing_for_unpublished(
    hostname: Option<&str>,
    aliases: Option<&[String]>,
    web_service: Option<&str>,
    web_port: Option<u16>,
) -> Result<(), DeployError> {
    let names_routing = hostname.is_some_and(|h| !h.trim().is_empty())
        || aliases.is_some_and(|a| !a.is_empty())
        || web_service.is_some_and(|s| !s.trim().is_empty())
        || web_port.is_some();
    if names_routing {
        return Err(DeployError::InvalidHostname(
            UNPUBLISHED_HAS_NO_HOSTNAME.into(),
        ));
    }
    Ok(())
}

/// Builds the row for a deploy, reusing the existing Application when the name
/// is already taken so that a redeploy keeps its id, and therefore its
/// container and its environment.
async fn pending_record(
    store: &impl StateStore,
    name: &str,
    image: String,
    source: &str,
    definition: Option<ComposeSpec>,
    options: &DeployOptions,
) -> Result<ApplicationRecord, DeployError> {
    let dns_suffix = store
        .get_state("dns_suffix")
        .await?
        .ok_or(DeployError::NotInitialized)?;

    let existing = store.find_application_by_name(name).await?;
    if let Some(app) = &existing
        && crate::postgres::metadata(store, &app.id).await?.is_some()
    {
        return Err(DeployError::Connectivity(
            crate::connectivity::ConnectivityError(
                "Use the managed PostgreSQL controls to preserve its version, credentials and data"
                    .into(),
            ),
        ));
    }
    let id = existing
        .as_ref()
        .map(|a| a.id.clone())
        .unwrap_or_else(generate_app_id);
    let mut runtime = options
        .runtime
        .clone()
        .or_else(|| existing.as_ref().map(|a| a.runtime.clone()))
        .unwrap_or_default();
    if existing
        .as_ref()
        .is_some_and(|a| std::mem::discriminant(&a.runtime) != std::mem::discriminant(&runtime))
    {
        return Err(DeployError::InvalidNative(
            "Application Runtime cannot be changed".into(),
        ));
    }
    if source != SOURCE_NATIVE && source != SOURCE_GIT && matches!(runtime, Runtime::Native(_)) {
        return Err(DeployError::NativeUnavailable);
    }
    if (source == SOURCE_EXTERNAL) != runtime.is_external() {
        return Err(DeployError::InvalidExternal(
            "an External Application is deployed from an upstream address only".into(),
        ));
    }
    let publication = settle_publication(
        options.publication,
        existing.as_ref().map(|app| app.publication),
    )?;
    let variable_delivery = options
        .variable_delivery
        .or_else(|| existing.as_ref().map(|app| app.variable_delivery))
        .unwrap_or(VariableDelivery::Referenced);

    if let Runtime::Native(definition) = &mut runtime {
        if source != SOURCE_GIT && (definition.worker.is_some() || !definition.build.is_empty()) {
            return Err(DeployError::InvalidNative(
                "native build commands and Workers require a Git source".into(),
            ));
        }
        crate::native::lifecycle::validate_definition(&id, definition, publication)
            .map_err(|e| DeployError::InvalidNative(e.to_string()))?;
        if source == SOURCE_GIT {
            crate::native::lifecycle::refuse_git_replicas(definition)
                .map_err(|e| DeployError::InvalidNative(e.to_string()))?;
        }
        crate::native::lifecycle::validate_port(store, &id, definition.port).await?;
    }
    let (hostname, aliases, web_target_port) = match publication {
        // No Hostname, no Record, no route, no Host port.
        Publication::Unpublished => {
            refuse_routing_for_unpublished(
                options.hostname.as_deref(),
                options.aliases.as_deref(),
                definition.as_ref().and_then(|d| d.web_service.as_deref()),
                definition.as_ref().and_then(|d| d.web_port),
            )?;
            (String::new(), Vec::new(), None)
        }
        Publication::Web => {
            let hostname = match (&options.hostname, &existing) {
                (Some(h), _) => h.clone(),
                (None, Some(app)) => app.hostname.clone(),
                (None, None) => generated_hostname(store, name, &id, &dns_suffix).await?,
            };
            let aliases = match (&options.aliases, &existing) {
                (Some(a), _) => a.clone(),
                (None, Some(app)) => app.aliases.clone(),
                (None, None) => vec![],
            };
            let port = match &runtime {
                Runtime::Native(definition) => {
                    Some(definition.port.expect("validated native Web Target port"))
                }
                Runtime::Container => match existing.as_ref().and_then(|app| app.web_target_port) {
                    Some(port) => Some(port),
                    None => Some(allocate_web_target_port(store).await?),
                },
                Runtime::External(_) => None,
            };
            (hostname, aliases, port)
        }
    };

    let record = ApplicationRecord {
        id,
        name: name.to_string(),
        hostname,
        aliases,
        image,
        status: STATUS_PENDING.into(),
        source: source.to_string(),
        git: None,
        git_build: None,
        last_error: None,
        compose: definition.as_ref().map(|d| d.compose.clone()),
        web_service: definition.as_ref().and_then(|d| d.web_service.clone()),
        web_port: definition.as_ref().and_then(|d| d.web_port),
        web_target_port,
        development: None,
        runtime,
        publication,
        variable_delivery,
        route_rules: options
            .route_rules
            .clone()
            .or_else(|| existing.as_ref().map(|app| app.route_rules.clone()))
            .unwrap_or_default(),
        redirects: existing
            .as_ref()
            .map(|app| app.redirects.clone())
            .unwrap_or_default(),
        rewrite_host: existing.as_ref().and_then(|app| app.rewrite_host),
        network_policy: options
            .network_policy
            .clone()
            .or_else(|| existing.as_ref().map(|app| app.network_policy.clone()))
            .unwrap_or_else(crate::store::NetworkPolicy::private),
    };

    if let Some(previous) = &existing
        && previous.compose.is_none()
        && previous.network_policy != record.network_policy
    {
        return Err(DeployError::Connectivity(
            crate::connectivity::ConnectivityError(
                "network policy changes require a Compose Application".into(),
            ),
        ));
    }
    validate_routing(store, &record).await?;
    validate_connectivity(store, &record).await?;

    Ok(record)
}

/// The generated Compose file for a development Application. It is stored for
/// deployment, while `DevelopmentApplication` retains the form settings.
pub fn development_compose(settings: &DevelopmentApplication) -> String {
    let command = settings.command.replace('$', "$$");
    [
        "services:".to_string(),
        "  web:".to_string(),
        format!(
            "    image: {}",
            serde_json::to_string(&settings.tag).unwrap()
        ),
        format!(
            "    command: [\"sh\", \"-c\", {}]",
            serde_json::to_string(&command).unwrap()
        ),
        format!("    expose: [{}]", settings.web_port),
        if settings.persist_data {
            "    volumes:\n      - data:/data\nvolumes:\n  data: {}".to_string()
        } else {
            String::new()
        },
        String::new(),
    ]
    .join("\n")
}

fn validate_development(settings: &DevelopmentApplication) -> Result<(), DeployError> {
    if settings.image_id.is_empty() || settings.image_id.len() > 128 {
        return Err(DeployError::InvalidDevelopment(
            "image ID is required".into(),
        ));
    }
    if settings.tag.is_empty() || settings.tag.len() > 512 {
        return Err(DeployError::InvalidDevelopment(
            "image tag is required".into(),
        ));
    }
    if settings.command.trim().is_empty() || settings.command.len() > 16 * 1024 {
        return Err(DeployError::InvalidDevelopment(
            "start command is required".into(),
        ));
    }
    if settings.web_port == 0 {
        return Err(DeployError::InvalidDevelopment(
            "web port must be between 1 and 65535".into(),
        ));
    }
    Ok(())
}

/// A Host port for this Application's Web Target, avoiding every port
/// already handed out. A redeploy keeps the port it was given: nothing
/// outside the Platform depends on the number, but an Operator reading
/// `docker ps` should not find it different every time.
async fn allocate_web_target_port(store: &impl StateStore) -> Result<u16, DeployError> {
    let mut taken: std::collections::BTreeSet<u16> = store
        .list_applications()
        .await?
        .iter()
        .filter_map(|app| app.web_target_port)
        .collect();
    taken.extend(crate::postgres::reserved_ports(store).await?);
    ports::allocate(&taken).map_err(DeployError::NoWebTargetPort)
}

/// Where the Web Target answers on the Host, as Docker publishes it. Empty
/// until the Application has a port, which is every Application deployed
/// before the proxy moved into the binary, and always empty for an
/// unpublished Application, which has no Web Target.
fn web_target_publication(record: &ApplicationRecord) -> Vec<String> {
    if record.publication == Publication::Unpublished {
        return Vec::new();
    }
    record
        .web_target_port
        .map(|host_port| {
            vec![ports::publication(
                host_port,
                record.web_port.unwrap_or(APP_CONTAINER_PORT),
            )]
        })
        .unwrap_or_default()
}

/// What a Compose deploy carries besides a name: the file, the image behind
/// the Hostname and where in the file the Hostname points.
struct ComposeSpec {
    compose: String,
    image: String,
    web_service: Option<String>,
    web_port: Option<u16>,
}

/// A deploy that is on record but not yet carried out. The row is already
/// `pending`, so the caller can either finish it inline — the CLI, which must
/// report the outcome — or hand it to a task and answer straight away. It
/// serializes so a queued deploy survives a restart of the daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingDeploy {
    pub record: ApplicationRecord,
    work: DeployWork,
}

impl PendingDeploy {
    async fn save(
        store: &impl StateStore,
        record: ApplicationRecord,
        work: DeployWork,
    ) -> Result<Self, DeployError> {
        store.insert_application(&record).await?;
        Ok(Self { record, work })
    }

    pub(crate) fn managed_compose(record: ApplicationRecord) -> Self {
        Self {
            record,
            work: DeployWork::ComposeUp,
        }
    }
    /// True when there is nothing left for Docker to do, and therefore nothing
    /// to wait for.
    pub fn is_settled(&self) -> bool {
        matches!(self.work, DeployWork::Settled)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum DeployWork {
    /// Nothing for Docker to do: a rename, or a change of Hostname or
    /// aliases. The container is keyed by id and the route is a table entry,
    /// so only the route has to be rewritten.
    Settled,
    /// Apply network grants without starting an Application.
    NetworksOnly,
    Pull,
    Native {
        running: bool,
    },
    Build {
        path: String,
    },
    /// An existing container has to go before the new one can take its name.
    Recreate {
        pull: bool,
    },
    /// `docker compose up`: Compose pulls what is missing and recreates only
    /// the services whose definition changed.
    ComposeUp,
    /// Pulls each image a registry serves first, then `docker compose up`,
    /// which also recreates the services whose image changed.
    PullComposeUp,
    RecoverCompose,
}

/// Accepts a native definition without touching Docker or starting code.
pub async fn prepare_deploy_native(
    store: &impl StateStore,
    name: &str,
    options: DeployOptions,
    environment: Vec<(String, String)>,
) -> Result<PendingDeploy, DeployError> {
    validate_app_name(name)?;
    if !store.is_initialized().await? {
        return Err(DeployError::NotInitialized);
    }
    if !matches!(options.runtime, Some(Runtime::Native(_))) {
        return Err(DeployError::InvalidNative(
            "native source requires native Runtime".into(),
        ));
    }
    crate::native::lifecycle::validate_new_environment(&environment)
        .map_err(|e| DeployError::InvalidNative(e.to_string()))?;
    let previous = store.find_application_by_name(name).await?;
    let record = pending_record(store, name, String::new(), SOURCE_NATIVE, None, &options).await?;
    let running = previous.is_none_or(|a| a.status != STATUS_STOPPED);
    store.insert_application(&record).await?;
    for (key, value) in environment {
        store.set_env(&record.id, &key, &value).await?;
    }
    Ok(PendingDeploy {
        record,
        work: DeployWork::Native { running },
    })
}

pub async fn prepare_deploy_external(
    store: &impl StateStore,
    name: &str,
    mut options: DeployOptions,
) -> Result<PendingDeploy, DeployError> {
    validate_app_name(name)?;
    if !store.is_initialized().await? {
        return Err(DeployError::NotInitialized);
    }
    let Some(Runtime::External(definition)) = &options.runtime else {
        return Err(DeployError::InvalidExternal(
            "external source requires the external Runtime".into(),
        ));
    };
    let definition = crate::external::validate(definition)
        .map_err(|e| DeployError::InvalidExternal(e.to_string()))?;
    if options.publication == Some(Publication::Unpublished) {
        return Err(DeployError::InvalidExternal(
            "an External Application is reached only through its Hostname".into(),
        ));
    }
    if options.network_policy.is_some() {
        return Err(DeployError::InvalidExternal(
            "an External Application has no network policy".into(),
        ));
    }
    options.runtime = Some(Runtime::External(definition));
    let previous = store.find_application_by_name(name).await?;
    let mut record =
        pending_record(store, name, String::new(), SOURCE_EXTERNAL, None, &options).await?;
    record.status = if previous.is_some_and(|a| a.status == STATUS_STOPPED) {
        STATUS_STOPPED.into()
    } else {
        STATUS_RUNNING.into()
    };
    store.insert_application(&record).await?;
    Ok(PendingDeploy {
        record,
        work: DeployWork::Settled,
    })
}

async fn prepare_external_update(
    store: &impl StateStore,
    current: ApplicationRecord,
    update: ApplicationUpdate,
) -> Result<PendingDeploy, DeployError> {
    settle_publication(update.publication, Some(current.publication))?;
    if update.image.is_some()
        || update.compose.is_some()
        || update.development.is_some()
        || update.web_service.is_some()
        || update.web_port.is_some()
        || update.network_policy.is_some()
    {
        return Err(DeployError::InvalidExternal(
            "External updates accept the upstream and pin through runtime".into(),
        ));
    }
    let mut record = current.clone();
    if let Some(runtime) = update.runtime {
        let Runtime::External(definition) = runtime else {
            return Err(DeployError::InvalidExternal(
                "Application Runtime cannot be changed".into(),
            ));
        };
        let definition = crate::external::validate(&definition)
            .map_err(|e| DeployError::InvalidExternal(e.to_string()))?;
        record.runtime = Runtime::External(definition);
    }
    record.name = update.name.unwrap_or_else(|| current.name.clone());
    validate_app_name(&record.name)?;
    if let Some(clash) = store.find_application_by_name(&record.name).await?
        && clash.id != record.id
    {
        return Err(DeployError::AlreadyExists(record.name));
    }
    record.hostname = update.hostname.unwrap_or_else(|| current.hostname.clone());
    record.aliases = update.aliases.unwrap_or_else(|| current.aliases.clone());
    record.route_rules = update
        .route_rules
        .unwrap_or_else(|| current.route_rules.clone());
    validate_routing(store, &record).await?;
    store.insert_application(&record).await?;
    Ok(PendingDeploy {
        record,
        work: DeployWork::Settled,
    })
}

impl PendingDeploy {
    pub fn native_intent(&self) -> Option<bool> {
        match self.work {
            DeployWork::Native { running } => Some(running),
            _ => None,
        }
    }
}

async fn prepare_native_update(
    store: &impl StateStore,
    current: ApplicationRecord,
    update: ApplicationUpdate,
) -> Result<PendingDeploy, DeployError> {
    settle_publication(update.publication, Some(current.publication))?;
    if update.image.is_some()
        || update.compose.is_some()
        || update.development.is_some()
        || update.web_service.is_some()
        || update.web_port.is_some()
        || update.network_policy.is_some()
    {
        return Err(DeployError::InvalidNative(
            "native updates accept command, working_dir, limits and loopback port through runtime"
                .into(),
        ));
    }
    if !matches!(update.runtime, None | Some(Runtime::Native(_))) {
        return Err(DeployError::InvalidNative(
            "Application Runtime cannot be changed".into(),
        ));
    }
    let mut record = current.clone();
    record.name = update.name.unwrap_or_else(|| current.name.clone());
    validate_app_name(&record.name)?;
    if let Some(clash) = store.find_application_by_name(&record.name).await?
        && clash.id != record.id
    {
        return Err(DeployError::AlreadyExists(record.name));
    }
    record.hostname = update.hostname.unwrap_or_else(|| current.hostname.clone());
    record.aliases = update.aliases.unwrap_or_else(|| current.aliases.clone());
    record.route_rules = update
        .route_rules
        .unwrap_or_else(|| current.route_rules.clone());
    record.runtime = update.runtime.unwrap_or_else(|| current.runtime.clone());
    let Runtime::Native(definition) = &mut record.runtime else {
        unreachable!()
    };
    if record.git.is_none() && (definition.worker.is_some() || !definition.build.is_empty()) {
        return Err(DeployError::InvalidNative(
            "native build commands and Workers require a Git source".into(),
        ));
    }
    crate::native::lifecycle::validate_definition(&record.id, definition, record.publication)
        .map_err(|e| DeployError::InvalidNative(e.to_string()))?;
    if record.git.is_some() {
        crate::native::lifecycle::refuse_git_replicas(definition)
            .map_err(|e| DeployError::InvalidNative(e.to_string()))?;
    }
    crate::native::lifecycle::validate_port(store, &record.id, definition.port).await?;
    record.web_target_port = definition.port;
    if record.publication == Publication::Unpublished {
        refuse_routing_for_unpublished(
            Some(&record.hostname),
            Some(&record.aliases),
            None,
            definition.port,
        )?;
    }
    validate_routing(store, &record).await?;
    let changed = record.runtime != current.runtime;
    // Retry submits the saved definition again. A failed native Application
    // must redeploy even when no field changed, just like a failed container
    // Application does.
    let redeploy = changed || current.status == STATUS_FAILED;
    let running = current.status != STATUS_STOPPED;
    if redeploy {
        record.status = STATUS_PENDING.into();
        record.last_error = None;
    }
    store.insert_application(&record).await?;
    Ok(PendingDeploy {
        record,
        work: if redeploy {
            DeployWork::Native { running }
        } else {
            DeployWork::Settled
        },
    })
}

/// Writes the `pending` row for an image deploy. Nothing has reached Docker
/// yet; `finish_deploy` is what does the pulling. `web_port` is the port the
/// container listens on; without it, the Hostname reaches port 80.
pub async fn prepare_deploy_from_image(
    store: &impl StateStore,
    name: &str,
    image: &str,
    web_port: Option<u16>,
    options: DeployOptions,
) -> Result<PendingDeploy, DeployError> {
    validate_app_name(name)?;

    if image.is_empty() {
        return Err(DeployError::MissingImage);
    }
    validate_image_web_port(web_port)?;
    if options.publication == Some(Publication::Unpublished) {
        refuse_routing_for_unpublished(None, None, None, web_port)?;
    }

    if !store.is_initialized().await? {
        return Err(DeployError::NotInitialized);
    }

    let mut record =
        pending_record(store, name, image.to_string(), SOURCE_IMAGE, None, &options).await?;
    record.web_port = web_port;
    PendingDeploy::save(store, record, DeployWork::Pull).await
}

fn validate_image_web_port(web_port: Option<u16>) -> Result<(), DeployError> {
    if web_port == Some(0) {
        return Err(DeployError::Source(crate::source::SourceError::Invalid(
            "web port must be nonzero".into(),
        )));
    }
    Ok(())
}

/// Checks a Compose definition and resolves where its Hostname points. The
/// resolved target is what gets recorded, so the route never has to guess
/// again: what the console shows is what the proxy uses. An unpublished
/// Application has no Web Target to resolve; its image is the first
/// service's, so the listing still says what it runs. `variables` are the
/// Application's, when it already exists; a new one has none yet.
fn check_compose(
    compose: &str,
    web_service: Option<&str>,
    web_port: Option<u16>,
    publication: Publication,
    variables: &[(String, String)],
) -> Result<ComposeSpec, DeployError> {
    if compose.trim().is_empty() {
        return Err(DeployError::MissingCompose);
    }
    // The Operator may still be about to set the Variables the file names,
    // so a requirement is not raised here; `project_for` raises it before
    // anything runs (ADR-0030).
    let definition = ComposeDefinition::parse_with(compose, variables, Resolution::Check)?;
    // A form sends the field it shows, empty or not. Empty means "the
    // default", the same as leaving it out.
    let web_service = web_service.map(str::trim).filter(|s| !s.is_empty());
    if publication == Publication::Unpublished {
        refuse_routing_for_unpublished(None, None, web_service, web_port)?;
        return Ok(ComposeSpec {
            compose: compose.to_string(),
            image: definition
                .services
                .first()
                .map(|s| s.image.clone())
                .unwrap_or_default(),
            web_service: None,
            web_port: None,
        });
    }
    let target = definition.web_target(web_service, web_port)?;
    let image = definition
        .service(&target.service)
        .map(|s| s.image.clone())
        .unwrap_or_default();
    Ok(ComposeSpec {
        compose: compose.to_string(),
        image,
        web_service: Some(target.service),
        web_port: Some(target.port),
    })
}

/// Writes the `pending` row for a Compose deploy. The definition is checked
/// here, before anything is recorded, so a file the Platform will not run is
/// refused with the reason and nothing to clean up.
pub async fn prepare_deploy_from_compose(
    store: &impl StateStore,
    name: &str,
    compose: &str,
    web_service: Option<&str>,
    web_port: Option<u16>,
    options: DeployOptions,
) -> Result<PendingDeploy, DeployError> {
    validate_app_name(name)?;

    let publication = publication_for(store, name, &options).await?;
    let variables = variables_for(store, name).await?;
    let spec = check_compose(compose, web_service, web_port, publication, &variables)?;

    if !store.is_initialized().await? {
        return Err(DeployError::NotInitialized);
    }

    let record = pending_record(
        store,
        name,
        spec.image.clone(),
        SOURCE_COMPOSE,
        Some(spec),
        &options,
    )
    .await?;
    PendingDeploy::save(store, record, DeployWork::ComposeUp).await
}

/// The Variables a deploy under `name` can already count on: the existing
/// Application's, when the name is taken, and none for a new one.
async fn variables_for(
    store: &impl StateStore,
    name: &str,
) -> Result<Vec<(String, String)>, DeployError> {
    match store.find_application_by_name(name).await? {
        Some(existing) => Ok(store.get_all_env(&existing.id).await?),
        None => Ok(Vec::new()),
    }
}

/// Records a development Application as generated Compose plus explicit form
/// metadata. This path is the only one that attaches that metadata.
pub async fn prepare_deploy_from_development(
    store: &impl StateStore,
    name: &str,
    development: DevelopmentApplication,
    options: DeployOptions,
) -> Result<PendingDeploy, DeployError> {
    validate_app_name(name)?;
    validate_development(&development)?;
    let compose = development_compose(&development);
    // A development Application is a Web Target by construction, so an
    // unpublished one is refused here for naming a Web Target.
    let publication = publication_for(store, name, &options).await?;
    let spec = check_compose(
        &compose,
        Some("web"),
        Some(development.web_port),
        publication,
        &[],
    )?;
    if spec.image != development.tag {
        return Err(DeployError::InvalidDevelopment(
            "the image tag does not match its generated Compose definition".into(),
        ));
    }
    if !store.is_initialized().await? {
        return Err(DeployError::NotInitialized);
    }
    let mut record = pending_record(
        store,
        name,
        spec.image.clone(),
        SOURCE_COMPOSE,
        Some(spec),
        &options,
    )
    .await?;
    record.development = Some(development);
    PendingDeploy::save(store, record, DeployWork::ComposeUp).await
}

/// The Compose project name doubles as the container prefix, so `docker ps`
/// reads `sf-app-<id>-<service>` for every service of the Application.
pub fn project_name_for(app_id: &str) -> String {
    container_name_for(app_id)
}

/// Where a Compose Application keeps its file and its data.
pub fn project_dir_for(app_id: &str) -> std::path::PathBuf {
    crate::paths::platform_config_dir()
        .join("apps")
        .join(app_id)
}

/// Renders the project the runtime runs for a Compose Application, with the
/// Application's Variables resolved into the file (ADR-0030). This is the
/// point where a `${VAR:?}` requirement is enforced: nothing reaches Docker
/// with a required Variable missing.
pub async fn project_for(
    store: &impl StateStore,
    record: &ApplicationRecord,
) -> Result<ComposeProject, DeployError> {
    render_project(store, record, None::<(&dyn DockerRuntime, &WorkloadChange)>).await
}

async fn render_project(
    store: &impl StateStore,
    record: &ApplicationRecord,
    runtime: Option<(&(impl DockerRuntime + ?Sized), &WorkloadChange)>,
) -> Result<ComposeProject, DeployError> {
    let compose = record
        .compose
        .as_deref()
        .ok_or(DeployError::MissingCompose)?;
    let mut env = store.get_all_env(&record.id).await?;
    let user_variables = env.len();
    let project = project_name_for(&record.id);
    let web_port = record
        .web_target_port
        .filter(|_| record.publication == Publication::Web);
    let mut published = if web_port.is_some() {
        None
    } else {
        crate::postgres::native_publication(store, &record.id).await?
    };
    let mut overrides = record
        .development
        .as_ref()
        .map(|_| {
            compose_app::RenderOverrides::service_hostname(
                "web",
                technical_label(&record.name, &record.id),
            )
        })
        .unwrap_or_default();
    overrides.git_nonroot = record.git.is_some();
    overrides.egress = crate::postgres::backup_egress(store, &record.id).await?;
    overrides.network_plan = Some(crate::connectivity::plan(
        record,
        &store.list_applications().await?,
    ));
    if let Some((docker, _)) = runtime
        && overrides.uses_default_network(web_port.is_some() || published.is_some())
    {
        overrides.proxy_ip = Some(proxy_ip(docker, AppNetwork::Compose(&project), &mut env).await?);
    }
    let definition = ComposeDefinition::parse_with(compose, &env, Resolution::Run)?;
    crate::connectivity::validate_definition(&record.network_policy, &definition)
        .map_err(DeployError::Connectivity)?;
    if let Some(host_port) = web_port {
        published = Some(compose_app::PublishedTarget {
            target: definition.web_target(record.web_service.as_deref(), record.web_port)?,
            host_port,
        });
    }
    if let Some((docker, change)) = runtime
        && !overrides.git_nonroot
    {
        let pull_missing = !matches!(change, WorkloadChange::Pinned);
        for image in definition.images() {
            if docker.image_nonroot(image, pull_missing).await? {
                overrides.nonroot_images.insert(image.into());
            }
        }
    }
    Ok(definition.render_with_overrides(
        &project,
        &project_dir_for(&record.id),
        &identity_labels(&record.id, &record.name),
        &env[..user_variables],
        record.variable_delivery,
        published.as_ref(),
        &overrides,
    ))
}

/// Carries out the Docker half of a deploy and records how it went.
pub async fn finish_deploy(
    store: &impl StateStore,
    docker: &(impl DockerRuntime + ?Sized),
    routes: &(impl RouteStore + ?Sized),
    pending: PendingDeploy,
) -> Result<ApplicationRecord, DeployError> {
    finish_deploy_reporting(store, docker, routes, pending)
        .await
        .map(|(record, _)| record)
}

/// `finish_deploy`, answering also with the image id each pull of an
/// existing image went from and to, for the event of the task that ran it.
pub async fn finish_deploy_reporting(
    store: &impl StateStore,
    docker: &(impl DockerRuntime + ?Sized),
    routes: &(impl RouteStore + ?Sized),
    pending: PendingDeploy,
) -> Result<(ApplicationRecord, Vec<crate::audit::Change>), DeployError> {
    let PendingDeploy { record, work } = pending;

    if matches!(work, DeployWork::NetworksOnly) {
        reconcile_private_connections(store, docker).await?;
    }
    let current = get_application(store, &record.id).await?;
    if matches!(work, DeployWork::Settled | DeployWork::NetworksOnly) {
        if current.status == STATUS_RUNNING {
            routes.publish(&current);
        } else if current.status != STATUS_PENDING {
            routes.withdraw(&current.id);
        }
        return Ok((current, Vec::new()));
    }

    let previous = RunningWorkload::inspect(store, docker, routes, &record).await;
    Box::pin(run_deploy(store, docker, routes, record, work, previous)).await
}

async fn run_deploy(
    store: &impl StateStore,
    docker: &(impl DockerRuntime + ?Sized),
    routes: &(impl RouteStore + ?Sized),
    record: ApplicationRecord,
    work: DeployWork,
    previous: Option<RunningWorkload>,
) -> Result<(ApplicationRecord, Vec<crate::audit::Change>), DeployError> {
    let mut deployment = crate::deployments::begin(store, &record).await?;
    let mut changes = Vec::new();
    let result = async {
        reconcile_private_connections(store, docker).await?;
        ensure_application_networks(store, docker, &record).await?;
        let change = match &work {
            DeployWork::Pull => {
                docker.pull_image(&record.image).await?;
                WorkloadChange::Up
            }
            DeployWork::Build { path } => {
                docker.build_image(path, &record.image).await?;
                WorkloadChange::Up
            }
            DeployWork::Recreate { pull: true } => {
                changes = pull_images(docker, std::slice::from_ref(&record.image)).await?;
                WorkloadChange::Up
            }
            DeployWork::Recreate { pull: false } | DeployWork::ComposeUp => WorkloadChange::Up,
            DeployWork::PullComposeUp => {
                changes = pull_images(docker, &registry_images(&record)).await?;
                WorkloadChange::Up
            }
            DeployWork::RecoverCompose => WorkloadChange::Pinned,
            DeployWork::Native { .. } => return Err(DeployError::NativeUnavailable),
            DeployWork::Settled | DeployWork::NetworksOnly => unreachable!(),
        };
        apply_workload(store, docker, &record, change).await?;
        crate::deployments::complete(store, docker, &mut deployment).await
    }
    .await;

    if let Err(error) = result {
        crate::deployments::failed(store, &mut deployment, &error).await;
        Box::pin(record_failure(
            store,
            docker,
            routes,
            &record,
            previous,
            deployment.error,
        ))
        .await;
        return Err(error);
    }
    let current = store
        .set_application_outcome(&record.id, STATUS_RUNNING, None)
        .await?;
    set_serving_status(store, &record.id, STATUS_RUNNING).await?;
    routes.publish(&current);
    Ok((current, changes))
}

/// Reuses an immutable snapshot. The caller verified every local image first.
pub(crate) async fn restore_snapshot(
    store: &impl StateStore,
    docker: &(impl DockerRuntime + ?Sized),
    routes: &(impl RouteStore + ?Sized),
    mut snapshot: ApplicationRecord,
) -> Result<(), DeployError> {
    validate_routing(store, &snapshot).await?;
    validate_connectivity(store, &snapshot).await?;
    if snapshot.compose.is_some() {
        project_for(store, &snapshot).await?;
    }
    if snapshot.status == STATUS_STOPPED {
        let current = get_application(store, &snapshot.id).await?;
        if current.compose.is_some() {
            docker
                .compose_down(&project_for(store, &current).await?)
                .await?;
        } else if docker
            .container_state(&container_name_for(&current.id))
            .await?
            .is_some()
        {
            docker
                .remove_container(&container_name_for(&current.id))
                .await?;
        }
        snapshot.last_error = None;
        store.insert_application(&snapshot).await?;
        clear_serving(store, &snapshot.id).await?;
        routes.withdraw(&snapshot.id);
        return Ok(());
    }
    snapshot.status = STATUS_PENDING.into();
    snapshot.last_error = None;
    let work = if snapshot.compose.is_some() {
        DeployWork::RecoverCompose
    } else {
        DeployWork::Recreate { pull: false }
    };
    let pending = PendingDeploy::save(store, snapshot, work).await?;
    finish_deploy(store, docker, routes, pending)
        .await
        .map(drop)
}

/// Gives an Application deployed before the Platform served HTTP itself a Host
/// port for its Web Target, and recreates its workload so Docker publishes it.
///
/// A container cannot start publishing a port it was created without, so this
/// is a recreate — of the workload only. Volumes, the Application's data and
/// everything on record survive it, which is the whole difference between
/// this and asking the Operator to deploy again.
async fn give_web_target_port(
    store: &impl StateStore,
    docker: &(impl DockerRuntime + ?Sized),
    app: &mut ApplicationRecord,
) -> Result<u16, DeployError> {
    let port = allocate_web_target_port(store).await?;
    // On a copy until it works: a port on the record that nothing answers on
    // would route every Consumer at a closed socket, which is worse than the
    // 503 they get from a record with no port at all.
    let mut published = app.clone();
    published.web_target_port = Some(port);

    apply_workload(store, docker, &published, WorkloadChange::Up).await?;

    store.insert_application(&published).await?;
    set_serving_status(store, &published.id, STATUS_RUNNING).await?;
    *app = published;
    Ok(port)
}

/// Brings Docker and the route table back in line with what is on record at
/// boot.
///
/// A row left `pending` by a process that died mid-deploy is indistinguishable
/// from one still being pulled, so settle them: whatever Docker is actually
/// running is `running`, and the rest are `failed` — on record, with a reason,
/// and one click from being deployed again.
///
/// Every Application that ends up running then has its route published. The
/// table is built from what is on record and lives only in memory, so this is
/// also the only thing that puts it there after a restart.
pub async fn reconcile(
    store: &impl StateStore,
    docker: &(impl DockerRuntime + ?Sized),
    routes: &(impl RouteStore + ?Sized),
) -> Result<(), DeployError> {
    crate::deployments::recover(store).await?;
    // An executor that cannot be reached observes nothing. Settling a deploy
    // against that silence would report every Application as failed because
    // Docker is down, so an interrupted deploy stays pending and stays visible.
    let executor_available = docker.ping().await.is_ok();
    if !executor_available {
        tracing::warn!(
            "Application execution is unavailable, so interrupted deploys stay pending; \
             saved configuration is untouched"
        );
    }

    // A deploy still waiting in the task queue was never started, so there is
    // nothing to settle: the scheduler carries it out after this.
    let queued = crate::tasks::queued_application_ids(store).await?;
    if executor_available {
        reconcile_private_connections(store, docker).await?;
    }
    for mut app in store.list_applications().await? {
        if matches!(app.runtime, Runtime::Native(_)) {
            continue;
        }
        if app.runtime.is_external() {
            if app.status == STATUS_RUNNING {
                routes.publish(&app);
            } else {
                routes.withdraw(&app.id);
            }
            continue;
        }
        if app.status == STATUS_PENDING && executor_available && !queued.contains(&app.id) {
            let states = service_states(docker, &app).await;
            let running = !states.is_empty() && states.iter().all(|s| s.state == "running");

            if running {
                app.status = STATUS_RUNNING.into();
                app.last_error = None;
            } else {
                tracing::warn!("Application {} was left mid-deploy by a restart", app.name);
                app.status = STATUS_FAILED.into();
                app.last_error = Some(ErrorReport::plain(
                    "deploy was interrupted by a platform restart",
                ));
            }

            store.insert_application(&app).await?;
            set_serving_status(store, &app.id, &app.status).await?;
        }

        // An unpublished Application never gets a Host port: nothing routes
        // to it (ADR-0028).
        if app.status == STATUS_RUNNING
            && app.publication == Publication::Web
            && app.web_target_port.is_none()
            && executor_available
        {
            match give_web_target_port(store, docker, &mut app).await {
                Ok(port) => tracing::info!(
                    "Application {} answers on Host port {port} now; its workload was recreated \
                     to publish it",
                    app.name
                ),
                Err(e) => tracing::warn!(
                    "Application {} has no reachable Web Target yet, so it answers 503: {}",
                    app.name,
                    ErrorReport::new(&e)
                ),
            }
        }

        if app.status == STATUS_RUNNING {
            routes.publish(&app);
        } else {
            // A stopped or failed Application must not keep a route: its
            // Hostname would answer with a gateway error.
            routes.withdraw(&app.id);
        }
    }

    Ok(())
}

pub async fn deploy_from_image(
    store: &impl StateStore,
    docker: &(impl DockerRuntime + ?Sized),
    routes: &(impl RouteStore + ?Sized),
    name: &str,
    image: &str,
    options: DeployOptions,
) -> Result<ApplicationRecord, DeployError> {
    let pending = prepare_deploy_from_image(store, name, image, None, options).await?;
    finish_deploy(store, docker, routes, pending).await
}

pub async fn list_applications(
    store: &impl StateStore,
) -> Result<Vec<ApplicationRecord>, DeployError> {
    Ok(store.list_applications().await?)
}

pub async fn get_application(
    store: &impl StateStore,
    id: &str,
) -> Result<ApplicationRecord, DeployError> {
    store
        .get_application(id)
        .await?
        .ok_or_else(|| DeployError::NotFound(id.to_string()))
}

/// What the console is allowed to change on an existing Application. `None`
/// means "leave alone", so a form that only touches the image sends only the
/// image.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ApplicationUpdate {
    pub name: Option<String>,
    pub image: Option<String>,
    pub hostname: Option<String>,
    pub aliases: Option<Vec<String>>,
    pub compose: Option<String>,
    /// An empty string means "back to the default", so the console can clear
    /// the field.
    pub web_service: Option<String>,
    pub web_port: Option<u16>,
    /// Explicit development metadata. Omitted values preserve existing
    /// development Applications, while ordinary Compose stays ordinary.
    pub development: Option<DevelopmentApplication>,
    /// Pull each image a registry serves before redeploying, so a moving tag
    /// picks up what the registry has now. A redeploy that pulls is Docker's
    /// business even when nothing else changed.
    pub pull: bool,
    /// A native Runtime is refused; a container one is what the row has.
    pub runtime: Option<Runtime>,
    /// Must match what the row has: Publication is chosen at creation.
    pub publication: Option<Publication>,
    /// May change either way. On a Compose Application the rendered project
    /// changes with it, so Docker is asked.
    pub variable_delivery: Option<VariableDelivery>,
    pub route_rules: Option<Vec<crate::store::RouteRule>>,
    pub network_policy: Option<crate::store::NetworkPolicy>,
}

/// Saves the change and redeploys.
///
/// A rename is only a row update, and so is a change of Hostname or aliases:
/// the container is keyed by id and the route is an entry in a table. Only a
/// new image recreates the container.
pub async fn update_application(
    store: &impl StateStore,
    docker: &(impl DockerRuntime + ?Sized),
    routes: &(impl RouteStore + ?Sized),
    id: &str,
    update: ApplicationUpdate,
) -> Result<ApplicationRecord, DeployError> {
    let pending = prepare_update(store, id, update).await?;
    finish_deploy(store, docker, routes, pending).await
}

/// Saves the change and writes the row back as `pending`; the redeploy itself
/// is `finish_deploy`.
pub async fn prepare_update(
    store: &impl StateStore,
    id: &str,
    update: ApplicationUpdate,
) -> Result<PendingDeploy, DeployError> {
    if !store.is_initialized().await? {
        return Err(DeployError::NotInitialized);
    }

    let current = get_application(store, id).await?;
    if crate::postgres::metadata(store, id).await?.is_some() {
        return Err(DeployError::Connectivity(
            crate::connectivity::ConnectivityError(
                "Use the managed PostgreSQL controls to preserve its version, credentials and data"
                    .into(),
            ),
        ));
    }

    if matches!(current.runtime, Runtime::Native(_)) {
        return prepare_native_update(store, current, update).await;
    }
    if current.runtime.is_external() {
        return prepare_external_update(store, current, update).await;
    }
    if matches!(
        update.runtime,
        Some(Runtime::Native(_) | Runtime::External(_))
    ) {
        return Err(DeployError::InvalidNative(
            "Application Runtime cannot be changed".into(),
        ));
    }
    // Same value or unsaid: a no-op. The other kind: refused (ADR-0028).
    settle_publication(update.publication, Some(current.publication))?;
    if current.publication == Publication::Unpublished {
        refuse_routing_for_unpublished(
            update.hostname.as_deref(),
            update.aliases.as_deref(),
            update.web_service.as_deref(),
            update.web_port,
        )?;
    }
    let development = update
        .development
        .clone()
        .or_else(|| current.development.clone());
    if let Some(settings) = &development {
        validate_development(settings)?;
        if update.image.is_some()
            || update.compose.is_some()
            || update.web_service.is_some()
            || update.web_port.is_some()
        {
            return Err(DeployError::InvalidDevelopment(
                "development settings include the image and web target; do not send image, Compose, web service, or web port separately".into(),
            ));
        }
    }
    let (web_service, web_port) = match &development {
        Some(settings) => (Some("web".into()), Some(settings.web_port)),
        None => (
            match update.web_service.clone() {
                Some(s) if s.trim().is_empty() => None,
                Some(s) => Some(s),
                None => current.web_service.clone(),
            },
            update.web_port.or(current.web_port),
        ),
    };
    let mut record = ApplicationRecord {
        name: update.name.clone().unwrap_or_else(|| current.name.clone()),
        image: update
            .image
            .clone()
            .unwrap_or_else(|| current.image.clone()),
        hostname: update
            .hostname
            .clone()
            .unwrap_or_else(|| current.hostname.clone()),
        aliases: update
            .aliases
            .clone()
            .unwrap_or_else(|| current.aliases.clone()),
        compose: development
            .as_ref()
            .map(development_compose)
            .or_else(|| update.compose.clone().or_else(|| current.compose.clone())),
        web_service,
        web_port,
        development,
        status: STATUS_PENDING.into(),
        last_error: None,
        variable_delivery: update
            .variable_delivery
            .unwrap_or(current.variable_delivery),
        route_rules: update
            .route_rules
            .clone()
            .unwrap_or_else(|| current.route_rules.clone()),
        network_policy: update
            .network_policy
            .clone()
            .unwrap_or_else(|| current.network_policy.clone()),
        ..current.clone()
    };

    // A Compose Application shows the image behind its Hostname; the file is
    // what the Operator edits.
    if current.compose.is_some() {
        let variables = store.get_all_env(&current.id).await?;
        let spec = check_compose(
            record.compose.as_deref().unwrap_or_default(),
            record.web_service.as_deref(),
            record.web_port,
            current.publication,
            &variables,
        )?;
        record.image = spec.image;
        record.web_service = spec.web_service;
        record.web_port = spec.web_port;
    } else {
        validate_image_web_port(record.web_port)?;
    }

    if record.name != current.name {
        validate_app_name(&record.name)?;
        if let Some(clash) = store.find_application_by_name(&record.name).await?
            && clash.id != current.id
        {
            return Err(DeployError::AlreadyExists(record.name.clone()));
        }
    }

    validate_routing(store, &record).await?;
    validate_connectivity(store, &record).await?;

    let image_changed = record.image != current.image;
    let file_changed = record.compose != current.compose;
    let delivery_changed = record.variable_delivery != current.variable_delivery;
    let port_changed = record.web_port != current.web_port;
    let network_changed = record.network_policy != current.network_policy;
    if network_changed && current.compose.is_none() {
        return Err(DeployError::Connectivity(
            crate::connectivity::ConnectivityError(
                "network policy changes require a Compose Application".into(),
            ),
        ));
    }
    let pull = update.pull && !registry_images(&record).is_empty();

    // Only the image is Docker's business. A rename, a new Hostname, an
    // added alias and a new web target are all a route rewrite, which costs
    // no downtime. How Variables reach a project is part of the rendered
    // file, so that change is Docker's too. A single container publishes its
    // web port on the Host, so a new one means a new container. A failed
    // Application is redeployed whatever changed: that is what Retry is for.
    let needs_docker = pull
        || deploy_failed(&current)
        || network_changed
        || if current.compose.is_some() {
            file_changed
                || delivery_changed
                || (record.development.is_some() && record.name != current.name)
        } else {
            image_changed || port_changed
        };
    if !needs_docker || (current.status == STATUS_STOPPED && current.compose.is_some()) {
        record.status = current.status.clone();
        record.last_error = current.last_error.clone();
        store.insert_application(&record).await?;
        return Ok(PendingDeploy {
            record,
            work: if update.network_policy.is_some() {
                DeployWork::NetworksOnly
            } else {
                DeployWork::Settled
            },
        });
    }

    let work = if current.compose.is_some() {
        if pull {
            DeployWork::PullComposeUp
        } else {
            DeployWork::ComposeUp
        }
    } else {
        DeployWork::Recreate {
            pull: pull || (image_changed && current.source == SOURCE_IMAGE),
        }
    };
    PendingDeploy::save(store, record, work).await
}

/// Saves new aliases or path rules and nothing else. What runs is untouched,
/// so nothing is built, pulled or restarted, whatever the Application is
/// made from: the deploy is settled, and finishing it rewrites the routes.
pub async fn prepare_routes(
    store: &impl StateStore,
    id: &str,
    aliases: Option<Vec<String>>,
    route_rules: Option<Vec<crate::store::RouteRule>>,
    rewrite_host: Option<Option<bool>>,
    redirects: Option<Vec<crate::store::RedirectRule>>,
) -> Result<PendingDeploy, DeployError> {
    if !store.is_initialized().await? {
        return Err(DeployError::NotInitialized);
    }
    let mut record = get_application(store, id).await?;
    if record.publication == Publication::Unpublished {
        refuse_routing_for_unpublished(None, aliases.as_deref(), None, None)?;
    }
    if let Some(aliases) = aliases {
        record.aliases = aliases;
    }
    if let Some(rules) = route_rules {
        record.route_rules = rules;
    }
    if let Some(redirects) = redirects {
        record.redirects = redirects;
    }
    if let Some(rewrite_host) = rewrite_host {
        record.rewrite_host = rewrite_host;
    }
    validate_routing(store, &record).await?;
    store.insert_application(&record).await?;
    Ok(PendingDeploy {
        record,
        work: DeployWork::Settled,
    })
}

/// Writes the `pending` row for a build-from-source deploy. The path rides
/// along in the work: it is the caller's, not something the record keeps.
pub async fn prepare_deploy_from_path(
    store: &impl StateStore,
    name: &str,
    path: &str,
    options: DeployOptions,
) -> Result<PendingDeploy, DeployError> {
    validate_app_name(name)?;

    if path.is_empty() {
        return Err(DeployError::MissingPath);
    }

    if !store.is_initialized().await? {
        return Err(DeployError::NotInitialized);
    }

    // Preserve legacy build tags on redeploy. New tags use immutable identity
    // so human names and later renames cannot collide in Docker's registry.
    let image_tag = store
        .find_application_by_name(name)
        .await?
        .filter(|app| app.source == SOURCE_PATH)
        .map(|app| app.image)
        .unwrap_or_default();
    let mut record = pending_record(store, name, image_tag, SOURCE_PATH, None, &options).await?;
    if record.image.is_empty() {
        record.image = format!("self-host-{}:latest", record.id);
    }
    PendingDeploy::save(
        store,
        record,
        DeployWork::Build {
            path: path.to_string(),
        },
    )
    .await
}

pub async fn deploy_from_path(
    store: &impl StateStore,
    docker: &(impl DockerRuntime + ?Sized),
    routes: &(impl RouteStore + ?Sized),
    name: &str,
    path: &str,
    options: DeployOptions,
) -> Result<ApplicationRecord, DeployError> {
    let pending = prepare_deploy_from_path(store, name, path, options).await?;
    finish_deploy(store, docker, routes, pending).await
}

pub fn container_name_for(app_id: &str) -> String {
    format!("{APP_PREFIX}{app_id}")
}

/// Platform Infra containers are named after the role they play for the
/// Platform, not after the product that fills it.
pub fn system_container_name(role: &str) -> String {
    format!("{SYSTEM_PREFIX}{role}")
}

#[derive(Debug)]
pub enum RemoveError {
    ConnectionsExist,
    ManagedDatabase,
    NotInitialized,
    NotFound(String),
    Docker(DockerError),
    Store(StoreError),
}

impl std::fmt::Display for RemoveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RemoveError::ManagedDatabase => write!(
                f,
                "remove PostgreSQL through its database controls and choose whether to keep its data"
            ),
            RemoveError::ConnectionsExist => write!(
                f,
                "remove private connection grants before removing the Application"
            ),
            RemoveError::NotInitialized => {
                write!(f, "platform is not initialized; run 'self-host init' first")
            }
            RemoveError::NotFound(name) => write!(f, "Application '{name}' not found"),
            RemoveError::Docker(_) => write!(f, "failed to remove the Application container"),
            RemoveError::Store(_) => write!(f, "failed to delete the Application record"),
        }
    }
}

impl std::error::Error for RemoveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            RemoveError::Docker(e) => Some(e),
            RemoveError::Store(e) => Some(e),
            _ => None,
        }
    }
}

impl From<DockerError> for RemoveError {
    fn from(e: DockerError) -> Self {
        RemoveError::Docker(e)
    }
}

impl From<StoreError> for RemoveError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::NotFound(name) => RemoveError::NotFound(name),
            other => RemoveError::Store(other),
        }
    }
}

pub async fn require_removable(
    store: &impl StateStore,
    app: &ApplicationRecord,
) -> Result<(), RemoveError> {
    if crate::postgres::metadata(store, &app.id).await?.is_some() {
        return Err(RemoveError::ManagedDatabase);
    }
    let applications = store.list_applications().await?;
    let grants = |record: &ApplicationRecord| match &record.network_policy {
        crate::store::NetworkPolicy::Private { consumers } => consumers.clone(),
        _ => Vec::new(),
    };
    if crate::postgres::active_reference(store, &app.id).await?
        || !grants(app).is_empty()
        || applications
            .iter()
            .any(|other| grants(other).contains(&app.id))
    {
        return Err(RemoveError::ConnectionsExist);
    }
    Ok(())
}

/// Takes the Application down and forgets it. With `delete_data`, what it
/// stored goes too: its named volumes, its project directory and the data
/// under it, its deployment history, and the images it built or pulled that
/// no other Application uses. Without it, all of that stays, as before.
pub async fn remove_application(
    store: &impl StateStore,
    docker: &(impl DockerRuntime + ?Sized),
    routes: &(impl RouteStore + ?Sized),
    name: &str,
    delete_data: bool,
) -> Result<(), RemoveError> {
    if !store.is_initialized().await? {
        return Err(RemoveError::NotInitialized);
    }

    let app = store
        .find_application_by_name(name)
        .await?
        .ok_or_else(|| RemoveError::NotFound(name.to_string()))?;

    require_removable(store, &app).await?;

    if app.runtime.is_external() {
        routes.withdraw(&app.id);
        store.delete_application(&app.id).await?;
        if delete_data {
            crate::deployments::forget(store, &app.id).await?;
        }
        return Ok(());
    }

    // The project is rendered before the row goes, because rendering reads
    // the row's environment.
    let project = if app.compose.is_some() {
        project_for(store, &app).await.ok()
    } else {
        None
    };

    // Read before the row and the history go: they are how the images are known.
    let images = if delete_data {
        images_only_for(store, docker, &app).await?
    } else {
        Vec::new()
    };

    // The route goes first: a Hostname still answering for an Application that
    // is on its way out is worse than one that stops a moment early.
    routes.withdraw(&app.id);

    // Deleting the data must not half happen: if its containers and volumes
    // do not go, the Application and its project stay, so removing it again
    // can finish the job.
    if delete_data && let Some(project) = &project {
        docker.compose_down_with_volumes(project).await?;
    }

    store.delete_application(&app.id).await?;
    clear_serving(store, &app.id).await?;

    match project {
        // Without `delete_data`, containers go and named volumes and the data
        // directory stay: removing an Application is not, by itself,
        // permission to delete what it wrote.
        Some(_) if delete_data => {}
        Some(project) => {
            let _ = docker.compose_down(&project).await;
        }
        None => {
            let _ = docker.remove_container(&container_name_for(&app.id)).await;
        }
    }

    if delete_data {
        let directory = project_dir_for(&app.id);
        if let Err(error) = std::fs::remove_dir_all(&directory)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("could not delete {}: {error}", directory.display());
        }
        crate::deployments::forget(store, &app.id).await?;
        // Best effort: an image another container still uses stays.
        for image in &images {
            let _ = docker.remove_image(image).await;
        }
        let _ = docker
            .remove_image_repository(&crate::source::image_repository(&app.id))
            .await;
    }

    Ok(())
}

/// Every image an Application runs now: its image, or each service's.
pub(crate) fn images_of(app: &ApplicationRecord) -> Vec<String> {
    match app
        .compose
        .as_deref()
        .and_then(|compose| ComposeDefinition::parse(compose).ok())
    {
        Some(definition) => definition
            .services
            .into_iter()
            .map(|service| service.image)
            .collect(),
        None if app.image.is_empty() => Vec::new(),
        None => vec![app.image.clone()],
    }
}

/// The images this Application ran, now or in a deployment it kept, that no
/// other Application runs or keeps to roll back to. A custom image is the
/// custom image's to remove.
async fn images_only_for(
    store: &impl StateStore,
    docker: &(impl DockerRuntime + ?Sized),
    app: &ApplicationRecord,
) -> Result<Vec<String>, RemoveError> {
    let mut others: std::collections::BTreeSet<String> = store
        .list_applications()
        .await?
        .iter()
        .filter(|other| other.id != app.id)
        .flat_map(images_of)
        .collect();
    for deployment in crate::deployments::all(store).await? {
        if deployment.application_id != app.id {
            others.extend(deployment.images.into_values());
        }
    }
    // An image is known by a tag or by its immutable id, and a deployment
    // records the id, so what is protected under one name is under the other.
    let references = docker.image_references().await?;
    for (reference, id, _) in &references {
        if reference.starts_with("sf-img-") || others.contains(reference) {
            others.insert(id.clone());
        }
    }
    let id_of = |image: &str| {
        references
            .iter()
            .find(|(reference, _, _)| reference == image)
            .map(|(_, id, _)| id.clone())
    };
    let mut images: std::collections::BTreeSet<String> = images_of(app).into_iter().collect();
    for deployment in crate::deployments::history(store, &app.id).await? {
        images.extend(deployment.images.into_values());
    }
    Ok(images
        .into_iter()
        .filter(|image| {
            !image.starts_with("sf-img-")
                && !others.contains(image)
                && id_of(image).is_none_or(|id| !others.contains(&id))
        })
        .collect())
}

// ── Lifecycle ──────────────────────────────────────────────────

/// Stops the Application's containers and takes its route down. The row says
/// `stopped`, so a Platform restart leaves it that way.
pub async fn stop_application(
    store: &impl StateStore,
    docker: &(impl DockerRuntime + ?Sized),
    routes: &(impl RouteStore + ?Sized),
    id: &str,
) -> Result<ApplicationRecord, DeployError> {
    let app = get_application(store, id).await?;

    routes.withdraw(&app.id);
    if app.runtime.is_external() {
        return Ok(store
            .set_application_outcome(id, STATUS_STOPPED, None)
            .await?);
    }
    if app.compose.is_some() {
        match project_for(store, &app).await {
            Ok(project) => docker.compose_stop(&project).await?,
            // Stopping needs no Variables. A definition that no longer
            // renders, say a required Variable is unset, can still have
            // containers from an earlier deploy, so stop them by label.
            Err(_) => {
                for name in docker.application_containers(&app.id).await? {
                    // A first deploy that failed may have created nothing.
                    if docker.container_state(&name).await?.is_some() {
                        docker.stop_container(&name).await?;
                    }
                }
            }
        }
    } else {
        docker.stop_container(&container_name_for(&app.id)).await?;
    }

    let current = store
        .set_application_outcome(id, STATUS_STOPPED, None)
        .await?;
    set_serving_status(store, id, STATUS_STOPPED).await?;
    Ok(current)
}

/// Starts what is already there. A failed Application has nothing to start
/// and is redeployed instead; this is for one the Operator stopped, or one
/// whose containers fell over.
pub async fn start_application(
    store: &impl StateStore,
    docker: &(impl DockerRuntime + ?Sized),
    routes: &(impl RouteStore + ?Sized),
    id: &str,
) -> Result<ApplicationRecord, DeployError> {
    let app = get_application(store, id).await?;
    if app.runtime.is_external() {
        let current = store
            .set_application_outcome(id, STATUS_RUNNING, None)
            .await?;
        routes.publish(&current);
        return Ok(current);
    }
    let previous = RunningWorkload::inspect(store, docker, routes, &app).await;
    let result = async {
        reconcile_private_connections(store, docker).await?;
        if app.compose.is_some()
            || docker
                .container_state(&container_name_for(&app.id))
                .await?
                .is_none()
        {
            apply_workload(store, docker, &app, WorkloadChange::Up).await?;
            Ok(true)
        } else {
            docker.start_container(&container_name_for(&app.id)).await?;
            Ok(false)
        }
    }
    .await;
    let applied = match result {
        Ok(applied) => applied,
        Err(error) => {
            let report = crate::postgres::runtime_report(store, id, ErrorReport::new(&error)).await;
            record_failure(store, docker, routes, &app, previous, Some(report)).await;
            return Err(error);
        }
    };
    let last_error = if !applied && app.status == STATUS_RUNNING {
        app.last_error
    } else {
        None
    };
    let current = store
        .set_application_outcome(id, STATUS_RUNNING, last_error)
        .await?;
    set_serving_status(store, id, STATUS_RUNNING).await?;
    routes.publish(&current);
    Ok(current)
}

/// Restarts the Application. With `pull`, each image a registry serves is
/// pulled first and the containers are recreated from it, so a moving tag
/// such as `:latest` picks up what the registry has now. Answers with the
/// image id each pull went from and to.
///
/// A pull that fails ends the restart before anything is touched: the
/// containers keep running on the images they had.
pub async fn restart_application(
    store: &impl StateStore,
    docker: &(impl DockerRuntime + ?Sized),
    routes: &(impl RouteStore + ?Sized),
    id: &str,
    pull: bool,
) -> Result<(ApplicationRecord, Vec<crate::audit::Change>), DeployError> {
    let app = get_application(store, id).await?;
    if app.runtime.is_external() {
        let current = store
            .set_application_outcome(id, STATUS_RUNNING, None)
            .await?;
        routes.publish(&current);
        return Ok((current, Vec::new()));
    }
    let images = if pull {
        registry_images(&app)
    } else {
        Vec::new()
    };
    let previous = RunningWorkload::inspect(store, docker, routes, &app).await;
    let changes = pull_images(docker, &images).await?;
    let mut deployment = if images.is_empty() {
        None
    } else {
        let deployment = crate::deployments::begin(store, &app).await?;
        store
            .set_application_outcome(id, STATUS_PENDING, None)
            .await?;
        Some(deployment)
    };
    let result = async {
        if images.is_empty() {
            if app.compose.is_some() {
                docker
                    .compose_restart(&project_for(store, &app).await?)
                    .await?;
            } else {
                docker
                    .restart_container(&container_name_for(&app.id))
                    .await?;
            }
        } else {
            apply_workload(store, docker, &app, WorkloadChange::Recreate).await?;
        }
        if let Some(deployment) = &mut deployment {
            crate::deployments::complete(store, docker, deployment).await?;
        }
        Ok(())
    }
    .await;
    if let Err(error) = result {
        let report = if let Some(mut deployment) = deployment {
            crate::deployments::failed(store, &mut deployment, &error).await;
            deployment.error
        } else {
            Some(crate::postgres::runtime_report(store, id, ErrorReport::new(&error)).await)
        };
        record_failure(store, docker, routes, &app, previous, report).await;
        return Err(error);
    }
    let last_error = if deployment.is_none() && app.status == STATUS_RUNNING {
        app.last_error
    } else {
        None
    };
    let current = store
        .set_application_outcome(id, STATUS_RUNNING, last_error)
        .await?;
    set_serving_status(store, id, STATUS_RUNNING).await?;
    routes.publish(&current);
    Ok((current, changes))
}

/// The images a registry serves for this Application, once each. An image
/// built on the Host, from a path, a custom image or a development image,
/// has nowhere to be pulled from.
fn registry_images(app: &ApplicationRecord) -> Vec<String> {
    let images = match app.source.as_str() {
        SOURCE_IMAGE => vec![app.image.clone()],
        SOURCE_COMPOSE => app
            .compose
            .as_deref()
            .and_then(|compose| ComposeDefinition::parse(compose).ok())
            .map(|definition| {
                definition
                    .services
                    .into_iter()
                    .map(|service| service.image)
                    .collect()
            })
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    let mut unique: Vec<String> = Vec::new();
    for image in images {
        if !crate::docker::built_on_host(&image) && !unique.contains(&image) {
            unique.push(image);
        }
    }
    unique
}

/// Pulls each image and says which id it had before and has now, so a pull
/// that changed nothing reads as such.
async fn pull_images(
    docker: &(impl DockerRuntime + ?Sized),
    images: &[String],
) -> Result<Vec<crate::audit::Change>, DeployError> {
    let mut changes = Vec::new();
    for image in images {
        let before = docker.image_id(image).await?;
        docker.pull_image(image).await?;
        let after = docker.image_id(image).await?;
        changes.push(crate::audit::Change {
            setting: image.clone(),
            from: short_image_id(before),
            to: short_image_id(after),
        });
    }
    Ok(changes)
}

/// `sha256:` and the first twelve digits, the way `docker images` prints an
/// id. `none` when the Host did not have the image.
fn short_image_id(id: Option<String>) -> String {
    match id {
        Some(id) => {
            let digits = id.strip_prefix("sha256:").unwrap_or(&id);
            format!("sha256:{}", &digits[..digits.len().min(12)])
        }
        None => "none".into(),
    }
}

// ── State ──────────────────────────────────────────────────────

/// One container or native slot of an Application, as its runtime sees it right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceState {
    pub service: String,
    pub container: String,
    /// Docker's word for it, or `missing` when there is no such container.
    pub state: String,
    pub exit_code: Option<i64>,
    pub restarts: Option<u32>,
    pub health: Option<String>,
    /// 1-based slot index for multi-replica native Applications.
    pub slot: Option<u32>,
    /// Supervised runner PID for native Applications, when running.
    pub pid: Option<u32>,
    /// Seconds the native slot has been running, when running.
    pub uptime_seconds: Option<u64>,
}

/// The containers an Application is made of, as `(service, container)`. A
/// single-container Application has one service, called `app`.
pub fn containers_of(record: &ApplicationRecord) -> Vec<(String, String)> {
    if record.compose.is_none() {
        return vec![("app".to_string(), container_name_for(&record.id))];
    }
    let project = project_name_for(&record.id);
    record
        .compose
        .as_deref()
        .and_then(|c| ComposeDefinition::parse(c).ok())
        .map(|definition| {
            definition
                .services
                .iter()
                .map(|s| {
                    (
                        s.name.clone(),
                        compose_app::container_name(&project, &s.name),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Asks Docker about every container of the Application. A runtime that
/// cannot answer reads as `missing` rather than taking the listing down.
pub async fn service_states(
    docker: &(impl DockerRuntime + ?Sized),
    record: &ApplicationRecord,
) -> Vec<ServiceState> {
    let mut states = Vec::new();
    for (service, container) in containers_of(record) {
        let state = docker.container_state(&container).await.unwrap_or(None);
        states.push(match state {
            Some(s) => ServiceState {
                service,
                container,
                state: s.status,
                exit_code: Some(s.exit_code),
                restarts: Some(s.restarts),
                health: s.health,
                slot: None,
                pid: None,
                uptime_seconds: None,
            },
            None => ServiceState {
                service,
                container,
                state: "missing".into(),
                exit_code: None,
                restarts: None,
                health: None,
                slot: None,
                pid: None,
                uptime_seconds: None,
            },
        });
    }
    states
}

/// The status the console shows, which is the row's word checked against
/// Docker: an Application on record as running whose container has exited
/// is failing, and the reason is the container's, not the deploy's.
pub fn live_status(
    record: &ApplicationRecord,
    services: &[ServiceState],
) -> (String, Option<ErrorReport>) {
    if record.status != STATUS_RUNNING || services.is_empty() {
        return (record.status.clone(), record.last_error.clone());
    }

    let is_multi_slot_native = matches!(&record.runtime, Runtime::Native(def) if def.replicas > 1);
    if is_multi_slot_native && services.iter().all(|s| s.state == "stopped") {
        return (STATUS_STOPPED.into(), None);
    }

    let reasons: Vec<String> = services
        .iter()
        .filter(|s| {
            // An intentionally stopped slot on a multi-slot native app does not
            // mark the whole app as failed while sibling slots keep running.
            if is_multi_slot_native && s.state == "stopped" && s.health.is_none() {
                return false;
            }
            s.state != "running" || s.health.as_deref() == Some("unhealthy")
        })
        .map(|s| match s.state.as_str() {
            "running" if s.health.as_deref() == Some("unhealthy") => {
                format!("service '{}' is unhealthy", s.service)
            }
            "missing" => format!("service '{}' has no container", s.service),
            "exited" => format!(
                "service '{}' exited with code {} after {} restarts",
                s.service,
                s.exit_code.unwrap_or_default(),
                s.restarts.unwrap_or_default()
            ),
            other => format!("service '{}' is {other}", s.service),
        })
        .collect();

    if reasons.is_empty() {
        return (STATUS_RUNNING.into(), record.last_error.clone());
    }

    (
        STATUS_FAILED.into(),
        Some(ErrorReport {
            error: "the Application is not running".into(),
            caused_by: reasons,
        }),
    )
}

// ── Env ────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum EnvError {
    NotInitialized,
    NotFound(String),
    Docker(DockerError),
    /// The Compose project could not be rendered with the Variables as they
    /// now are: a required one is still missing, or the file will not parse.
    Definition(DeployError),
    Store(StoreError),
}

impl std::fmt::Display for EnvError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EnvError::NotInitialized => {
                write!(f, "platform is not initialized; run 'self-host init' first")
            }
            EnvError::NotFound(name) => write!(f, "Application '{name}' not found"),
            EnvError::Docker(_) => write!(f, "failed to restart the Application container"),
            EnvError::Definition(_) => {
                write!(f, "failed to render the Application with its Variables")
            }
            EnvError::Store(_) => write!(f, "failed to read or write the Application environment"),
        }
    }
}

impl std::error::Error for EnvError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            EnvError::Docker(e) => Some(e),
            EnvError::Definition(e) => Some(e),
            EnvError::Store(e) => Some(e),
            _ => None,
        }
    }
}

impl From<DockerError> for EnvError {
    fn from(e: DockerError) -> Self {
        EnvError::Docker(e)
    }
}

impl From<StoreError> for EnvError {
    fn from(e: StoreError) -> Self {
        EnvError::Store(e)
    }
}

pub async fn set_env(
    store: &impl StateStore,
    docker: &(impl DockerRuntime + ?Sized),
    app_name: &str,
    key: &str,
    value: &str,
) -> Result<(), EnvError> {
    if !store.is_initialized().await? {
        return Err(EnvError::NotInitialized);
    }

    // Env is keyed by id (ADR-0008); the CLI still speaks in names.
    let app = store
        .find_application_by_name(app_name)
        .await?
        .ok_or_else(|| EnvError::NotFound(app_name.to_string()))?;

    change_env(store, docker, &app.id, key, Some(value)).await
}

pub async fn get_all_env(
    store: &impl StateStore,
    app_name: &str,
) -> Result<Vec<(String, String)>, EnvError> {
    let app = store
        .find_application_by_name(app_name)
        .await?
        .ok_or_else(|| EnvError::NotFound(app_name.to_string()))?;
    Ok(store.get_all_env(&app.id).await?)
}

pub async fn unset_env(
    store: &impl StateStore,
    docker: &(impl DockerRuntime + ?Sized),
    app_name: &str,
    key: &str,
) -> Result<(), EnvError> {
    if !store.is_initialized().await? {
        return Err(EnvError::NotInitialized);
    }

    let app = store
        .find_application_by_name(app_name)
        .await?
        .ok_or_else(|| EnvError::NotFound(app_name.to_string()))?;

    change_env(store, docker, &app.id, key, None).await
}

/// Task identity stays pinned even if the display name changes while queued.
pub(crate) async fn change_env(
    store: &impl StateStore,
    docker: &(impl DockerRuntime + ?Sized),
    app_id: &str,
    key: &str,
    value: Option<&str>,
) -> Result<(), EnvError> {
    if !store.is_initialized().await? {
        return Err(EnvError::NotInitialized);
    }
    let app = store
        .get_application(app_id)
        .await?
        .ok_or_else(|| EnvError::NotFound(app_id.into()))?;
    if app.runtime.is_external() {
        return Err(EnvError::Definition(DeployError::InvalidExternal(
            "an External Application has no Variables".into(),
        )));
    }
    match value {
        Some(value) => store.set_env(app_id, key, value).await?,
        None => store.unset_env(app_id, key).await?,
    }
    let app = store
        .get_application(app_id)
        .await?
        .ok_or_else(|| EnvError::NotFound(app_id.into()))?;
    if deploy_failed(&app) || app.status == STATUS_PENDING {
        return Ok(());
    }
    recreate_with_env(store, docker, &app).await
}

async fn recreate_with_env(
    store: &impl StateStore,
    docker: &(impl DockerRuntime + ?Sized),
    app: &ApplicationRecord,
) -> Result<(), EnvError> {
    ensure_application_networks(store, docker, app)
        .await
        .map_err(EnvError::Definition)?;
    apply_workload(store, docker, app, WorkloadChange::Up)
        .await
        .map_err(|error| match error {
            DeployError::Docker(e) => EnvError::Docker(e),
            DeployError::Store(e) => EnvError::Store(e),
            other => EnvError::Definition(other),
        })?;
    set_serving_status(store, &app.id, &app.status).await?;
    Ok(())
}

// ── Logs ───────────────────────────────────────────────────────

#[derive(Debug)]
pub enum LogsError {
    NotInitialized,
    NotFound(String),
    Docker(DockerError),
    Store(StoreError),
}

impl std::fmt::Display for LogsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LogsError::NotInitialized => {
                write!(f, "platform is not initialized; run 'self-host init' first")
            }
            LogsError::NotFound(name) => write!(f, "Application '{name}' not found"),
            LogsError::Docker(_) => write!(f, "failed to stream the Application logs"),
            LogsError::Store(_) => write!(f, "failed to look up the Application"),
        }
    }
}

impl std::error::Error for LogsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            LogsError::Docker(e) => Some(e),
            LogsError::Store(e) => Some(e),
            _ => None,
        }
    }
}

impl From<DockerError> for LogsError {
    fn from(e: DockerError) -> Self {
        LogsError::Docker(e)
    }
}

impl From<StoreError> for LogsError {
    fn from(e: StoreError) -> Self {
        LogsError::Store(e)
    }
}

/// A Git candidate waits in its Task. An existing release stays authoritative
/// until all checkout, build and definition checks succeed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingGitDeploy {
    pub record: ApplicationRecord,
    pub source: crate::source::GitSource,
    pub refresh_source: bool,
    pub update: Option<ApplicationUpdate>,
    /// A reviewed candidate applies to this Task, never to the saved source ref.
    #[serde(default)]
    pub source_revision: Option<String>,
    #[serde(default)]
    pub expected_git_revision: Option<String>,
}

pub async fn prepare_git_create(
    store: &impl StateStore,
    name: &str,
    source: crate::source::GitSource,
    web_service: Option<String>,
    web_port: Option<u16>,
    options: DeployOptions,
) -> Result<PendingGitDeploy, DeployError> {
    prepare_git_create_reviewed(store, name, source, web_service, web_port, options, None).await
}

#[allow(clippy::too_many_arguments)]
pub async fn prepare_git_create_reviewed(
    store: &impl StateStore,
    name: &str,
    source: crate::source::GitSource,
    web_service: Option<String>,
    web_port: Option<u16>,
    options: DeployOptions,
    source_revision: Option<String>,
) -> Result<PendingGitDeploy, DeployError> {
    crate::source::validate(&source)?;
    validate_reviewed_revision(&source, source_revision.as_deref())?;
    validate_app_name(name)?;
    if !store.is_initialized().await? {
        return Err(DeployError::NotInitialized);
    }
    if store.find_application_by_name(name).await?.is_some() {
        return Err(DeployError::AlreadyExists(name.into()));
    }
    if matches!(options.runtime, Some(Runtime::Native(_))) {
        crate::native::git::validate_source(&source)?;
        if web_service.is_some() || web_port.is_some() {
            return Err(DeployError::InvalidNative(
                "native Git sources use the Runtime's loopback Web Target, not container ports"
                    .into(),
            ));
        }
    }
    let mut record = pending_record(store, name, String::new(), SOURCE_GIT, None, &options).await?;
    if record.publication == Publication::Unpublished {
        refuse_routing_for_unpublished(None, None, web_service.as_deref(), web_port)?;
    }
    record.git = Some(source.clone());
    record.web_service = web_service;
    record.web_port = web_port;
    store.insert_application(&record).await?;
    Ok(PendingGitDeploy {
        record,
        source,
        refresh_source: false,
        update: None,
        source_revision,
        expected_git_revision: None,
    })
}

pub async fn prepare_git_update(
    store: &impl StateStore,
    current: ApplicationRecord,
    source: crate::source::GitSource,
    refresh_source: bool,
    update: ApplicationUpdate,
) -> Result<PendingGitDeploy, DeployError> {
    prepare_git_update_reviewed(store, current, source, refresh_source, update, None, None).await
}

pub async fn prepare_git_update_reviewed(
    store: &impl StateStore,
    current: ApplicationRecord,
    source: crate::source::GitSource,
    refresh_source: bool,
    update: ApplicationUpdate,
    source_revision: Option<String>,
    expected_git_revision: Option<String>,
) -> Result<PendingGitDeploy, DeployError> {
    crate::source::validate(&source)?;
    validate_reviewed_revision(&source, source_revision.as_deref())?;
    if source_revision.is_some() != expected_git_revision.is_some() {
        return Err(crate::source::SourceError::Invalid(
            "reviewed updates need both candidate and deployed Git revisions".into(),
        )
        .into());
    }
    if let Some(expected) = expected_git_revision.as_deref() {
        let mut unpinned = source.clone();
        unpinned.revision = None;
        validate_reviewed_revision(&unpinned, Some(expected))?;
        let saved = get_application(store, &current.id).await?;
        check_expected_git_revision(&saved, Some(expected))?;
    }
    if current.git.is_none() {
        return Err(DeployError::Source(crate::source::SourceError::Invalid(
            "Git source updates require an existing Git Application".into(),
        )));
    }
    if current
        .git
        .as_ref()
        .is_some_and(|old| old.compose_path.is_some() != source.compose_path.is_some())
    {
        return Err(DeployError::Source(crate::source::SourceError::Invalid(
            "Git build type cannot change after creation".into(),
        )));
    }
    if matches!(current.runtime, Runtime::Native(_)) {
        crate::native::git::validate_source(&source)?;
        if update.web_service.is_some() || update.web_port.is_some() {
            return Err(DeployError::InvalidNative(
                "native Git sources use the Runtime's loopback Web Target".into(),
            ));
        }
    }
    if update.runtime.as_ref().is_some_and(|runtime| {
        std::mem::discriminant(runtime) != std::mem::discriminant(&current.runtime)
    }) {
        return Err(DeployError::InvalidNative(
            "Application Runtime cannot be changed".into(),
        ));
    }
    if update.image.is_some() || update.compose.is_some() || update.development.is_some() {
        return Err(DeployError::Source(crate::source::SourceError::Invalid(
            "Git source accepts no image, inline Compose or development definition".into(),
        )));
    }
    let mut record = current.clone();
    apply_git_update(store, &mut record, &update).await?;
    validate_routing(store, &record).await?;
    validate_connectivity(store, &record).await?;
    Ok(PendingGitDeploy {
        record,
        source,
        refresh_source,
        update: Some(update),
        source_revision,
        expected_git_revision,
    })
}

fn validate_reviewed_revision(
    source: &crate::source::GitSource,
    revision: Option<&str>,
) -> Result<(), DeployError> {
    let Some(revision) = revision else {
        return Ok(());
    };
    if source
        .revision
        .as_deref()
        .is_some_and(|pin| !pin.eq_ignore_ascii_case(revision))
    {
        return Err(crate::source::SourceError::Invalid(
            "reviewed commit conflicts with the explicit source pin".into(),
        )
        .into());
    }
    let mut candidate = source.clone();
    candidate.revision = Some(revision.into());
    crate::source::validate(&candidate)?;
    Ok(())
}

fn check_expected_git_revision(
    record: &ApplicationRecord,
    expected: Option<&str>,
) -> Result<(), DeployError> {
    if let Some(expected) = expected
        && !record
            .git_build
            .as_ref()
            .is_some_and(|build| build.revision.eq_ignore_ascii_case(expected))
    {
        return Err(crate::source::SourceError::Invalid(
            "the deployed Git revision changed; check for updates again".into(),
        )
        .into());
    }
    Ok(())
}

async fn apply_git_update(
    store: &impl StateStore,
    record: &mut ApplicationRecord,
    update: &ApplicationUpdate,
) -> Result<(), DeployError> {
    settle_publication(update.publication, Some(record.publication))?;
    if let Some(Runtime::Native(mut definition)) = update.runtime.clone() {
        crate::native::lifecycle::validate_definition(
            &record.id,
            &mut definition,
            record.publication,
        )
        .map_err(|e| DeployError::InvalidNative(e.to_string()))?;
        crate::native::lifecycle::refuse_git_replicas(&definition)
            .map_err(|e| DeployError::InvalidNative(e.to_string()))?;
        crate::native::lifecycle::validate_port(store, &record.id, definition.port).await?;
        record.web_target_port = definition.port;
        record.runtime = Runtime::Native(definition);
    }
    if record.publication == Publication::Unpublished {
        refuse_routing_for_unpublished(
            update.hostname.as_deref(),
            update.aliases.as_deref(),
            update.web_service.as_deref(),
            update.web_port,
        )?;
    }
    if let Some(name) = &update.name {
        validate_app_name(name)?;
        if store
            .find_application_by_name(name)
            .await?
            .is_some_and(|other| other.id != record.id)
        {
            return Err(DeployError::AlreadyExists(name.clone()));
        }
        record.name = name.clone();
    }
    if let Some(hostname) = &update.hostname {
        record.hostname = hostname.clone();
    }
    if let Some(aliases) = &update.aliases {
        record.aliases = aliases.clone();
    }
    if let Some(service) = &update.web_service {
        record.web_service = Some(service.clone());
    }
    if let Some(port) = update.web_port {
        record.web_port = Some(port);
    }
    if let Some(delivery) = update.variable_delivery {
        record.variable_delivery = delivery;
    }
    if let Some(rules) = &update.route_rules {
        record.route_rules = rules.clone();
    }
    if let Some(policy) = &update.network_policy {
        record.network_policy = policy.clone();
    }
    Ok(())
}

pub async fn finish_native_git_deploy(
    store: &impl StateStore,
    runtime: &dyn crate::native::lifecycle::NativeRuntime,
    routes: &dyn RouteStore,
    pending: PendingGitDeploy,
) -> Result<(ApplicationRecord, Vec<crate::audit::Change>), DeployError> {
    let id = pending.record.id.clone();
    let result = async {
        let current = get_application(store, &id).await?;
        check_expected_git_revision(&current, pending.expected_git_revision.as_deref())?;
        validate_reviewed_revision(&pending.source, pending.source_revision.as_deref())?;
        let mut candidate = current.clone();
        if let Some(update) = &pending.update {
            apply_git_update(store, &mut candidate, update).await?;
        }
        let Runtime::Native(definition) = &candidate.runtime else {
            return Err(DeployError::InvalidNative(
                "expected native Git Runtime".into(),
            ));
        };
        crate::native::git::validate_source(&pending.source)?;
        let unchanged_selection = current.git.as_ref().is_some_and(|old| {
            old.repository == pending.source.repository && old.git_ref == pending.source.git_ref
        });
        let pinned = pending.source_revision.as_deref().or_else(|| {
            if !pending.refresh_source && unchanged_selection {
                current
                    .git_build
                    .as_ref()
                    .map(|build| build.revision.as_str())
            } else {
                None
            }
        });
        let source =
            crate::source::native_checkout(&crate::source::private_root(), &pending.source, pinned)
                .await?;
        let revision = source.revision.clone();
        let release = format!("{:032x}", rand::random::<u128>());
        let input = crate::native::git::BuildInput {
            limits: crate::native::git::build_limits().map_err(DeployError::Native)?,
            source,
            release: release.clone(),
            definition: definition.clone(),
        };
        runtime
            .build_git(&candidate, input, store.get_all_env(&id).await?)
            .await
            .map_err(DeployError::Native)?;
        // Metadata edits bypass the Task queue. Read them back, and recheck the
        // reviewed deployed commit after repository code has finished.
        let mut record = get_application(store, &id).await?;
        check_expected_git_revision(&record, pending.expected_git_revision.as_deref())?;
        if let Some(update) = &pending.update {
            apply_git_update(store, &mut record, update).await?;
        }
        record.git = Some(pending.source);
        record.git_build = Some(crate::source::GitBuild {
            revision: revision.clone(),
            images: Default::default(),
            status: "completed".into(),
            native_release: Some(release),
        });
        validate_routing(store, &record).await?;
        validate_connectivity(store, &record).await?;
        let changes = current
            .git_build
            .as_ref()
            .filter(|old| old.revision != revision)
            .map(|old| crate::audit::Change {
                setting: "Git revision".into(),
                from: old.revision.clone(),
                to: revision,
            })
            .into_iter()
            .collect();
        let running = current.status != STATUS_STOPPED;
        store.insert_application(&record).await?;
        let record =
            crate::native::lifecycle::deploy(store, runtime, routes, record, running).await?;
        Ok((record, changes))
    }
    .await;
    if let Err(error) = &result
        && let Ok(current) = get_application(store, &id).await
        && current.git_build.is_none()
        && current.status == STATUS_PENDING
    {
        let _ = store
            .set_application_outcome(&id, STATUS_FAILED, Some(ErrorReport::new(error)))
            .await;
        routes.withdraw(&id);
    }
    result
}

pub async fn finish_git_deploy(
    store: &impl StateStore,
    docker: &(impl DockerRuntime + ?Sized),
    routes: &(impl RouteStore + ?Sized),
    pending: PendingGitDeploy,
    timeouts: crate::settings::SourceTimeouts,
) -> Result<(ApplicationRecord, Vec<crate::audit::Change>), DeployError> {
    let current = get_application(store, &pending.record.id).await?;
    check_expected_git_revision(&current, pending.expected_git_revision.as_deref())?;
    validate_reviewed_revision(&pending.source, pending.source_revision.as_deref())?;
    let unchanged_selection = current.git.as_ref().is_some_and(|saved| {
        saved.repository == pending.source.repository && saved.git_ref == pending.source.git_ref
    });
    let pinned = if let Some(reviewed) = pending.source_revision.as_deref() {
        Some(reviewed)
    } else if !pending.refresh_source && unchanged_selection {
        current
            .git_build
            .as_ref()
            .map(|build| build.revision.as_str())
    } else {
        None
    };
    let mut record = match build_git_candidate(store, docker, &pending, pinned, timeouts).await {
        Ok(record) => record,
        Err(error) => {
            if current.status != STATUS_STOPPED {
                let mut deployment = crate::deployments::begin(store, &pending.record).await?;
                deployment.revision = pinned
                    .or(pending.source.revision.as_deref())
                    .map(str::to_owned);
                crate::deployments::failed(store, &mut deployment, &error).await;
                let status =
                    if current.status == STATUS_RUNNING && has_serving(store, &current).await {
                        STATUS_RUNNING
                    } else {
                        routes.withdraw(&current.id);
                        let _ = set_serving_status(store, &current.id, STATUS_FAILED).await;
                        STATUS_FAILED
                    };
                let _ = store
                    .set_application_outcome(&current.id, status, deployment.error)
                    .await;
            }
            return Err(error);
        }
    };
    let mut changes = Vec::new();
    if let (Some(before), Some(after)) = (&current.git_build, &record.git_build)
        && before.revision != after.revision
    {
        changes.push(crate::audit::Change {
            setting: "Git revision".into(),
            from: before.revision.clone(),
            to: after.revision.clone(),
        });
    }
    if current.status == STATUS_STOPPED {
        if current.compose.is_some() {
            docker
                .compose_down(&project_for(store, &current).await?)
                .await?;
        } else if docker
            .container_state(&container_name_for(&current.id))
            .await?
            .is_some()
        {
            docker
                .remove_container(&container_name_for(&current.id))
                .await?;
        }
        record.status = STATUS_STOPPED.into();
        record.last_error = None;
        store.insert_application(&record).await?;
        clear_serving(store, &record.id).await?;
        routes.withdraw(&record.id);
        return Ok((record, changes));
    }
    let previous = RunningWorkload::inspect(store, docker, routes, &current).await;
    record.status = STATUS_PENDING.into();
    record.last_error = None;
    let work = if record.compose.is_some() {
        DeployWork::ComposeUp
    } else {
        DeployWork::Recreate { pull: false }
    };
    store.insert_application(&record).await?;
    let (record, mut runtime_changes) = crate::audit::staged(
        "deploy",
        "Start Application",
        "Application started.",
        run_deploy(store, docker, routes, record, work, previous),
    )
    .await?;
    changes.append(&mut runtime_changes);
    Ok((record, changes))
}

async fn build_git_candidate(
    store: &impl StateStore,
    docker: &(impl DockerRuntime + ?Sized),
    pending: &PendingGitDeploy,
    pinned: Option<&str>,
    timeouts: crate::settings::SourceTimeouts,
) -> Result<ApplicationRecord, DeployError> {
    let built = crate::source::build(
        &crate::source::private_root(),
        &pending.record.id,
        &pending.source,
        pinned,
        docker,
        timeouts,
    )
    .await?;
    let mut record = get_application(store, &pending.record.id).await?;
    check_expected_git_revision(&record, pending.expected_git_revision.as_deref())?;
    if let Some(update) = &pending.update {
        apply_git_update(store, &mut record, update).await?;
    }
    record.image = built.image;
    record.compose = built.compose;
    record.git = Some(pending.source.clone());
    record.git_build = Some(built.build);
    record.source = SOURCE_GIT.into();
    if let Some(compose) = &record.compose {
        let spec = check_compose(
            compose,
            record.web_service.as_deref(),
            record.web_port,
            record.publication,
            &store.get_all_env(&record.id).await?,
        )?;
        record.image = spec.image;
        record.web_service = spec.web_service;
        record.web_port = spec.web_port;
    } else {
        if record
            .web_service
            .as_deref()
            .is_some_and(|service| !service.is_empty())
        {
            return Err(DeployError::Source(crate::source::SourceError::Invalid(
                "a Dockerfile source has no Compose web service".into(),
            )));
        }
        if record.web_port == Some(0) {
            return Err(DeployError::Source(crate::source::SourceError::Invalid(
                "web port must be nonzero".into(),
            )));
        }
    }
    validate_routing(store, &record).await?;
    validate_connectivity(store, &record).await?;
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docker::FakeDocker;
    use crate::routes::FakeRoutes;
    use crate::store::FakeStateStore;
    use std::net::SocketAddr;

    async fn initialized_store() -> FakeStateStore {
        let store = FakeStateStore::new();
        store.store_state("dns_suffix", "home.lan").await.unwrap();
        store
    }

    async fn private_fixture() -> (
        FakeStateStore,
        FakeDocker,
        FakeRoutes,
        ApplicationRecord,
        ApplicationRecord,
    ) {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        let consumer = deploy_from_image(
            &store,
            &docker,
            &routes,
            "consumer",
            "nginx",
            DeployOptions::default(),
        )
        .await
        .unwrap();
        let pending = prepare_deploy_from_compose(
            &store,
            "database",
            "services:\n  db:\n    image: postgres:17\n",
            None,
            None,
            DeployOptions {
                publication: Some(Publication::Unpublished),
                network_policy: Some(crate::store::NetworkPolicy::Private {
                    consumers: vec![consumer.id.clone()],
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let provider = finish_deploy(&store, &docker, &routes, pending)
            .await
            .unwrap();
        (store, docker, routes, consumer, provider)
    }

    #[tokio::test]
    async fn a_private_connection_never_supplies_the_proxy_gateway() {
        let (store, mut docker, _, consumer, provider) = private_fixture().await;
        let private = crate::connectivity::provider_network(&provider.id);
        docker
            .gateways
            .insert(private.clone(), [192, 168, 48, 1].into());
        let container = prepare_container(&store, &docker, &consumer).await.unwrap();
        assert_eq!(container.additional_networks, [private]);
        assert_eq!(container.env, ["SELF_HOST_PROXY_IP=172.18.0.1"]);
        let project = docker.project(&project_name_for(&provider.id)).unwrap();
        assert!(!project.yaml.contains(compose_app::PROXY_IP));
    }

    #[tokio::test]
    async fn a_private_single_image_provider_gets_no_proxy_ip() {
        let (store, docker, _, _, mut provider) = private_fixture().await;
        provider.compose = None;
        provider.source = SOURCE_IMAGE.into();
        let container = prepare_container(&store, &docker, &provider).await.unwrap();
        assert_eq!(
            container.network,
            crate::connectivity::provider_network(&provider.id)
        );
        assert!(container.env.is_empty());
    }

    #[tokio::test]
    async fn revoking_a_grant_on_a_stopped_provider_keeps_it_stopped() {
        let (store, docker, routes, consumer, provider) = private_fixture().await;
        stop_application(&store, &docker, &routes, &provider.id)
            .await
            .unwrap();
        let previous = docker.recreated.lock().unwrap().len();
        let saved = update_application(
            &store,
            &docker,
            &routes,
            &provider.id,
            ApplicationUpdate {
                network_policy: Some(crate::store::NetworkPolicy::private()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(saved.status, STATUS_STOPPED);
        assert_eq!(docker.recreated.lock().unwrap().len(), previous);
        assert_eq!(
            docker
                .container_state(&compose_app::container_name(
                    &project_name_for(&provider.id),
                    "db"
                ))
                .await
                .unwrap()
                .unwrap()
                .status,
            "exited"
        );
        assert!(
            docker
                .network_syncs
                .lock()
                .unwrap()
                .contains(&(container_name_for(&consumer.id), vec![]))
        );
        assert!(routes.get(&provider.id).is_none());
        let started = start_application(&store, &docker, &routes, &provider.id)
            .await
            .unwrap();
        assert_eq!(started.status, STATUS_RUNNING);
        let project = docker.project(&project_name_for(&provider.id)).unwrap();
        assert!(
            !project
                .yaml
                .contains(&crate::connectivity::provider_network(&provider.id))
        );
    }

    #[tokio::test]
    async fn revocation_precedes_failed_deploy_and_is_retried_from_saved_policy() {
        let (store, mut docker, routes, consumer, provider) = private_fixture().await;
        docker.compose_failure = Some("synthetic deployment failure".into());
        let result = update_application(
            &store,
            &docker,
            &routes,
            &provider.id,
            ApplicationUpdate {
                network_policy: Some(crate::store::NetworkPolicy::private()),
                ..Default::default()
            },
        )
        .await;
        assert!(result.is_err());
        let detached = (container_name_for(&consumer.id), vec![]);
        assert!(docker.network_syncs.lock().unwrap().contains(&detached));
        docker.network_syncs.lock().unwrap().clear();
        docker.compose_failure = None;
        update_application(
            &store,
            &docker,
            &routes,
            &provider.id,
            ApplicationUpdate {
                network_policy: Some(crate::store::NetworkPolicy::private()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(docker.network_syncs.lock().unwrap().contains(&detached));
        docker.network_syncs.lock().unwrap().clear();
        reconcile(&store, &docker, &routes).await.unwrap();
        assert!(docker.network_syncs.lock().unwrap().contains(&detached));
    }

    #[tokio::test]
    async fn an_unpublished_database_reports_health_without_a_route() {
        let (store, docker, routes, _, provider) = private_fixture().await;
        let container = compose_app::container_name(&project_name_for(&provider.id), "db");
        docker
            .health
            .lock()
            .unwrap()
            .insert(container, "unhealthy".into());
        let services = service_states(&docker, &provider).await;
        assert_eq!(services[0].health.as_deref(), Some("unhealthy"));
        assert_eq!(live_status(&provider, &services).0, STATUS_FAILED);
        assert!(routes.get(&provider.id).is_none());
        assert!(
            store
                .get_application(&provider.id)
                .await
                .unwrap()
                .unwrap()
                .web_target_port
                .is_none()
        );
    }

    #[tokio::test]
    async fn editing_routes_on_a_stopped_application_keeps_routes_withdrawn() {
        let (store, docker, routes, consumer, _) = private_fixture().await;
        stop_application(&store, &docker, &routes, &consumer.id)
            .await
            .unwrap();
        let saved = update_application(
            &store,
            &docker,
            &routes,
            &consumer.id,
            ApplicationUpdate {
                route_rules: Some(vec![crate::store::RouteRule {
                    hostname: consumer.hostname.clone(),
                    path_prefix: "/app".into(),
                    target: Some("127.0.0.1:28001".parse().unwrap()),
                    strip_prefix: false,
                }]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(saved.status, STATUS_STOPPED);
        assert!(routes.get(&consumer.id).is_none());
        assert_eq!(
            docker
                .container_state(&container_name_for(&consumer.id))
                .await
                .unwrap()
                .unwrap()
                .status,
            "exited"
        );
    }

    #[tokio::test]
    async fn preparing_a_deploy_records_it_without_touching_docker() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();

        let routes = FakeRoutes::new();

        let pending = prepare_deploy_from_image(
            &store,
            "blog",
            "nginx:alpine",
            None,
            DeployOptions::default(),
        )
        .await
        .unwrap();

        assert_eq!(pending.record.status, STATUS_PENDING);
        assert!(!pending.is_settled());
        assert!(docker.pulled.lock().unwrap().is_empty());
        assert!(docker.deployed_apps().is_empty());
        assert!(routes.ids().is_empty());

        let deployed = finish_deploy(&store, &docker, &routes, pending)
            .await
            .unwrap();
        assert_eq!(deployed.status, STATUS_RUNNING);
        assert_eq!(docker.pulled.lock().unwrap().as_slice(), ["nginx:alpine"]);
        assert!(
            routes
                .get(&deployed.id)
                .unwrap()
                .answers_on("blog.home.lan")
        );
    }

    #[tokio::test]
    async fn single_image_rejects_a_variable_name_with_an_equals_sign() {
        let store = initialized_store().await;
        let pending = prepare_deploy_from_image(&store, "blog", "nginx", None, Default::default())
            .await
            .unwrap();
        store
            .set_env(&pending.record.id, "BAD=KEY", "two\nlines")
            .await
            .unwrap();
        assert!(matches!(
            prepare_container(&store, &FakeDocker::new(), &pending.record).await,
            Err(DeployError::Readiness(_))
        ));
    }

    #[tokio::test]
    async fn single_image_uses_its_primary_gateway_unless_the_operator_sets_one() {
        let store = initialized_store().await;
        let mut docker = FakeDocker::new();
        let pending = prepare_deploy_from_image(&store, "blog", "nginx", None, Default::default())
            .await
            .unwrap();
        let network = container_name_for(&pending.record.id);
        docker.gateways.insert(network, [192, 168, 80, 1].into());
        let app = finish_deploy(&store, &docker, &FakeRoutes::new(), pending)
            .await
            .unwrap();
        assert_eq!(
            docker.apps.lock().unwrap()[0].env,
            ["SELF_HOST_PROXY_IP=192.168.80.1"]
        );
        assert!(store.get_all_env(&app.id).await.unwrap().is_empty());
        change_env(
            &store,
            &docker,
            &app.id,
            compose_app::PROXY_IP,
            Some("10.0.0.1"),
        )
        .await
        .unwrap();
        assert_eq!(
            docker.apps.lock().unwrap()[0].env,
            ["SELF_HOST_PROXY_IP=10.0.0.1"]
        );
    }

    #[tokio::test]
    async fn compose_refreshes_the_gateway_and_image_defaults_only_on_deploy() {
        let store = initialized_store().await;
        let mut docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        let source = r#"services:
  web:
    image: app
    environment:
      TRUSTED_PROXY_IPS: ${SELF_HOST_PROXY_IP}
  db:
    image: postgres
    environment:
      SELF_HOST_PROXY_IP: 10.0.0.2
  init:
    image: app
    user: 0
"#;
        let pending = prepare_deploy_from_compose(
            &store,
            "blog",
            source,
            Some("web"),
            Some(80),
            Default::default(),
        )
        .await
        .unwrap();
        let project = project_name_for(&pending.record.id);
        let network = format!("{project}_default");
        docker
            .gateways
            .insert(network.clone(), [192, 168, 80, 1].into());
        docker
            .image_users
            .insert("app".into(), "65532:65532".into());
        let app = finish_deploy(&store, &docker, &routes, pending)
            .await
            .unwrap();
        let services = |docker: &FakeDocker| {
            let doc: serde_yaml::Value =
                serde_yaml::from_str(&docker.project(&project).unwrap().yaml).unwrap();
            doc["services"].clone()
        };
        let first = services(&docker);
        let web = &first["web"];
        assert_eq!(web["environment"][compose_app::PROXY_IP], "192.168.80.1");
        assert_eq!(web["environment"]["TRUSTED_PROXY_IPS"], "192.168.80.1");
        assert_eq!(web["cap_drop"][0], "ALL");
        assert_eq!(web["security_opt"][0], "no-new-privileges:true");
        for service in ["db", "init"] {
            assert!(first[service].get("cap_drop").is_none());
            assert!(first[service].get("security_opt").is_none());
        }
        assert_eq!(
            first["db"]["environment"][compose_app::PROXY_IP],
            "10.0.0.2"
        );
        assert!(store.get_all_env(&app.id).await.unwrap().is_empty());
        docker.gateways.insert(network, [192, 168, 96, 1].into());
        docker.image_users.insert("app".into(), "root:root".into());
        reconcile(&store, &docker, &routes).await.unwrap();
        assert_eq!(services(&docker), first);
        change_env(&store, &docker, &app.id, "OTHER", Some("1"))
            .await
            .unwrap();
        let next = services(&docker);
        assert_eq!(
            next["web"]["environment"][compose_app::PROXY_IP],
            "192.168.96.1"
        );
        assert!(next["web"].get("cap_drop").is_none());
        change_env(
            &store,
            &docker,
            &app.id,
            compose_app::PROXY_IP,
            Some("10.0.0.3"),
        )
        .await
        .unwrap();
        let last = services(&docker);
        assert_eq!(
            last["web"]["environment"][compose_app::PROXY_IP],
            "10.0.0.3"
        );
        assert_eq!(last["db"]["environment"][compose_app::PROXY_IP], "10.0.0.2");
    }

    #[tokio::test]
    async fn a_deployed_application_only_joins_the_application_network() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();

        deploy_from_image(
            &store,
            &docker,
            &routes,
            "blog",
            "nginx:alpine",
            DeployOptions::default(),
        )
        .await
        .unwrap();

        // Off the Platform Infra bridge, an Application cannot open a socket
        // on the state store, whose password is the same on every install.
        let containers = docker.apps.lock().unwrap();
        assert!(containers[0].network.starts_with("sf-app-"));
        assert_ne!(containers[0].network, crate::docker::APP_NETWORK);
    }

    #[tokio::test]
    async fn reconcile_keeps_a_pending_application_whose_container_is_up() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        deploy_from_image(
            &store,
            &docker,
            &routes,
            "blog",
            "nginx:alpine",
            DeployOptions::default(),
        )
        .await
        .unwrap();

        // Back to pending, as a process that died mid-deploy would leave it.
        let mut app = store
            .find_application_by_name("blog")
            .await
            .unwrap()
            .unwrap();
        app.status = STATUS_PENDING.into();
        store.insert_application(&app).await.unwrap();

        reconcile(&store, &docker, &routes).await.unwrap();

        let settled = store
            .find_application_by_name("blog")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(settled.status, STATUS_RUNNING);
        assert_eq!(settled.last_error, None);
        assert!(routes.get(&settled.id).is_some());
    }

    /// An Application deployed before the Platform served HTTP itself has no
    /// Host port, so nothing outside Docker can reach it. Startup is where it
    /// gets one, at the cost of recreating the workload once.
    #[tokio::test]
    async fn reconcile_gives_an_older_application_a_reachable_web_target() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        deploy_from_image(
            &store,
            &docker,
            &routes,
            "blog",
            "nginx:alpine",
            DeployOptions::default(),
        )
        .await
        .unwrap();

        // As the store would have it after an upgrade: running, on record,
        // and answering nowhere the Host can reach.
        let mut app = store
            .find_application_by_name("blog")
            .await
            .unwrap()
            .unwrap();
        app.web_target_port = None;
        store.insert_application(&app).await.unwrap();
        docker.apps.lock().unwrap().clear();

        reconcile(&store, &docker, &routes).await.unwrap();

        let migrated = store
            .find_application_by_name("blog")
            .await
            .unwrap()
            .unwrap();
        let port = migrated.web_target_port.expect("a Host port");
        assert_eq!(migrated.status, STATUS_RUNNING);
        let containers = docker.apps.lock().unwrap();
        assert_eq!(containers.len(), 1, "the workload was recreated once");
        assert_eq!(containers[0].ports, [format!("127.0.0.1:{port}:80")]);
    }

    /// The port is recorded only once something answers on it. A record
    /// pointing at a closed socket routes Consumers into a dead end, where a
    /// record with no port at all is an honest 503.
    #[tokio::test]
    async fn a_failed_recreate_leaves_the_application_without_a_port() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        deploy_from_image(
            &store,
            &docker,
            &routes,
            "blog",
            "nginx:alpine",
            DeployOptions::default(),
        )
        .await
        .unwrap();
        let mut app = store
            .find_application_by_name("blog")
            .await
            .unwrap()
            .unwrap();
        app.web_target_port = None;
        store.insert_application(&app).await.unwrap();

        let broken = FakeDocker::failing_run("no space left on device");
        reconcile(&store, &broken, &routes).await.unwrap();

        let untouched = store
            .find_application_by_name("blog")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(untouched.web_target_port, None);
        assert_eq!(untouched.status, STATUS_RUNNING);
    }

    /// A Host whose Docker is gone observes nothing. Reporting every
    /// Application as failed, or worse as stopped, would turn an outage into a
    /// change the Operator never asked for.
    #[tokio::test]
    async fn reconcile_leaves_saved_state_alone_when_the_executor_is_unreachable() {
        let store = initialized_store().await;
        let routes = FakeRoutes::new();
        let docker = FakeDocker::new();
        deploy_from_image(
            &store,
            &docker,
            &routes,
            "blog",
            "nginx:alpine",
            DeployOptions::default(),
        )
        .await
        .unwrap();
        deploy_from_image(
            &store,
            &docker,
            &routes,
            "journal",
            "nginx:alpine",
            DeployOptions::default(),
        )
        .await
        .unwrap();

        // One deploy interrupted by a restart, one Application the Operator
        // stopped on purpose.
        let mut pending = store
            .find_application_by_name("blog")
            .await
            .unwrap()
            .unwrap();
        pending.status = STATUS_PENDING.into();
        store.insert_application(&pending).await.unwrap();
        let mut stopped = store
            .find_application_by_name("journal")
            .await
            .unwrap()
            .unwrap();
        stopped.status = STATUS_STOPPED.into();
        store.insert_application(&stopped).await.unwrap();

        let gone = FakeDocker {
            unreachable: Some("Cannot connect to the Docker daemon".into()),
            ..FakeDocker::new()
        };
        reconcile(&store, &gone, &routes).await.unwrap();

        assert_eq!(
            store.get_application(&pending.id).await.unwrap().unwrap(),
            pending,
            "an unreachable executor settled a deploy it never observed"
        );
        assert_eq!(
            store.get_application(&stopped.id).await.unwrap().unwrap(),
            stopped
        );
    }

    #[tokio::test]
    async fn reconcile_fails_a_pending_application_with_no_container() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        let pending = prepare_deploy_from_image(
            &store,
            "blog",
            "nginx:alpine",
            None,
            DeployOptions::default(),
        )
        .await
        .unwrap();
        // The row is written; the deploy never ran.
        drop(pending);

        reconcile(&store, &docker, &routes).await.unwrap();

        let settled = store
            .find_application_by_name("blog")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(settled.status, STATUS_FAILED);
        let report = settled.last_error.unwrap();
        assert!(report.error.contains("restart"));
        assert!(report.caused_by.is_empty());
    }

    #[test]
    fn default_hostname_uses_dns_suffix() {
        assert_eq!(default_hostname("blog", "home.lan"), "blog.home.lan");
    }

    #[tokio::test]
    async fn display_names_keep_their_spelling_while_hostnames_and_identity_stay_separate() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        let name = "  T3 Code / API $1  ";
        let app = deploy_from_image(
            &store,
            &docker,
            &routes,
            name,
            "nginx",
            DeployOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(app.name, name);
        assert_eq!(app.hostname, "t3-code-api-1.home.lan");
        assert_eq!(
            docker.apps.lock().unwrap()[0].name,
            container_name_for(&app.id)
        );
        assert!(
            docker.apps.lock().unwrap()[0]
                .labels
                .contains(&("sf.app.name".into(), name.into()))
        );
        let renamed = update_application(
            &store,
            &docker,
            &routes,
            &app.id,
            ApplicationUpdate {
                name: Some("Outra Aplicação!".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(renamed.name, "Outra Aplicação!");
        assert_eq!(renamed.id, app.id);
        assert_eq!(renamed.hostname, app.hostname);
        assert_eq!(docker.apps.lock().unwrap().len(), 1);

        let first =
            prepare_deploy_from_image(&store, "Teste", "nginx", None, DeployOptions::default())
                .await
                .unwrap()
                .record;
        let second =
            prepare_deploy_from_image(&store, "teste", "nginx", None, DeployOptions::default())
                .await
                .unwrap()
                .record;
        assert_eq!(first.hostname, "teste.home.lan");
        assert_eq!(second.hostname, format!("teste-{}.home.lan", second.id));
        assert_ne!(first.id, second.id);
        assert_eq!(
            store
                .find_application_by_name("Teste")
                .await
                .unwrap()
                .unwrap()
                .id,
            first.id
        );
        assert_eq!(
            store
                .find_application_by_name("teste")
                .await
                .unwrap()
                .unwrap()
                .id,
            second.id
        );
        let unicode =
            prepare_deploy_from_image(&store, "数据库", "nginx", None, DeployOptions::default())
                .await
                .unwrap()
                .record;
        assert_eq!(unicode.name, "数据库");
        assert_eq!(unicode.hostname, format!("{}.home.lan", unicode.id));
    }

    #[tokio::test]
    async fn automatic_hostnames_avoid_dns_records_and_reserved_names_without_changing_explicit_names()
     {
        let store = initialized_store().await;
        crate::collection::RECORDS
            .upsert(
                &store,
                &crate::dns_records::Record {
                    name: "office".into(),
                    record_type: crate::dns_records::RecordType::A,
                    value: "192.0.2.5".parse().unwrap(),
                    ttl: 60,
                    description: None,
                    owner: crate::dns_records::Owner::Operator,
                },
            )
            .await
            .unwrap();
        for name in ["Office", "Admin"] {
            let app =
                prepare_deploy_from_image(&store, name, "nginx", None, DeployOptions::default())
                    .await
                    .unwrap()
                    .record;
            assert_eq!(
                app.hostname,
                format!("{}-{}.home.lan", name.to_ascii_lowercase(), app.id)
            );
        }
        let explicit = prepare_deploy_from_image(
            &store,
            "Explicit Name",
            "nginx",
            None,
            DeployOptions {
                hostname: Some("office.home.lan".into()),
                ..Default::default()
            },
        )
        .await;
        assert!(matches!(explicit, Err(DeployError::InvalidHostname(_))));
        let unique = prepare_deploy_from_image(
            &store,
            "Separate Name",
            "nginx",
            None,
            DeployOptions {
                hostname: Some("chosen.home.lan".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .record;
        assert_eq!(unique.hostname, "chosen.home.lan");
    }

    #[tokio::test]
    async fn native_git_compose_and_path_sources_preserve_names_and_use_safe_runtime_identifiers() {
        let store = initialized_store().await;
        let native = prepare_deploy_native(
            &store,
            "T3 Code",
            DeployOptions {
                runtime: Some(Runtime::Native(
                    serde_json::from_value(serde_json::json!({"command":["/bin/sleep","1"]}))
                        .unwrap(),
                )),
                publication: Some(Publication::Unpublished),
                ..Default::default()
            },
            Vec::new(),
        )
        .await
        .unwrap()
        .record;
        assert_eq!(native.name, "T3 Code");
        let Runtime::Native(definition) = native.runtime else {
            unreachable!()
        };
        assert_eq!(definition.account, format!("sf-app-{}", native.id));

        let git = prepare_git_create(
            &store,
            "Git / Production",
            serde_json::from_value(
                serde_json::json!({"repository":"https://example.invalid/repo.git"}),
            )
            .unwrap(),
            None,
            None,
            DeployOptions::default(),
        )
        .await
        .unwrap()
        .record;
        assert_eq!(git.name, "Git / Production");
        assert_eq!(git.hostname, "git-production.home.lan");

        let compose = prepare_deploy_from_compose(
            &store,
            "My $API / Service",
            "services:\n  web:\n    image: nginx\n    ports: ['80']\n",
            None,
            None,
            DeployOptions::default(),
        )
        .await
        .unwrap()
        .record;
        let project = project_for(&store, &compose).await.unwrap();
        assert_eq!(project.name, format!("sf-app-{}", compose.id));
        assert!(project.dir.ends_with(&compose.id));
        let yaml: serde_yaml::Value = serde_yaml::from_str(&project.yaml).unwrap();
        assert_eq!(
            yaml["services"]["web"]["labels"]["sf.app.name"],
            "My $$API / Service"
        );

        let path = prepare_deploy_from_path(
            &store,
            "Local Build #1",
            "/synthetic/build",
            DeployOptions::default(),
        )
        .await
        .unwrap()
        .record;
        assert_eq!(path.name, "Local Build #1");
        assert_eq!(path.image, format!("self-host-{}:latest", path.id));
        let mut legacy = path.clone();
        legacy.name = "legacy".into();
        legacy.image = "self-host-legacy:latest".into();
        store.insert_application(&legacy).await.unwrap();
        let legacy_again = prepare_deploy_from_path(
            &store,
            "legacy",
            "/synthetic/build",
            DeployOptions::default(),
        )
        .await
        .unwrap()
        .record;
        assert_eq!(legacy_again.id, legacy.id);
        assert_eq!(legacy_again.image, legacy.image);
        assert_eq!(legacy_again.hostname, legacy.hostname);
    }

    #[test]
    fn a_container_carries_its_identity_and_no_routing() {
        let labels = identity_labels("k3n8qz4v2x1p", "blog");
        assert!(
            labels
                .iter()
                .any(|(k, v)| k == "sf.app.id" && v == "k3n8qz4v2x1p")
        );
        assert!(
            labels
                .iter()
                .any(|(k, v)| k == "sf.app.name" && v == "blog")
        );
        assert!(
            !labels.iter().any(|(k, _)| k.starts_with("traefik.")),
            "routing belongs to the route table, not to a label a proxy reads"
        );
    }

    #[tokio::test]
    async fn changing_the_hostname_rewrites_the_route_and_keeps_the_container() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();

        let app = deploy_from_image(
            &store,
            &docker,
            &routes,
            "blog",
            "nginx:alpine",
            DeployOptions::default(),
        )
        .await
        .unwrap();
        let deploys_before = docker.deployed_apps().len();

        let updated = update_application(
            &store,
            &docker,
            &routes,
            &app.id,
            ApplicationUpdate {
                hostname: Some("writing.home.lan".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        assert_eq!(updated.status, STATUS_RUNNING);
        assert_eq!(
            docker.deployed_apps().len(),
            deploys_before,
            "a Hostname change must not recreate the container"
        );
        assert!(routes.get(&app.id).unwrap().answers_on("writing.home.lan"));
    }

    #[tokio::test]
    async fn an_image_application_listens_on_the_web_port_it_is_given() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();

        let pending = prepare_deploy_from_image(
            &store,
            "api",
            "ghcr.io/example/api:v1",
            Some(3000),
            DeployOptions::default(),
        )
        .await
        .unwrap();
        let app = finish_deploy(&store, &docker, &routes, pending)
            .await
            .unwrap();

        assert_eq!(app.web_port, Some(3000));
        let published = docker.apps.lock().unwrap().last().unwrap().ports.clone();
        assert!(published[0].ends_with(":3000"), "{published:?}");
    }

    #[tokio::test]
    async fn changing_the_web_port_recreates_the_container_on_the_new_port() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();

        let app = deploy_from_image(
            &store,
            &docker,
            &routes,
            "api",
            "ghcr.io/example/api:v1",
            DeployOptions::default(),
        )
        .await
        .unwrap();
        let updated = update_application(
            &store,
            &docker,
            &routes,
            &app.id,
            ApplicationUpdate {
                web_port: Some(3000),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        assert_eq!(updated.web_port, Some(3000));
        let published = docker.apps.lock().unwrap().last().unwrap().ports.clone();
        assert!(published[0].ends_with(":3000"), "{published:?}");
    }

    #[tokio::test]
    async fn an_alias_keeps_the_old_hostname_answering_after_a_hostname_change() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();

        let app = deploy_from_image(
            &store,
            &docker,
            &routes,
            "blog",
            "nginx:alpine",
            DeployOptions::default(),
        )
        .await
        .unwrap();

        update_application(
            &store,
            &docker,
            &routes,
            &app.id,
            ApplicationUpdate {
                hostname: Some("writing.home.lan".into()),
                aliases: Some(vec!["blog.home.lan".into()]),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // The old Hostname answers alongside the new one, so a rename
        // breaks no bookmark on the LAN.
        assert_eq!(
            routes.get(&app.id).unwrap().hostnames,
            ["writing.home.lan", "blog.home.lan"]
        );
    }

    #[tokio::test]
    async fn removing_an_application_takes_its_route_down() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();

        let app = deploy_from_image(
            &store,
            &docker,
            &routes,
            "blog",
            "nginx:alpine",
            DeployOptions::default(),
        )
        .await
        .unwrap();
        assert!(routes.get(&app.id).is_some());

        remove_application(&store, &docker, &routes, "blog", false)
            .await
            .unwrap();

        assert!(routes.get(&app.id).is_none());
    }

    #[tokio::test]
    async fn removing_with_its_data_deletes_what_only_it_used() {
        const STACK: &str = "services:\n  web:\n    image: nginx:alpine\n  cache:\n    image: redis:7\n    volumes:\n      - cache:/data\nvolumes:\n  cache: {}\n";
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        let pending = prepare_deploy_from_compose(
            &store,
            "stack",
            STACK,
            Some("web"),
            Some(80),
            DeployOptions::default(),
        )
        .await
        .unwrap();
        let stack = finish_deploy(&store, &docker, &routes, pending)
            .await
            .unwrap();
        // Another Application runs nginx too, so that image is not the stack's alone.
        deploy_from_image(
            &store,
            &docker,
            &routes,
            "other",
            "nginx:alpine",
            DeployOptions::default(),
        )
        .await
        .unwrap();
        assert!(
            !crate::deployments::history(&store, &stack.id)
                .await
                .unwrap()
                .is_empty()
        );

        remove_application(&store, &docker, &routes, "stack", true)
            .await
            .unwrap();

        assert_eq!(
            docker.volumes_removed.lock().unwrap().as_slice(),
            [project_name_for(&stack.id)]
        );
        let removed = docker.removed_images.lock().unwrap().clone();
        assert!(removed.contains(&"redis:7".to_string()), "{removed:?}");
        assert!(
            !removed.contains(&"nginx:alpine".to_string()),
            "{removed:?}"
        );
        assert!(
            crate::deployments::history(&store, &stack.id)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn removing_with_its_data_keeps_what_another_can_roll_back_to() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        deploy_from_image(
            &store,
            &docker,
            &routes,
            "blog",
            "redis:7",
            DeployOptions::default(),
        )
        .await
        .unwrap();
        let mut other = deploy_from_image(
            &store,
            &docker,
            &routes,
            "other",
            "redis:7",
            DeployOptions::default(),
        )
        .await
        .unwrap();
        // Docker knows redis:7 by the id the other's deployment recorded.
        let recorded = crate::deployments::history(&store, &other.id)
            .await
            .unwrap()[0]
            .images
            .values()
            .next()
            .unwrap()
            .clone();
        docker
            .images
            .lock()
            .unwrap()
            .insert("redis:7".into(), recorded);
        // The other Application moved on, but its history still holds redis:7.
        other.image = "redis:8".into();
        store.insert_application(&other).await.unwrap();

        remove_application(&store, &docker, &routes, "blog", true)
            .await
            .unwrap();

        let removed = docker.removed_images.lock().unwrap().clone();
        assert!(!removed.contains(&"redis:7".to_string()), "{removed:?}");
    }

    #[tokio::test]
    async fn removing_without_its_data_keeps_volumes_images_and_history() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        let app = deploy_from_image(
            &store,
            &docker,
            &routes,
            "blog",
            "nginx:alpine",
            DeployOptions::default(),
        )
        .await
        .unwrap();

        remove_application(&store, &docker, &routes, "blog", false)
            .await
            .unwrap();

        assert!(docker.volumes_removed.lock().unwrap().is_empty());
        assert!(docker.removed_images.lock().unwrap().is_empty());
        assert!(
            !crate::deployments::history(&store, &app.id)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn an_alias_another_application_already_answers_on_is_refused() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();

        deploy_from_image(
            &store,
            &docker,
            &routes,
            "blog",
            "nginx:alpine",
            DeployOptions::default(),
        )
        .await
        .unwrap();
        let shop = deploy_from_image(
            &store,
            &docker,
            &routes,
            "shop",
            "nginx:alpine",
            DeployOptions::default(),
        )
        .await
        .unwrap();

        let clash = update_application(
            &store,
            &docker,
            &routes,
            &shop.id,
            ApplicationUpdate {
                aliases: Some(vec!["blog.home.lan".into()]),
                ..Default::default()
            },
        )
        .await;

        assert!(matches!(
            clash,
            Err(DeployError::Route(crate::routes::RouteError::Conflict(_)))
        ));
    }

    const HERMES: &str = r#"
services:
  hermes:
    image: nousresearch/hermes-agent:latest
    command: gateway run
    ports:
      - "8642:8642"
      - "9119:9119"
    volumes:
      - ~/.hermes:/opt/data
    environment:
      - HERMES_DASHBOARD=1
"#;

    async fn deploy_hermes(
        store: &FakeStateStore,
        docker: &FakeDocker,
        routes: &FakeRoutes,
    ) -> ApplicationRecord {
        let pending = prepare_deploy_from_compose(
            store,
            "hermes",
            HERMES,
            None,
            Some(9119),
            DeployOptions::default(),
        )
        .await
        .unwrap();
        finish_deploy(store, docker, routes, pending).await.unwrap()
    }

    #[tokio::test]
    async fn a_compose_deploy_brings_the_project_up_named_after_the_application() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();

        let app = deploy_hermes(&store, &docker, &routes).await;

        assert_eq!(app.status, STATUS_RUNNING);
        assert_eq!(app.source, SOURCE_COMPOSE);
        assert_eq!(app.image, "nousresearch/hermes-agent:latest");
        // Left unsaid, the web service is the one that publishes a port; the
        // port was said, because 8642 is the gateway and 9119 the chat.
        assert_eq!(app.web_service.as_deref(), Some("hermes"));
        assert_eq!(app.web_port, Some(9119));

        let project = docker
            .project(&format!("sf-app-{}", app.id))
            .expect("the project was brought up");
        assert_eq!(
            project.containers,
            vec![("hermes".to_string(), format!("sf-app-{}-hermes", app.id))]
        );
        assert!(project.dir.ends_with(format!("apps/{}", app.id)));

        // The route points at the Host port the web service publishes, not
        // at a container the proxy has no network to reach.
        assert_eq!(
            routes.get(&app.id).unwrap().target,
            Some(SocketAddr::from((
                [127, 0, 0, 1],
                app.web_target_port.unwrap()
            )))
        );
    }

    #[tokio::test]
    async fn a_development_application_rename_recreates_its_hostname() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        let settings = DevelopmentApplication {
            image_id: "dev-image".into(),
            tag: "sf-img-dev-image:old".into(),
            command: "t3 serve --host 0.0.0.0 --port 3000".into(),
            web_port: 3000,
            persist_data: true,
        };

        let app = finish_deploy(
            &store,
            &docker,
            &routes,
            prepare_deploy_from_development(
                &store,
                "t3",
                settings.clone(),
                DeployOptions::default(),
            )
            .await
            .unwrap(),
        )
        .await
        .unwrap();
        let before = docker.project(&project_name_for(&app.id)).unwrap();
        let before_yaml: serde_yaml::Value = serde_yaml::from_str(&before.yaml).unwrap();
        assert_eq!(before_yaml["services"]["web"]["hostname"], "t3");

        let pending = prepare_update(
            &store,
            &app.id,
            ApplicationUpdate {
                name: Some("renamed".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(
            !pending.is_settled(),
            "renaming must recreate the development container"
        );
        let renamed = finish_deploy(&store, &docker, &routes, pending)
            .await
            .unwrap();
        assert_eq!(renamed.id, app.id);
        assert_eq!(renamed.development, Some(settings));
        let after = docker.project(&project_name_for(&app.id)).unwrap();
        let after_yaml: serde_yaml::Value = serde_yaml::from_str(&after.yaml).unwrap();
        assert_eq!(after_yaml["services"]["web"]["hostname"], "renamed");
    }

    #[tokio::test]
    async fn changing_a_development_port_updates_its_web_target() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        let settings = DevelopmentApplication {
            image_id: "dev-image".into(),
            tag: "sf-img-dev-image:old".into(),
            command: "t3 serve --host 0.0.0.0 --port 3000".into(),
            web_port: 3000,
            persist_data: true,
        };
        let app = finish_deploy(
            &store,
            &docker,
            &routes,
            prepare_deploy_from_development(&store, "t3", settings, DeployOptions::default())
                .await
                .unwrap(),
        )
        .await
        .unwrap();
        let updated_settings = DevelopmentApplication {
            web_port: 4000,
            ..app.development.clone().unwrap()
        };

        let updated = update_application(
            &store,
            &docker,
            &routes,
            &app.id,
            ApplicationUpdate {
                development: Some(updated_settings.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(updated.web_service.as_deref(), Some("web"));
        assert_eq!(updated.web_port, Some(4000));
        assert_eq!(updated.development, Some(updated_settings));
        let project = docker.project(&project_name_for(&app.id)).unwrap();
        let yaml: serde_yaml::Value = serde_yaml::from_str(&project.yaml).unwrap();
        let expected = crate::ports::publication(app.web_target_port.unwrap(), 4000);
        assert!(
            yaml["services"]["web"]["ports"]
                .as_sequence()
                .unwrap()
                .iter()
                .any(|port| port.as_str() == Some(expected.as_str()))
        );
    }

    #[tokio::test]
    async fn an_empty_web_service_means_the_default_one() {
        let store = initialized_store().await;

        let pending = prepare_deploy_from_compose(
            &store,
            "hermes",
            HERMES,
            Some(""),
            Some(9119),
            DeployOptions::default(),
        )
        .await
        .unwrap();

        assert_eq!(pending.record.web_service.as_deref(), Some("hermes"));
    }

    #[tokio::test]
    async fn a_compose_file_the_platform_will_not_run_is_refused_before_anything_is_recorded() {
        let store = initialized_store().await;

        let err = prepare_deploy_from_compose(
            &store,
            "hermes",
            "services:\n  hermes:\n    image: x\n    privileged: true\n",
            None,
            Some(80),
            DeployOptions::default(),
        )
        .await
        .unwrap_err();

        assert!(matches!(err, DeployError::InvalidCompose(_)));
        let report = ErrorReport::new(&err);
        assert_eq!(report.error, "invalid Compose definition");
        assert_eq!(
            report.caused_by,
            ["service 'hermes': 'privileged' is not supported"]
        );
        assert!(store.list_applications().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_compose_up_that_fails_leaves_the_application_on_record_with_the_reason() {
        let store = initialized_store().await;
        let docker = FakeDocker::failing_compose("Error response from daemon: manifest unknown");
        let routes = FakeRoutes::new();

        let pending = prepare_deploy_from_compose(
            &store,
            "hermes",
            HERMES,
            None,
            Some(9119),
            DeployOptions::default(),
        )
        .await
        .unwrap();
        let err = finish_deploy(&store, &docker, &routes, pending)
            .await
            .unwrap_err();
        assert!(matches!(err, DeployError::Docker(_)));

        let saved = store
            .find_application_by_name("hermes")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.status, STATUS_FAILED);
        assert_eq!(saved.compose.as_deref(), Some(HERMES));
        let report = saved.last_error.unwrap();
        assert!(
            report
                .caused_by
                .iter()
                .any(|c| c.contains("manifest unknown"))
        );
        assert!(
            routes.get(&saved.id).is_none(),
            "no route for a project that is not up"
        );
    }

    #[tokio::test]
    async fn a_restart_that_pulls_refreshes_registry_images_and_recreates_the_project() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        let compose = format!(
            "{HERMES}  tools:\n    image: sf-img-tools:abc\n  worker:\n    image: nousresearch/hermes-agent:latest\n"
        );
        let pending = prepare_deploy_from_compose(
            &store,
            "hermes",
            &compose,
            None,
            Some(9119),
            DeployOptions::default(),
        )
        .await
        .unwrap();
        let app = finish_deploy(&store, &docker, &routes, pending)
            .await
            .unwrap();
        let hermes = "nousresearch/hermes-agent:latest";
        docker
            .images
            .lock()
            .unwrap()
            .insert(hermes.into(), format!("sha256:{}", "a".repeat(64)));
        docker
            .registry
            .lock()
            .unwrap()
            .insert(hermes.into(), format!("sha256:{}", "b".repeat(64)));

        let (restarted, changes) = restart_application(&store, &docker, &routes, &app.id, true)
            .await
            .unwrap();

        assert_eq!(restarted.status, STATUS_RUNNING);
        // Once per image, and never an image the Host built itself.
        assert_eq!(docker.pulled.lock().unwrap().as_slice(), [hermes]);
        assert_eq!(
            changes,
            [crate::audit::Change {
                setting: hermes.into(),
                from: "sha256:aaaaaaaaaaaa".into(),
                to: "sha256:bbbbbbbbbbbb".into(),
            }]
        );
        assert_eq!(
            docker.recreated.lock().unwrap().as_slice(),
            [project_name_for(&app.id)]
        );
    }

    #[tokio::test]
    async fn a_redeploy_that_pulls_refreshes_the_images_even_with_nothing_edited() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        let app = deploy_hermes(&store, &docker, &routes).await;
        let hermes = "nousresearch/hermes-agent:latest";
        docker
            .registry
            .lock()
            .unwrap()
            .insert(hermes.into(), format!("sha256:{}", "d".repeat(64)));

        // Nothing edited and no pull: only the route, as before.
        let pending = prepare_update(&store, &app.id, ApplicationUpdate::default())
            .await
            .unwrap();
        assert!(pending.is_settled());

        let pending = prepare_update(
            &store,
            &app.id,
            ApplicationUpdate {
                pull: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(!pending.is_settled());
        let (redeployed, changes) = finish_deploy_reporting(&store, &docker, &routes, pending)
            .await
            .unwrap();

        assert_eq!(redeployed.status, STATUS_RUNNING);
        assert_eq!(docker.pulled.lock().unwrap().as_slice(), [hermes]);
        assert_eq!(changes[0].to, "sha256:dddddddddddd");
    }

    #[tokio::test]
    async fn a_restart_without_pull_restarts_what_is_there() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        let app = deploy_hermes(&store, &docker, &routes).await;

        let (_, changes) = restart_application(&store, &docker, &routes, &app.id, false)
            .await
            .unwrap();

        assert!(changes.is_empty());
        assert!(docker.pulled.lock().unwrap().is_empty());
        assert!(docker.recreated.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_pull_that_fails_leaves_the_application_running_as_it_was() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        let app = deploy_hermes(&store, &docker, &routes).await;
        let docker = FakeDocker {
            pull_failure: Some("Error response from daemon: toomanyrequests".into()),
            ..docker
        };

        let err = restart_application(&store, &docker, &routes, &app.id, true)
            .await
            .unwrap_err();

        assert!(
            ErrorReport::new(&err)
                .caused_by
                .iter()
                .any(|c| c.contains("toomanyrequests"))
        );
        assert!(docker.recreated.lock().unwrap().is_empty());
        let saved = store.get_application(&app.id).await.unwrap().unwrap();
        assert_eq!(saved.status, STATUS_RUNNING);
        assert!(saved.last_error.is_none());
    }

    #[tokio::test]
    async fn restarting_the_old_container_keeps_the_failed_deploy_retryable() {
        let store = initialized_store().await;
        let mut docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        let app = deploy_from_image(
            &store,
            &docker,
            &routes,
            "blog",
            "blog:v1",
            Default::default(),
        )
        .await
        .unwrap();
        docker.pull_failure = Some("manifest unknown".into());
        let update = ApplicationUpdate {
            image: Some("sf-img-missing".into()),
            ..Default::default()
        };
        update_application(&store, &docker, &routes, &app.id, update)
            .await
            .unwrap_err();
        let failure = get_application(&store, &app.id)
            .await
            .unwrap()
            .last_error
            .unwrap();
        for pull in [false, true] {
            let (app, changes) = restart_application(&store, &docker, &routes, &app.id, pull)
                .await
                .unwrap();
            assert!(changes.is_empty());
            assert_eq!(app.last_error.as_ref(), Some(&failure));
            assert!(routes.is_published(&app.id));
        }
        let retry = prepare_update(&store, &app.id, Default::default())
            .await
            .unwrap();
        assert!(!retry.is_settled());
    }

    #[tokio::test]
    async fn a_restart_render_error_keeps_only_a_running_project_routed() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        let app = deploy_hermes(&store, &docker, &routes).await;
        let update = ApplicationUpdate {
            compose: Some(HERMES.replace("DASHBOARD=1", "DASHBOARD=${REQUIRED:?required}")),
            ..Default::default()
        };
        update_application(&store, &docker, &routes, &app.id, update)
            .await
            .unwrap_err();
        for status in [STATUS_RUNNING, STATUS_FAILED] {
            if status == STATUS_FAILED {
                docker.exit_container(&containers_of(&app)[0].1, 1);
            }
            let error = restart_application(&store, &docker, &routes, &app.id, false)
                .await
                .unwrap_err();
            let saved = get_application(&store, &app.id).await.unwrap();
            assert_eq!(saved.status, status);
            assert_eq!(saved.last_error, Some(ErrorReport::new(&error)));
            assert_eq!(routes.is_published(&app.id), status == STATUS_RUNNING);
        }
    }

    #[tokio::test]
    async fn a_failed_candidate_only_service_does_not_take_the_old_project_down() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        let app = deploy_hermes(&store, &docker, &routes).await;
        let update = ApplicationUpdate {
            compose: Some(format!("{HERMES}  extra: {{image: extra}}\n")),
            ..Default::default()
        };
        let pending = prepare_update(&store, &app.id, update).await.unwrap();
        let previous = RunningWorkload::inspect(&store, &docker, &routes, &pending.record).await;
        let name = compose_app::container_name(&project_name_for(&app.id), "extra");
        docker.projects.lock().unwrap()[0]
            .containers
            .push(("extra".into(), name.clone()));
        docker.exit_container(&name, 1);
        record_failure(
            &store,
            &docker,
            &routes,
            &pending.record,
            previous,
            Some(ErrorReport::plain("extra exited")),
        )
        .await;
        let saved = get_application(&store, &app.id).await.unwrap();
        let serving = serving_definition(&store, &saved).await.unwrap();
        let services = service_states(&docker, &serving).await;
        assert_eq!(live_status(&saved, &services).0, STATUS_RUNNING);
        assert_eq!(services.len(), 1);
        assert_eq!(services[0].service, "hermes");
        assert!(routes.is_published(&app.id));
        assert!(
            RunningWorkload::inspect(&store, &docker, &routes, &saved)
                .await
                .is_some()
        );
    }

    #[tokio::test]
    async fn a_surviving_sidecar_cannot_hide_a_missing_previous_web_target() {
        let store = initialized_store().await;
        let mut docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        let pending = prepare_deploy_from_compose(
            &store,
            "blog",
            "services:\n  web: {image: blog}\n  db: {image: db}",
            Some("web"),
            Some(80),
            Default::default(),
        )
        .await
        .unwrap();
        let app = finish_deploy(&store, &docker, &routes, pending)
            .await
            .unwrap();
        docker.compose_failure = Some("manifest unknown".into());
        let update = ApplicationUpdate {
            compose: Some("services:\n  next: {image: missing}\n  db: {image: db}".into()),
            web_service: Some("next".into()),
            ..Default::default()
        };
        update_application(&store, &docker, &routes, &app.id, update)
            .await
            .unwrap_err();
        let saved = get_application(&store, &app.id).await.unwrap();
        assert_eq!(saved.status, STATUS_RUNNING);
        docker.projects.lock().unwrap()[0]
            .containers
            .retain(|(service, _)| service != "web");
        let serving = serving_definition(&store, &saved).await.unwrap();
        let services = service_states(&docker, &serving).await;
        let previous = RunningWorkload::inspect(&store, &docker, &routes, &saved).await;
        assert_eq!(live_status(&saved, &services).0, STATUS_FAILED);
        assert!(previous.is_none());
        assert!(
            services
                .iter()
                .any(|s| s.service == "web" && s.state == "missing")
        );
    }

    #[tokio::test]
    async fn a_failed_web_target_change_keeps_the_previous_service_visible_after_restart() {
        let store = initialized_store().await;
        let mut docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        let app = deploy_hermes(&store, &docker, &routes).await;
        let target = routes.get(&app.id).unwrap().target;
        docker.compose_failure = Some("manifest unknown".into());
        let update = ApplicationUpdate {
            hostname: Some("new.home.lan".into()),
            compose: Some("services:\n  web: {image: web:missing}".into()),
            web_service: Some("web".into()),
            web_port: Some(8080),
            ..Default::default()
        };
        update_application(&store, &docker, &routes, &app.id, update)
            .await
            .unwrap_err();
        let published = routes.get(&app.id).unwrap();
        assert_eq!(published.target, target);
        assert_eq!(published.hostnames, ["new.home.lan"]);
        let routes = FakeRoutes::new();
        reconcile(&store, &docker, &routes).await.unwrap();
        assert_eq!(routes.get(&app.id).unwrap(), published);
        let saved = get_application(&store, &app.id).await.unwrap();
        let serving = serving_definition(&store, &saved).await.unwrap();
        let services = service_states(&docker, &serving).await;
        assert_eq!(services[0].service, "hermes");
        let (status, error) = live_status(&saved, &services);
        assert_eq!(status, STATUS_RUNNING);
        assert!(error.is_some());
    }

    #[tokio::test]
    async fn a_missing_image_cannot_take_the_old_container_down_even_on_retry() {
        let store = initialized_store().await;
        let mut docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        let app = deploy_from_image(
            &store,
            &docker,
            &routes,
            "blog",
            "blog:v1",
            Default::default(),
        )
        .await
        .unwrap();
        let original = routes.get(&app.id).unwrap();
        docker.pull_failure = Some("manifest unknown".into());
        for update in [
            ApplicationUpdate {
                image: Some("blog:v2".into()),
                web_port: Some(8080),
                ..Default::default()
            },
            ApplicationUpdate::default(),
            ApplicationUpdate {
                name: Some("writing".into()),
                ..Default::default()
            },
        ] {
            update_application(&store, &docker, &routes, &app.id, update)
                .await
                .unwrap_err();
            let saved = get_application(&store, &app.id).await.unwrap();
            assert_eq!(saved.status, STATUS_RUNNING);
            assert_eq!(saved.image, "blog:v2");
            assert!(saved.last_error.is_some());
            assert_eq!(routes.get(&app.id).unwrap(), original);
            assert_eq!(docker.apps.lock().unwrap()[0].image, "blog:v1");
        }
        change_env(&store, &docker, &app.id, "TITLE", Some("Writing"))
            .await
            .unwrap();
        assert_eq!(
            docker.apps.lock().unwrap()[0].env,
            ["SELF_HOST_PROXY_IP=172.18.0.1"]
        );
        docker.pull_failure = None;
        let deployed = update_application(&store, &docker, &routes, &app.id, Default::default())
            .await
            .unwrap();
        assert!(deployed.last_error.is_none());
        let apps = docker.apps.lock().unwrap();
        assert_eq!(apps[0].image, "blog:v2");
        assert_eq!(
            apps[0].env,
            ["TITLE=Writing", "SELF_HOST_PROXY_IP=172.18.0.1"]
        );
    }

    #[tokio::test]
    async fn a_partly_replaced_project_stays_unrouted_on_an_early_retry_failure() {
        let store = initialized_store().await;
        let mut docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        let pending = prepare_deploy_from_compose(
            &store,
            "blog",
            "services:\n  web: {image: blog}\n  db: {image: db}",
            Some("web"),
            Some(80),
            Default::default(),
        )
        .await
        .unwrap();
        let app = finish_deploy(&store, &docker, &routes, pending)
            .await
            .unwrap();
        let previous = RunningWorkload::inspect(&store, &docker, &routes, &app).await;
        assert!(previous.is_some());
        let db = compose_app::container_name(&project_name_for(&app.id), "db");
        *docker.instances.lock().unwrap().get_mut(&db).unwrap() += 1;
        record_failure(
            &store,
            &docker,
            &routes,
            &app,
            previous,
            Some(ErrorReport::plain("partial replacement")),
        )
        .await;
        assert!(routes.get(&app.id).is_none());
        docker.compose_failure = Some("manifest unknown".into());
        update_application(&store, &docker, &routes, &app.id, Default::default())
            .await
            .unwrap_err();
        assert_eq!(
            get_application(&store, &app.id).await.unwrap().status,
            STATUS_FAILED
        );
        assert!(routes.get(&app.id).is_none());
    }

    #[tokio::test]
    async fn a_restart_that_pulls_replaces_a_single_container() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        let pending = prepare_deploy_from_image(
            &store,
            "blog",
            "nginx:alpine",
            None,
            DeployOptions::default(),
        )
        .await
        .unwrap();
        let app = finish_deploy(&store, &docker, &routes, pending)
            .await
            .unwrap();
        docker.images.lock().unwrap().remove("nginx:alpine");
        docker
            .registry
            .lock()
            .unwrap()
            .insert("nginx:alpine".into(), format!("sha256:{}", "c".repeat(64)));

        let (restarted, changes) = restart_application(&store, &docker, &routes, &app.id, true)
            .await
            .unwrap();

        assert_eq!(restarted.status, STATUS_RUNNING);
        assert_eq!(changes[0].from, "none");
        assert_eq!(changes[0].to, "sha256:cccccccccccc");
        assert_eq!(docker.deployed_apps(), [container_name_for(&app.id)]);
    }

    #[tokio::test]
    async fn stopping_needs_no_variables_the_definition_requires() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        let app = deploy_hermes(&store, &docker, &routes).await;
        let container = format!("sf-app-{}-hermes", app.id);
        // A required Variable the Operator has not set yet, as a failed first
        // deploy of a Git Compose Application leaves it.
        let mut broken = store.get_application(&app.id).await.unwrap().unwrap();
        broken.compose = Some(broken.compose.unwrap().replacen(
            "- HERMES_DASHBOARD=1",
            "- HERMES_DASHBOARD=1\n      - DATABASE_URL=${DATABASE_URL:?set it}",
            1,
        ));
        store.delete_application(&app.id).await.unwrap();
        store.insert_application(&broken).await.unwrap();
        assert!(project_for(&store, &broken).await.is_err());

        let stopped = stop_application(&store, &docker, &routes, &app.id)
            .await
            .unwrap();
        assert_eq!(stopped.status, STATUS_STOPPED);
        assert_eq!(
            docker
                .container_state(&container)
                .await
                .unwrap()
                .unwrap()
                .status,
            "exited"
        );
    }

    #[tokio::test]
    async fn stopping_takes_the_route_down_and_starting_puts_it_back() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        let app = deploy_hermes(&store, &docker, &routes).await;
        let container = format!("sf-app-{}-hermes", app.id);

        let stopped = stop_application(&store, &docker, &routes, &app.id)
            .await
            .unwrap();
        assert_eq!(stopped.status, STATUS_STOPPED);
        assert!(routes.get(&app.id).is_none());
        assert_eq!(
            docker
                .container_state(&container)
                .await
                .unwrap()
                .unwrap()
                .status,
            "exited"
        );

        let started = start_application(&store, &docker, &routes, &app.id)
            .await
            .unwrap();
        assert_eq!(started.status, STATUS_RUNNING);
        assert!(routes.get(&app.id).is_some());
        assert_eq!(
            docker
                .container_state(&container)
                .await
                .unwrap()
                .unwrap()
                .status,
            "running"
        );

        // A stopped Application stays stopped across a Platform restart: its
        // route is withdrawn again, not republished.
        stop_application(&store, &docker, &routes, &app.id)
            .await
            .unwrap();
        reconcile(&store, &docker, &routes).await.unwrap();
        assert!(routes.get(&app.id).is_none());
        assert_eq!(
            store
                .get_application(&app.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            STATUS_STOPPED
        );
    }

    #[tokio::test]
    async fn a_service_that_fell_over_shows_as_failed_with_its_exit_code() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        let app = deploy_hermes(&store, &docker, &routes).await;

        // The row says running: the deploy itself went fine.
        docker.exit_container(&format!("sf-app-{}-hermes", app.id), 1);

        let services = service_states(&docker, &app).await;
        assert_eq!(services.len(), 1);
        assert_eq!(services[0].service, "hermes");
        assert_eq!(services[0].state, "exited");
        assert_eq!(services[0].exit_code, Some(1));

        let (status, reason) = live_status(&app, &services);
        assert_eq!(status, STATUS_FAILED);
        let reason = reason.unwrap();
        assert_eq!(reason.error, "the Application is not running");
        assert_eq!(
            reason.caused_by,
            ["service 'hermes' exited with code 1 after 3 restarts"]
        );
        // The row itself is untouched: this is Docker's word, not the deploy's.
        assert_eq!(
            store
                .get_application(&app.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            STATUS_RUNNING
        );
    }

    #[tokio::test]
    async fn changing_the_compose_file_brings_the_project_up_again() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        let app = deploy_hermes(&store, &docker, &routes).await;

        let edited = HERMES.replace(
            "HERMES_DASHBOARD=1",
            "HERMES_DASHBOARD=1\n      - HERMES_DASHBOARD_BASIC_AUTH_USERNAME=operator",
        );
        let updated = update_application(
            &store,
            &docker,
            &routes,
            &app.id,
            ApplicationUpdate {
                compose: Some(edited.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        assert_eq!(updated.status, STATUS_RUNNING);
        assert_eq!(updated.compose.as_deref(), Some(edited.as_str()));
        let project = docker.project(&format!("sf-app-{}", app.id)).unwrap();
        assert!(
            project
                .yaml
                .contains("HERMES_DASHBOARD_BASIC_AUTH_USERNAME: operator")
        );
    }

    #[tokio::test]
    async fn changing_only_the_web_port_rewrites_the_route_without_docker() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        let app = deploy_hermes(&store, &docker, &routes).await;
        let before = docker.project(&format!("sf-app-{}", app.id)).unwrap();

        let pending = prepare_update(
            &store,
            &app.id,
            ApplicationUpdate {
                web_port: Some(8642),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(pending.is_settled());
        finish_deploy(&store, &docker, &routes, pending)
            .await
            .unwrap();

        assert_eq!(
            routes.get(&app.id).unwrap().target,
            Some(SocketAddr::from((
                [127, 0, 0, 1],
                app.web_target_port.unwrap()
            )))
        );
        assert_eq!(
            docker.project(&format!("sf-app-{}", app.id)).unwrap(),
            before
        );
    }

    /// A new Application gets its Variables by reference (ADR-0030): one the
    /// file never names stays out of every service.
    #[tokio::test]
    async fn a_variable_the_file_never_names_stays_out_of_a_referenced_project() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        let app = deploy_hermes(&store, &docker, &routes).await;
        assert_eq!(app.variable_delivery, VariableDelivery::Referenced);

        set_env(&store, &docker, "hermes", "OPENROUTER_API_KEY", "sk-test")
            .await
            .unwrap();

        let project = docker.project(&format!("sf-app-{}", app.id)).unwrap();
        assert!(
            !project.yaml.contains("OPENROUTER_API_KEY"),
            "{}",
            project.yaml
        );
        assert!(
            project.yaml.contains("HERMES_DASHBOARD: '1'"),
            "{}",
            project.yaml
        );
    }

    #[tokio::test]
    async fn a_variable_the_file_references_reaches_only_that_service() {
        const TWO_SERVICES: &str = "services:\n  web:\n    image: nginx\n    ports:\n      - \"8080:80\"\n    environment:\n      - OPENROUTER_API_KEY\n      - MODEL=${MODEL:-default-model}\n  side:\n    image: alpine\n";
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        let pending = prepare_deploy_from_compose(
            &store,
            "vars",
            TWO_SERVICES,
            None,
            Some(80),
            DeployOptions::default(),
        )
        .await
        .unwrap();
        let app = finish_deploy(&store, &docker, &routes, pending)
            .await
            .unwrap();

        set_env(&store, &docker, "vars", "OPENROUTER_API_KEY", "sk-test")
            .await
            .unwrap();
        set_env(&store, &docker, "vars", "MODEL", "a$b")
            .await
            .unwrap();

        let project = docker.project(&format!("sf-app-{}", app.id)).unwrap();
        let doc: serde_yaml::Value = serde_yaml::from_str(&project.yaml).unwrap();
        assert_eq!(
            doc["services"]["web"]["environment"]["OPENROUTER_API_KEY"],
            "sk-test"
        );
        // Resolved by the Platform, and written so `docker compose` leaves
        // the dollar alone.
        assert_eq!(doc["services"]["web"]["environment"]["MODEL"], "a$$b");
        let side = doc["services"]["side"]["environment"].as_mapping().unwrap();
        assert_eq!(side.len(), 1);
        assert_eq!(side[compose_app::PROXY_IP], "172.18.0.1");
    }

    /// An Application kept on broadcast delivery still gets every Variable
    /// on every service, the way it did before ADR-0030.
    #[tokio::test]
    async fn an_application_kept_on_broadcast_still_gets_every_variable() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        let pending = prepare_deploy_from_compose(
            &store,
            "hermes",
            HERMES,
            None,
            Some(9119),
            DeployOptions {
                variable_delivery: Some(VariableDelivery::Broadcast),
                ..DeployOptions::default()
            },
        )
        .await
        .unwrap();
        let app = finish_deploy(&store, &docker, &routes, pending)
            .await
            .unwrap();

        set_env(&store, &docker, "hermes", "OPENROUTER_API_KEY", "sk-test")
            .await
            .unwrap();

        let project = docker.project(&format!("sf-app-{}", app.id)).unwrap();
        assert!(project.yaml.contains("OPENROUTER_API_KEY: sk-test"));
    }

    /// `${VAR:?}` is checked when the project is about to run, not when the
    /// file is saved, so the Operator can save first and set the Variable
    /// after. Until then the deploy fails with the Variable's name.
    #[tokio::test]
    async fn a_required_variable_is_checked_when_the_project_runs_not_when_the_file_is_saved() {
        const REQUIRED: &str = "services:\n  web:\n    image: nginx\n    environment:\n      TOKEN: ${TOKEN:?set TOKEN first}\n";
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();

        let pending = prepare_deploy_from_compose(
            &store,
            "gate",
            REQUIRED,
            None,
            Some(80),
            DeployOptions::default(),
        )
        .await
        .expect("saving the file does not need the Variable");
        let id = pending.record.id.clone();

        let error = finish_deploy(&store, &docker, &routes, pending)
            .await
            .unwrap_err();
        let report = ErrorReport::new(&error);
        assert!(
            report.caused_by.iter().any(|c| c.contains("TOKEN")),
            "{report}"
        );
        let failed = store.get_application(&id).await.unwrap().unwrap();
        assert_eq!(failed.status, STATUS_FAILED);
        assert!(docker.project(&format!("sf-app-{id}")).is_none());

        // On the failed Application, Variables only save, one at a time,
        // and Retry is what deploys it.
        set_env(&store, &docker, "gate", "OTHER", "x")
            .await
            .expect("a Variable saves while another required one is missing");
        set_env(&store, &docker, "gate", "TOKEN", "change-me")
            .await
            .unwrap();
        assert!(docker.project(&format!("sf-app-{id}")).is_none());

        let retried =
            update_application(&store, &docker, &routes, &id, ApplicationUpdate::default())
                .await
                .unwrap();
        assert_eq!(retried.status, STATUS_RUNNING, "{:?}", retried.last_error);
        let project = docker.project(&format!("sf-app-{id}")).unwrap();
        assert!(
            project.yaml.contains("TOKEN: change-me"),
            "{}",
            project.yaml
        );
    }

    #[tokio::test]
    async fn removing_a_compose_application_takes_the_project_down() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        let app = deploy_hermes(&store, &docker, &routes).await;

        remove_application(&store, &docker, &routes, "hermes", false)
            .await
            .unwrap();

        assert!(docker.project(&format!("sf-app-{}", app.id)).is_none());
        assert!(routes.get(&app.id).is_none());
        assert!(store.get_application(&app.id).await.unwrap().is_none());
    }

    #[test]
    fn validate_hostname_rejects_anything_that_is_not_a_hostname() {
        assert!(validate_hostname("blog.home.lan`) || Host(`admin.home.lan").is_err());
    }

    #[test]
    fn validate_app_name_preserves_human_names() {
        for name in [
            "Blog",
            "T3 Code",
            "Produção / API #1",
            "数据库",
            "  Name  ",
            ".",
            "..",
        ] {
            assert!(validate_app_name(name).is_ok(), "{name:?}");
        }
        assert!(validate_app_name(&"界".repeat(63)).is_ok());
        assert!(validate_app_name(&"界".repeat(64)).is_err());
        for name in ["", " \u{2003} ", "line\nbreak", "tab\tname", "null\0name"] {
            assert!(validate_app_name(name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn validate_app_name_accepts_simple_name() {
        assert!(validate_app_name("blog").is_ok());
    }

    /// A Compose file with nothing to route to: a worker.
    const WORKER: &str = "services:\n  worker:\n    image: alpine\n    command: sleep infinity\n";

    fn unpublished() -> DeployOptions {
        DeployOptions {
            publication: Some(Publication::Unpublished),
            ..Default::default()
        }
    }

    fn native() -> Runtime {
        Runtime::Native(crate::store::NativeDefinition {
            account: "sf-app-api".into(),
            command: vec!["/opt/api/bin/serve".into()],
            build: vec![],
            worker: None,
            working_dir: None,
            port: Some(8080),
            replicas: 1,
            limits: Default::default(),
            recipe: Default::default(),
        })
    }

    #[tokio::test]
    async fn an_unpublished_compose_deploy_has_no_hostname_no_port_and_no_route() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        // The Operator already answers on the name the Application would
        // have taken. An unpublished one takes nothing from the Zone.
        crate::collection::RECORDS
            .upsert(
                &store,
                &crate::dns_records::Record {
                    name: "worker".into(),
                    record_type: crate::dns_records::RecordType::A,
                    value: std::net::Ipv4Addr::new(192, 0, 2, 30),
                    ttl: crate::dns_records::TTL,
                    description: None,
                    owner: crate::dns_records::Owner::Operator,
                },
            )
            .await
            .unwrap();

        let pending =
            prepare_deploy_from_compose(&store, "worker", WORKER, None, None, unpublished())
                .await
                .unwrap();
        assert_eq!(pending.record.publication, Publication::Unpublished);
        assert_eq!(pending.record.hostname, "");
        assert!(pending.record.aliases.is_empty());
        assert_eq!(pending.record.web_service, None);
        assert_eq!(pending.record.web_port, None);
        assert_eq!(pending.record.web_target_port, None);
        assert_eq!(pending.record.image, "alpine");
        assert_eq!(pending.record.runtime, Runtime::Container);
        assert_eq!(
            pending.record.variable_delivery,
            VariableDelivery::Referenced
        );

        let app = finish_deploy(&store, &docker, &routes, pending)
            .await
            .unwrap();
        assert_eq!(app.status, STATUS_RUNNING);
        assert_eq!(
            routes.get(&app.id),
            None,
            "nothing routes to an unpublished Application"
        );
        let project = docker.project(&project_name_for(&app.id)).unwrap();
        assert!(
            !project.yaml.contains("127.0.0.1:"),
            "no loopback publication in the project:\n{}",
            project.yaml
        );

        // A restart neither gives it a port nor a route.
        reconcile(&store, &docker, &routes).await.unwrap();
        let after = store.get_application(&app.id).await.unwrap().unwrap();
        assert_eq!(after.status, STATUS_RUNNING);
        assert_eq!(after.web_target_port, None);
        assert_eq!(routes.get(&app.id), None);
    }

    #[tokio::test]
    async fn an_unpublished_image_deploy_publishes_no_port_and_no_route() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();

        let app = deploy_from_image(&store, &docker, &routes, "worker", "alpine", unpublished())
            .await
            .unwrap();

        assert_eq!(app.status, STATUS_RUNNING);
        assert_eq!(app.hostname, "");
        assert_eq!(app.web_target_port, None);
        assert_eq!(routes.get(&app.id), None);
        let containers = docker.apps.lock().unwrap();
        assert!(containers[0].ports.is_empty(), "{:?}", containers[0].ports);
    }

    #[tokio::test]
    async fn an_unpublished_application_refuses_a_hostname_an_alias_or_a_web_target() {
        let store = initialized_store().await;
        let expected = "invalid Application Hostname: an unpublished Application has no Hostname";

        let with_hostname = DeployOptions {
            hostname: Some("worker.home.lan".into()),
            ..unpublished()
        };
        let err = prepare_deploy_from_image(&store, "worker", "alpine", None, with_hostname)
            .await
            .unwrap_err();
        assert!(matches!(err, DeployError::InvalidHostname(_)), "{err}");
        assert_eq!(err.to_string(), expected);

        let with_alias = DeployOptions {
            aliases: Some(vec!["jobs.home.lan".into()]),
            ..unpublished()
        };
        let err = prepare_deploy_from_image(&store, "worker", "alpine", None, with_alias)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), expected);

        let err = prepare_deploy_from_compose(
            &store,
            "worker",
            WORKER,
            Some("worker"),
            None,
            unpublished(),
        )
        .await
        .unwrap_err();
        assert_eq!(err.to_string(), expected);

        let err =
            prepare_deploy_from_compose(&store, "worker", WORKER, None, Some(8080), unpublished())
                .await
                .unwrap_err();
        assert_eq!(err.to_string(), expected);

        assert!(store.list_applications().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_native_runtime_is_refused_before_anything_is_recorded() {
        let store = initialized_store().await;
        let options = DeployOptions {
            runtime: Some(native()),
            ..Default::default()
        };

        let err = prepare_deploy_from_image(&store, "api", "alpine", None, options)
            .await
            .unwrap_err();

        assert!(matches!(err, DeployError::NativeUnavailable), "{err}");
        assert_eq!(
            err.to_string(),
            "native execution is not available yet; the Application runtime must be container"
        );
        assert!(store.list_applications().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn retrying_a_failed_native_application_redeploys_saved_configuration() {
        let store = initialized_store().await;
        let pending = prepare_deploy_native(
            &store,
            "api",
            DeployOptions {
                runtime: Some(Runtime::Native(
                    serde_json::from_value(serde_json::json!({
                        "command": ["/opt/api/bin/serve"],
                        "port": 8080
                    }))
                    .unwrap(),
                )),
                ..Default::default()
            },
            Vec::new(),
        )
        .await
        .unwrap();
        let id = pending.record.id;
        store
            .set_application_outcome(
                &id,
                STATUS_FAILED,
                Some(ErrorReport::plain("native supervision was unavailable")),
            )
            .await
            .unwrap();

        let retry = prepare_update(&store, &id, ApplicationUpdate::default())
            .await
            .unwrap();

        assert_eq!(retry.native_intent(), Some(true));
        assert_eq!(retry.record.status, STATUS_PENDING);
        assert_eq!(retry.record.last_error, None);
    }

    #[tokio::test]
    async fn a_native_application_cannot_become_external() {
        let store = initialized_store().await;
        let pending = prepare_deploy_native(
            &store,
            "api",
            DeployOptions {
                runtime: Some(Runtime::Native(
                    serde_json::from_value(serde_json::json!({
                        "command": ["/opt/api/bin/serve"],
                        "port": 8080
                    }))
                    .unwrap(),
                )),
                ..Default::default()
            },
            Vec::new(),
        )
        .await
        .unwrap();

        let err = prepare_update(
            &store,
            &pending.record.id,
            ApplicationUpdate {
                runtime: Some(Runtime::External(crate::store::ExternalDefinition {
                    upstream: "https://192.168.1.1".into(),
                    pin: None,
                })),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "invalid native Application: Application Runtime cannot be changed"
        );
    }

    #[tokio::test]
    async fn publication_is_fixed_at_creation_and_the_runtime_stays_container() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        let app = deploy_from_image(
            &store,
            &docker,
            &routes,
            "blog",
            "nginx:alpine",
            DeployOptions::default(),
        )
        .await
        .unwrap();

        let err = prepare_update(
            &store,
            &app.id,
            ApplicationUpdate {
                publication: Some(Publication::Unpublished),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(err, DeployError::PublicationFixed), "{err}");
        assert_eq!(
            err.to_string(),
            "publication cannot be changed after creation yet"
        );

        // A deploy under the same name is a redeploy, and keeps the row's.
        let err = prepare_deploy_from_image(&store, "blog", "nginx:alpine", None, unpublished())
            .await
            .unwrap_err();
        assert!(matches!(err, DeployError::PublicationFixed), "{err}");

        // Saying the same thing again changes nothing.
        let pending = prepare_update(
            &store,
            &app.id,
            ApplicationUpdate {
                publication: Some(Publication::Web),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(pending.is_settled());
        assert_eq!(pending.record.publication, Publication::Web);

        let err = prepare_update(
            &store,
            &app.id,
            ApplicationUpdate {
                runtime: Some(native()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(err, DeployError::InvalidNative(_)), "{err}");
        let saved = store.get_application(&app.id).await.unwrap().unwrap();
        assert_eq!(saved.runtime, Runtime::Container);
        assert_eq!(saved.publication, Publication::Web);
        assert_eq!(saved.status, STATUS_RUNNING);
    }

    #[tokio::test]
    async fn changing_variable_delivery_on_a_compose_application_reaches_docker() {
        let store = initialized_store().await;
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();
        let app = deploy_hermes(&store, &docker, &routes).await;
        assert_eq!(app.variable_delivery, VariableDelivery::Referenced);

        let pending = prepare_update(
            &store,
            &app.id,
            ApplicationUpdate {
                variable_delivery: Some(VariableDelivery::Broadcast),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(
            !pending.is_settled(),
            "the rendered project changes with the delivery"
        );
        assert_eq!(
            pending.record.variable_delivery,
            VariableDelivery::Broadcast
        );
        let switched = finish_deploy(&store, &docker, &routes, pending)
            .await
            .unwrap();
        assert_eq!(switched.variable_delivery, VariableDelivery::Broadcast);

        // Saying what the row already says is a route rewrite at most.
        let same = prepare_update(
            &store,
            &app.id,
            ApplicationUpdate {
                variable_delivery: Some(VariableDelivery::Broadcast),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(same.is_settled());
    }

    #[tokio::test]
    async fn reviewed_git_updates_reject_stale_previews_before_checkout() {
        let store = initialized_store().await;
        let source: crate::source::GitSource = serde_json::from_value(serde_json::json!({
            "repository": "https://example.invalid/fixture.git", "git_ref": "main"
        }))
        .unwrap();
        let pending = prepare_git_create(
            &store,
            "reviewed-worker",
            source.clone(),
            None,
            None,
            DeployOptions {
                publication: Some(Publication::Unpublished),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let first = "1".repeat(40);
        let second = "2".repeat(40);
        let third = "3".repeat(40);
        let mut current = pending.record;
        current.status = STATUS_RUNNING.into();
        current.git_build = Some(crate::source::GitBuild {
            revision: first.clone(),
            images: Default::default(),
            status: "completed".into(),
            native_release: None,
        });
        store.insert_application(&current).await.unwrap();
        let candidate = prepare_git_update_reviewed(
            &store,
            current.clone(),
            source.clone(),
            true,
            ApplicationUpdate::default(),
            Some(second.clone()),
            Some(first.clone()),
        )
        .await
        .unwrap();
        assert!(
            candidate.source.revision.is_none(),
            "a reviewed commit is transient"
        );
        assert_eq!(candidate.source_revision.as_deref(), Some(second.as_str()));
        let mut old_task = serde_json::to_value(&candidate).unwrap();
        old_task.as_object_mut().unwrap().remove("source_revision");
        old_task
            .as_object_mut()
            .unwrap()
            .remove("expected_git_revision");
        let recovered: PendingGitDeploy = serde_json::from_value(old_task).unwrap();
        assert!(recovered.source_revision.is_none());
        assert!(recovered.expected_git_revision.is_none());
        let mut advanced = current.clone();
        advanced.git_build.as_mut().unwrap().revision = third.clone();
        store.insert_application(&advanced).await.unwrap();
        assert!(
            prepare_git_update_reviewed(
                &store,
                current,
                source,
                true,
                ApplicationUpdate::default(),
                Some(second),
                Some(first)
            )
            .await
            .is_err()
        );
        let docker = FakeDocker::new();
        assert!(
            finish_git_deploy(
                &store,
                &docker,
                &FakeRoutes::new(),
                candidate,
                Default::default()
            )
            .await
            .is_err()
        );
        assert!(docker.built.lock().unwrap().is_empty());
        assert_eq!(
            store.get_application(&advanced.id).await.unwrap().unwrap(),
            advanced
        );
    }

    #[tokio::test]
    async fn reviewed_git_create_rejects_conflicting_explicit_pins_without_recording() {
        let store = initialized_store().await;
        let source: crate::source::GitSource = serde_json::from_value(serde_json::json!({
            "repository": "https://example.invalid/fixture.git", "revision": "1".repeat(40)
        }))
        .unwrap();
        assert!(
            prepare_git_create_reviewed(
                &store,
                "conflicting-pin",
                source,
                None,
                None,
                DeployOptions {
                    publication: Some(Publication::Unpublished),
                    ..Default::default()
                },
                Some("2".repeat(40))
            )
            .await
            .is_err()
        );
        assert!(store.list_applications().await.unwrap().is_empty());
    }
}
