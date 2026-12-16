//! Managed PostgreSQL remains an unpublished container Application (ADR-0029).

pub(crate) mod api;
pub(crate) mod backups;
pub(crate) mod backups_api;
mod progress;
#[cfg(test)]
mod progress_tests;
pub mod runtime;
pub(crate) mod storage;
#[cfg(test)]
mod test_runtime;
pub(crate) mod uploads;

use std::{
    collections::{BTreeSet, HashMap},
    path::PathBuf,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::{
    AppState, apps, audit,
    collection::{Collection, Keyed},
    compose_app::{PublishedTarget, WebTarget},
    docker::DockerRuntime,
    error::ErrorReport,
    store::{ApplicationRecord, NetworkPolicy, Publication, Runtime, StateStore, StoreError},
    tasks,
};

pub const MAJORS: [u16; 4] = [16, 17, 18, 19];
const ADMIN: &str = "sf_admin";
const PASSWORD: &str = "SF_POSTGRES_PASSWORD";
pub(crate) const DATABASE_KIND: &str = "managed-postgres";
pub(crate) static DATABASES: Collection<Database> = Collection::new(DATABASE_KIND);
pub(crate) static CONNECTIONS: Collection<Connection> = Collection::new("postgres-connection");
pub(crate) static CONNECTION_WRITE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
pub(crate) static IMPORTS: Collection<Import> = Collection::new("postgres-import");
pub(crate) static STANDALONE: Collection<StandaloneDatabase> =
    Collection::new("postgres-standalone-database");
/// Counts what a database holds: tables, views, sequences and the like.
const RELATION_COUNT: &str = "SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname NOT IN ('pg_catalog','information_schema') AND n.nspname NOT LIKE 'pg_toast%' AND c.relkind IN ('r','p','v','m','S','f');";

/// What a database dump is, as pg_dump writes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ArchiveFormat {
    /// `pg_dump --format=custom`.
    Custom,
    /// `pg_dump --format=tar`.
    Tar,
    /// `pg_dump --format=directory`: a directory with a `toc.dat`.
    Directory,
    /// `pg_dump --format=plain`: SQL text, run with psql.
    Sql,
}

impl ArchiveFormat {
    /// What `path` looks like, or None when it is none of them for sure.
    pub fn detect(path: &std::path::Path) -> Option<Self> {
        if path.is_dir() {
            return path.join("toc.dat").is_file().then_some(Self::Directory);
        }
        if !path.is_file() {
            return None;
        }
        use std::io::Read;
        let mut head = vec![0u8; 512];
        let read = std::fs::File::open(path)
            .and_then(|mut file| file.read(&mut head))
            .ok()?;
        Self::detect_bytes(&head[..read])
    }

    /// The same from a file's first 512 bytes.
    pub fn detect_bytes(head: &[u8]) -> Option<Self> {
        if head.starts_with(b"PGDMP") {
            Some(Self::Custom)
        } else if head.get(257..262) == Some(b"ustar") {
            Some(Self::Tar)
        } else if !head.is_empty()
            && !head.contains(&0)
            && std::str::from_utf8(head).is_ok_and(|text| {
                let text = text.trim_start();
                text.starts_with("--") || text.starts_with("SET ") || text.starts_with("CREATE ")
            })
        {
            Some(Self::Sql)
        } else {
            None
        }
    }
}
/// The most imports a database remembers; older ones are forgotten.
const IMPORTS_KEPT: usize = 50;

/// How long a measurement of the volumes answers for.
const VOLUME_SIZES_MAX_AGE: Duration = Duration::from_secs(60);

/// How big each Docker volume was when last measured. Measuring walks every
/// volume, so a database screen polling every few seconds reads the last
/// answer, and an answer older than a minute is refreshed behind it.
#[derive(Default)]
pub(crate) struct VolumeSizes {
    measured: tokio::sync::Mutex<MeasuredVolumes>,
}

#[derive(Default)]
struct MeasuredVolumes {
    at: Option<Instant>,
    sizes: HashMap<String, u64>,
    refreshing: bool,
}

impl VolumeSizes {
    /// The bytes `volume` held at the last measurement, or `None` when Docker
    /// did not say. The first call measures; later ones never wait for Docker.
    pub(crate) async fn of(
        self: &Arc<Self>,
        docker: &Arc<dyn DockerRuntime>,
        volume: &str,
    ) -> Option<u64> {
        let mut measured = self.measured.lock().await;
        match measured.at {
            None => {
                measured.sizes = docker.volume_sizes().await.unwrap_or_default();
                measured.at = Some(Instant::now());
            }
            Some(at) if at.elapsed() > VOLUME_SIZES_MAX_AGE && !measured.refreshing => {
                measured.refreshing = true;
                let (cache, docker) = (self.clone(), docker.clone());
                tokio::spawn(async move {
                    let sizes = docker.volume_sizes().await.unwrap_or_default();
                    let mut measured = cache.measured.lock().await;
                    *measured = MeasuredVolumes {
                        at: Some(Instant::now()),
                        sizes,
                        refreshing: false,
                    };
                });
            }
            Some(_) => {}
        }
        measured.sizes.get(volume).copied()
    }
}

type DatabaseLocks = std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>;
static DATABASE_LOCKS: OnceLock<DatabaseLocks> = OnceLock::new();

async fn lock_database(id: &str) -> tokio::sync::OwnedMutexGuard<()> {
    let lock = DATABASE_LOCKS
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .entry(id.into())
        .or_default()
        .clone();
    lock.lock_owned().await
}

/// Provider start/stop/restart and connection/import work share this lock.
pub(crate) async fn lock_if_managed(
    store: &impl StateStore,
    id: &str,
) -> Result<Option<tokio::sync::OwnedMutexGuard<()>>, StoreError> {
    if DATABASES.exists(store, id).await? {
        Ok(Some(lock_database(id).await))
    } else {
        Ok(None)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Database {
    pub application_id: String,
    pub major: u16,
    pub volume: String,
    pub native_port: Option<u16>,
    /// The custom image this server was created from, by its stable id. The
    /// official image when there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_image: Option<String>,
}
impl Keyed for Database {
    fn key(&self) -> String {
        self.application_id.clone()
    }
}

/// A connection's password is private state, never response metadata.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Connection {
    pub id: String,
    pub database_application_id: String,
    pub consumer_application_id: String,
    pub variable: String,
    pub database: String,
    pub role: String,
    pub password: String,
    pub status: String,
    /// Written only after PostgreSQL confirms NOLOGIN and session termination.
    #[serde(default)]
    pub sql_revoked: bool,
    pub native: bool,
    pub task_id: Option<String>,
    pub imported_tables: Option<u64>,
    /// The NOLOGIN role that owns `database` when this connection was given
    /// an existing one; its own role is a member. Empty until the Connect
    /// Task reads it from the server. None means its own role created and
    /// owns the database, as every connection did before the choice existed.
    #[serde(default)]
    pub owner: Option<String>,
    /// Whether the connection made or joined its database on the server.
    /// None for connections recorded before the field: those did unless
    /// they failed.
    #[serde(default)]
    pub database_made: Option<bool>,
}
impl Keyed for Connection {
    fn key(&self) -> String {
        self.id.clone()
    }
}

impl Connection {
    /// Whether its database is on the server, as far as the Platform knows.
    pub(crate) fn has_database(&self) -> bool {
        self.database_made.unwrap_or(self.status != "failed")
    }

    /// Whether it holds its database name: the database is there, or the
    /// connection is still making it.
    pub(crate) fn holds_name(&self) -> bool {
        self.has_database() || self.status == "connecting"
    }
}

/// A consumer database an import made with no Application connected. Its
/// role owns it and restores imports into it, so a connection made later
/// gets access through that role. Its password is private state.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct StandaloneDatabase {
    pub database_application_id: String,
    pub name: String,
    pub role: String,
    pub password: String,
    /// Whether an import made the database on the server yet.
    #[serde(default)]
    pub made: bool,
    /// The NOLOGIN role that owns the database when a restore copied one
    /// that connections shared on the source. None when `role` owns it.
    #[serde(default)]
    pub owner: Option<String>,
}
impl Keyed for StandaloneDatabase {
    fn key(&self) -> String {
        standalone_key(&self.database_application_id, &self.name)
    }
}

pub(crate) fn standalone_key(provider: &str, name: &str) -> String {
    format!("{provider}:{name}")
}

/// Whether `name` can name a consumer database the Operator chose: a plain
/// lowercase PostgreSQL identifier that is not one PostgreSQL keeps.
pub(crate) fn valid_database_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    matches!(bytes.next(), Some(b'a'..=b'z' | b'_'))
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        && name.len() <= 63
        && !name.starts_with("pg_")
        && !matches!(name, "postgres" | "template0" | "template1")
}

/// `name` as a quoted SQL identifier, so a keyword such as `user` names a
/// database too.
fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `text` as a quoted SQL string literal.
fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// The roles the Platform made on `provider`.
#[derive(Default)]
struct PlatformRoles {
    /// Each connection's and each standalone database's login.
    logins: BTreeSet<String>,
    /// The NOLOGIN roles that own a database two connections share.
    owners: BTreeSet<String>,
}

impl PlatformRoles {
    fn contains(&self, role: &str) -> bool {
        self.logins.contains(role) || self.owners.contains(role)
    }
}

/// The roles the Platform made on `provider`. Only a database one of them
/// owns can be chosen, so a connection never joins the administrator or a
/// role made by hand.
async fn platform_roles(
    store: &impl StateStore,
    provider: &str,
) -> Result<PlatformRoles, StoreError> {
    let mut roles = PlatformRoles::default();
    for c in CONNECTIONS.list(store).await? {
        if c.database_application_id == provider {
            roles.logins.insert(c.role);
            roles
                .owners
                .extend(c.owner.filter(|owner| !owner.is_empty()));
        }
    }
    for d in STANDALONE.list(store).await? {
        if d.database_application_id == provider {
            roles.logins.insert(d.role);
            roles.owners.extend(d.owner);
        }
    }
    Ok(roles)
}

/// Whether the Platform recorded a consumer database `name` on `provider`.
/// The Connect Task checks the server before it grants anything.
pub(crate) async fn known_database(
    store: &impl StateStore,
    provider: &str,
    name: &str,
) -> Result<bool, StoreError> {
    Ok(STANDALONE
        .exists(store, &standalone_key(provider, name))
        .await?
        || CONNECTIONS
            .list(store)
            .await?
            .iter()
            .any(|c| c.database_application_id == provider && c.database == name))
}

/// Records the role that owns the connection's database, before the Task
/// hands the database to it, so the role is known even if a later step fails.
async fn record_owner(store: &impl StateStore, id: &str, owner: &str) -> Result<(), Error> {
    let _write = CONNECTION_WRITE.lock().await;
    let mut c = CONNECTIONS.get(store, id).await?.ok_or(Error::Missing)?;
    c.owner = Some(owner.into());
    CONNECTIONS.upsert(store, &c).await?;
    Ok(())
}

/// Records that the connection made or joined its database, and the owner
/// it found there.
async fn mark_database_made(
    store: &impl StateStore,
    id: &str,
    owner: Option<String>,
) -> Result<(), Error> {
    let _write = CONNECTION_WRITE.lock().await;
    let mut c = CONNECTIONS.get(store, id).await?.ok_or(Error::Missing)?;
    c.database_made = Some(true);
    // A standalone database an import never made named it first; the name
    // is this connection's now, and the record would offer a database its
    // role cannot reach.
    let key = standalone_key(&c.database_application_id, &c.database);
    if owner.is_none() && STANDALONE.get(store, &key).await?.is_some_and(|d| !d.made) {
        STANDALONE.remove(store, &key).await?;
    }
    c.owner = owner;
    CONNECTIONS.upsert(store, &c).await?;
    Ok(())
}

/// The role that owns `name` on the server, or None when no database has
/// that name. A database a superuser owns is refused: no connection joins
/// the administrator.
async fn server_owner<S: StateStore>(
    state: &AppState<S>,
    provider: &str,
    name: &str,
) -> Result<Option<String>, Error> {
    let answer = sql(
        state,
        provider,
        "postgres",
        ADMIN,
        format!(
            "SELECT r.rolname, r.rolsuper FROM pg_database d JOIN pg_roles r ON r.oid = d.datdba WHERE d.datname = {};",
            literal(name)
        ),
    )
    .await?;
    match answer.trim().split_once('|') {
        None => Ok(None),
        Some((owner, "f")) => Ok(Some(owner.to_owned())),
        Some(_) => Err(Error::Conflict(format!(
            "The database {name} belongs to the administrator. Choose a database the Platform made"
        ))),
    }
}

/// Creates the restricted login `role`, or gives an existing one its login
/// and password back, so a step that failed after it can be retried. The
/// role and password are generated, never Operator input.
async fn create_role<S: StateStore>(
    state: &AppState<S>,
    provider: &str,
    role: &str,
    password: &str,
) -> Result<(), Error> {
    sql(state, provider, "postgres", ADMIN, format!("SET log_statement = 'none'; SET log_min_error_statement = 'panic'; DO $role$ BEGIN IF EXISTS (SELECT FROM pg_roles WHERE rolname = '{role}') THEN ALTER ROLE {role} LOGIN PASSWORD '{password}'; ELSE CREATE ROLE {role} LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION PASSWORD '{password}'; END IF; END $role$;")).await?;
    Ok(())
}

/// Gives the connection's new login access to an existing database through
/// a NOLOGIN role that owns it, and answers that role. Sessions of every
/// login there act as that owner, so what one connection creates every other
/// one can use. No login is a member of another login: one cannot take over
/// another's password, and disabling one on Disconnect leaves the others and
/// the data as they are. The owner is read from the server and must be a
/// role the Platform made.
async fn grant_existing<S: StateStore>(
    state: &AppState<S>,
    provider: &str,
    c: &Connection,
) -> Result<String, Error> {
    let owner = server_owner(state, provider, &c.database)
        .await?
        .ok_or_else(|| {
            Error::Conflict(format!(
                "The database {} is not on this server. Choose another, or create a new one",
                c.database
            ))
        })?;
    let roles = platform_roles(&state.store, provider).await?;
    if owner == c.role || !roles.contains(&owner) {
        return Err(Error::Conflict(format!(
            "The database {} is owned by a role the Platform did not make. Its access was not changed",
            c.database
        )));
    }
    let db = ident(&c.database);
    let owner = if roles.owners.contains(&owner) {
        owner
    } else {
        // The first time a database is shared, its login hands it to a new
        // NOLOGIN owner and becomes a member, like the logins joining it.
        let login = owner;
        let group = format!("owner_{:024x}", rand::random::<u128>());
        record_owner(&state.store, &c.id, &group).await?;
        sql(
            state,
            provider,
            "postgres",
            ADMIN,
            format!(
                "CREATE ROLE {group} NOLOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION; GRANT {group} TO {login}; ALTER ROLE {login} IN DATABASE {db} SET role = {};",
                literal(&group)
            ),
        )
        .await?;
        // Its open sessions still act as the login. They end, and wait to be
        // gone, before the hand-over: one that reconnects acts as the owner,
        // so nothing it creates stays the login's alone.
        sql(
            state,
            provider,
            "postgres",
            ADMIN,
            format!(
                "SELECT pg_terminate_backend(pid, 5000) FROM pg_stat_activity WHERE usename = {} AND datname = {} AND pid <> pg_backend_pid();",
                literal(&login),
                literal(&c.database)
            ),
        )
        .await?;
        sql(
            state,
            provider,
            &c.database,
            ADMIN,
            format!("REASSIGN OWNED BY {login} TO {group};"),
        )
        .await?;
        group
    };
    create_role(state, provider, &c.role, &c.password).await?;
    let role = &c.role;
    sql(
        state,
        provider,
        "postgres",
        ADMIN,
        format!(
            "GRANT {owner} TO {role}; ALTER ROLE {role} IN DATABASE {db} SET role = {}; GRANT CONNECT ON DATABASE {db} TO {role};",
            literal(&owner)
        ),
    )
    .await?;
    Ok(owner)
}

/// Creates `name` owned by a new login `role`, reachable by that role only.
async fn create_database<S: StateStore>(
    state: &AppState<S>,
    provider: &str,
    name: &str,
    role: &str,
    password: &str,
) -> Result<(), Error> {
    if server_owner(state, provider, name).await?.is_some() {
        return Err(Error::Conflict(format!(
            "A database named {name} already exists on this server. Choose it as an existing database, or name another"
        )));
    }
    create_role(state, provider, role, password).await?;
    sql(
        state,
        provider,
        "postgres",
        ADMIN,
        format!(
            "CREATE DATABASE {} OWNER {role} ALLOW_CONNECTIONS false;",
            ident(name)
        ),
    )
    .await?;
    restrict_database(state, provider, name, role).await
}

/// Lets only `role` connect to `name`, then opens it.
async fn restrict_database<S: StateStore>(
    state: &AppState<S>,
    provider: &str,
    name: &str,
    role: &str,
) -> Result<(), Error> {
    let db = ident(name);
    sql(
        state,
        provider,
        "postgres",
        ADMIN,
        format!(
            "REVOKE ALL ON DATABASE {db} FROM PUBLIC; GRANT CONNECT ON DATABASE {db} TO {role}; ALTER DATABASE {db} ALLOW_CONNECTIONS true;"
        ),
    )
    .await?;
    Ok(())
}

/// One import into a database, kept after it ends so the database can list
/// what was imported, from which file and how it went. Its steps and log are
/// the Task's, found by `task_id`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Import {
    pub task_id: String,
    pub database_application_id: String,
    pub connection_id: String,
    pub consumer_application_id: String,
    pub file_name: String,
    pub file_bytes: u64,
    pub created_at: String,
    #[serde(default)]
    pub imported_objects: Option<u64>,
    /// The consumer database it went into. Imports recorded before it
    /// existed find it through their connection.
    #[serde(default)]
    pub database: Option<String>,
}
impl Keyed for Import {
    fn key(&self) -> String {
        self.task_id.clone()
    }
}

/// Records an accepted import and forgets the oldest past `IMPORTS_KEPT`.
pub(crate) async fn remember_import<S: StateStore>(
    store: &S,
    import: &Import,
) -> Result<(), StoreError> {
    IMPORTS.upsert(store, import).await?;
    // Forgetting old imports must not cost this one its record or its Task.
    if let Err(error) = forget_old_imports(store, &import.database_application_id).await {
        tracing::warn!(%error, "could not forget old imports");
    }
    Ok(())
}

async fn forget_old_imports<S: StateStore>(store: &S, database: &str) -> Result<(), StoreError> {
    let mut imports: Vec<Import> = IMPORTS
        .list(store)
        .await?
        .into_iter()
        .filter(|other| other.database_application_id == database)
        .collect();
    imports.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    for old in imports.into_iter().skip(IMPORTS_KEPT) {
        IMPORTS.remove(store, &old.task_id).await?;
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum Operation {
    Provision {
        id: String,
        #[serde(default)]
        recreate: bool,
    },
    Connect {
        connection_id: String,
    },
    Disconnect {
        connection_id: String,
    },
    ApplyVariable {
        connection_id: String,
    },
    Import {
        connection_id: String,
        /// The uploaded file in private storage; unused with `path`.
        upload_id: String,
        /// A file or directory on the Host to import instead of an upload.
        #[serde(default)]
        path: Option<PathBuf>,
        /// Tasks queued before formats existed restore a custom archive.
        #[serde(default)]
        format: Option<ArchiveFormat>,
        /// One transaction that stops at the first error. Off, the restore
        /// goes on past errors and lists them at the end. Tasks queued
        /// before the choice existed keep it on.
        #[serde(default = "all_or_nothing_default")]
        all_or_nothing: bool,
    },
    /// An import into a standalone database, which it makes first when the
    /// database is not there yet.
    ImportDatabase {
        /// The standalone database's record key.
        database: String,
        upload_id: String,
        #[serde(default)]
        path: Option<PathBuf>,
        format: ArchiveFormat,
        all_or_nothing: bool,
    },
    Remove {
        id: String,
        delete_data: bool,
    },
    /// Turns a server's backups on: the image with pgBackRest, the
    /// repository, WAL archiving and the first full backup (ADR-0035).
    EnableBackups {
        id: String,
    },
    /// Turns a server's backups off. Its repository stays in the bucket.
    DisableBackups {
        id: String,
    },
    /// One pgBackRest backup of the whole server.
    Backup {
        id: String,
        kind: backups::Kind,
    },
    /// Fills the new server `id` from `source`'s repository.
    RestoreBackup {
        source: String,
        id: String,
        /// The time to restore to. None is the repository's latest state.
        time: Option<String>,
    },
    /// A test restore of a server's latest backup into a throwaway container.
    VerifyBackup {
        id: String,
    },
}

fn all_or_nothing_default() -> bool {
    true
}

#[derive(Debug)]
pub enum Error {
    Invalid(String),
    Conflict(String),
    Missing,
    Store(StoreError),
    Runtime(String),
    /// Docker could not do what a step needed, said in the Platform's words.
    /// Unlike `Runtime`, it carries no Docker output, so a stage records it.
    Unavailable(String),
    /// A request the backup method cannot serve, such as a point in time.
    Unsupported(String),
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(s)
            | Self::Conflict(s)
            | Self::Runtime(s)
            | Self::Unavailable(s)
            | Self::Unsupported(s) => f.write_str(s),
            Self::Missing => f.write_str("Managed database or connection not found"),
            Self::Store(e) => e.fmt(f),
        }
    }
}
impl std::error::Error for Error {}
impl From<StoreError> for Error {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}

pub async fn metadata(store: &impl StateStore, id: &str) -> Result<Option<Database>, StoreError> {
    DATABASES.get(store, id).await
}

/// Compose failures can repeat interpolated credentials. Sanitize before
/// either Application state or deployment history persists the failure.
pub(crate) async fn runtime_report(
    store: &impl StateStore,
    id: &str,
    report: ErrorReport,
) -> ErrorReport {
    let managed = async {
        Ok::<_, StoreError>(
            DATABASES.exists(store, id).await? || active_reference(store, id).await?,
        )
    }
    .await;
    let secrets = match (managed, secrets(store).await) {
        (Ok(false), _) => return report,
        (Ok(true), Ok(secrets)) => secrets,
        // Without the secrets nothing can be cut out, so nothing is shown.
        _ => {
            return ErrorReport::plain(
                "The database runtime operation failed. Check PostgreSQL and Application logs, then retry",
            );
        }
    };
    // Docker and PostgreSQL output can repeat a rendered password; the rest of
    // it is what tells the Operator what went wrong.
    ErrorReport {
        error: redact(&report.error, &secrets),
        caused_by: report
            .caused_by
            .iter()
            .map(|cause| redact(cause, &secrets))
            .collect(),
    }
}

/// Every password the Platform made for a managed database: each database's
/// own and each connection's. Longest first, so one never hides part of
/// another.
pub(crate) async fn secrets(store: &impl StateStore) -> Result<Vec<String>, StoreError> {
    let mut secrets: Vec<String> = CONNECTIONS
        .list(store)
        .await?
        .into_iter()
        .map(|connection| connection.password)
        .collect();
    secrets.extend(
        STANDALONE
            .list(store)
            .await?
            .into_iter()
            .map(|database| database.password),
    );
    for database in DATABASES.list(store).await? {
        if let Some(password) = store.get_env(&database.application_id, PASSWORD).await? {
            secrets.push(password);
        }
    }
    if let Some(storage) = storage::STORAGE.get(store, storage::STORAGE_ID).await? {
        secrets.push(storage.secret_access_key);
    }
    secrets.retain(|secret| secret.len() >= 8);
    secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    Ok(secrets)
}

/// Cuts every managed password out of `text`, and any password written where
/// PostgreSQL and Docker write them: in a connection URL, after `PASSWORD`
/// in SQL, and in a `*PASSWORD=` variable.
pub(crate) fn redact(text: &str, secrets: &[String]) -> String {
    static PATTERNS: std::sync::LazyLock<[(regex::Regex, &str); 3]> =
        std::sync::LazyLock::new(|| {
            [
                (
                    regex::Regex::new(r"(?i)(postgres(?:ql)?://[^:/@\s]+):[^@\s]+@").unwrap(),
                    "$1:***@",
                ),
                (
                    regex::Regex::new(r"(?i)(\bPASSWORD\s+)'(?:[^']|'')*'").unwrap(),
                    "$1'***'",
                ),
                (
                    regex::Regex::new(
                        r#"(?i)(\b[A-Z_]*PASSWORD)(\s*[=:]\s*)("[^"]*"|'[^']*'|\S+)"#,
                    )
                    .unwrap(),
                    "$1$2***",
                ),
            ]
        });
    let text = secrets
        .iter()
        .fold(text.to_owned(), |text, secret| text.replace(secret, "***"));
    PATTERNS.iter().fold(text, |text, (pattern, with)| {
        pattern.replace_all(&text, *with).into_owned()
    })
}

pub async fn active_reference(store: &impl StateStore, id: &str) -> Result<bool, StoreError> {
    Ok(CONNECTIONS.list(store).await?.iter().any(|c| {
        c.status != "revoked"
            && (c.database_application_id == id || c.consumer_application_id == id)
    }))
}

pub async fn managed_variable(
    store: &impl StateStore,
    id: &str,
    key: &str,
) -> Result<bool, StoreError> {
    Ok(DATABASES.exists(store, id).await?
        || CONNECTIONS
            .list(store)
            .await?
            .iter()
            .any(|c| c.status != "revoked" && c.consumer_application_id == id && c.variable == key))
}

pub async fn reserved_ports(store: &impl StateStore) -> Result<Vec<u16>, StoreError> {
    Ok(DATABASES
        .list(store)
        .await?
        .iter()
        .filter_map(|d| d.native_port)
        .collect())
}

pub async fn backup_egress(store: &impl StateStore, id: &str) -> Result<bool, StoreError> {
    let Some(settings) = backups::SETTINGS.get(store, id).await? else {
        return Ok(false);
    };
    if settings.enabled {
        return Ok(true);
    }
    match settings.change {
        Some(change) if change.enable => {
            crate::collection::TASKS
                .exists(store, &change.task_id)
                .await
        }
        _ => Ok(false),
    }
}

/// Database transport is separate from HTTP Publication. Only a validated
/// Native Application reference enables this loopback-only socket.
pub async fn native_publication(
    store: &impl StateStore,
    id: &str,
) -> Result<Option<PublishedTarget>, StoreError> {
    Ok(DATABASES
        .get(store, id)
        .await?
        .and_then(|d| d.native_port)
        .map(|host_port| PublishedTarget {
            target: WebTarget {
                service: "database".into(),
                port: 5432,
            },
            host_port,
        }))
}

pub(crate) fn official_image(major: u16) -> String {
    format!("postgres:{major}-bookworm")
}

/// The current build of the custom image a server was created from, or the
/// official image, which a new server runs until its Platform image is built.
pub(crate) async fn server_image<S: StateStore>(
    state: &AppState<S>,
    definition: &Database,
) -> Result<String, Error> {
    let Some(id) = &definition.custom_image else {
        return Ok(official_image(definition.major));
    };
    let (name, tag, ready) = crate::custom_images::current(state, id)
        .await
        .map_err(|e| Error::Runtime(e.to_string()))?
        .ok_or_else(|| {
            Error::Conflict(
                "Custom image not found. It may have been deleted under Custom images".into(),
            )
        })?;
    if !ready {
        return Err(Error::Conflict(format!(
            "The custom image {name} is not built. Open it under Custom images, wait for its build or fix it, then retry"
        )));
    }
    Ok(tag)
}

/// The PostgreSQL major version in what `postgres --version` prints.
pub(crate) fn major_of(version: &str) -> Option<u16> {
    version
        .trim()
        .strip_prefix("postgres (PostgreSQL) ")?
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

pub fn template(major: u16) -> Result<String, Error> {
    template_with(major, &official_image(major), None)
}

/// The server's compose file. `conf` is the Host directory of the pgBackRest
/// configuration, for a server with backups on.
pub(crate) fn template_with(
    major: u16,
    image: &str,
    conf: Option<&std::path::Path>,
) -> Result<String, Error> {
    if !MAJORS.contains(&major) {
        return Err(Error::Invalid(
            "Choose PostgreSQL major version 16, 17, 18 or 19".into(),
        ));
    }
    // PostgreSQL 18 and later store the cluster in <major>/docker under the
    // image's new volume root. Keep the original mount for existing 16/17
    // Applications.
    let volume_path = if major >= 18 {
        "/var/lib/postgresql"
    } else {
        "/var/lib/postgresql/data"
    };
    let conf = conf.map_or_else(String::new, |dir| {
        format!("      - {}:{}:ro\n", dir.display(), storage::CONF_MOUNT)
    });
    Ok(format!(
        "services:\n  database:\n    image: {image}\n    environment:\n      POSTGRES_USER: {ADMIN}\n      POSTGRES_PASSWORD: ${{{PASSWORD}:?Managed PostgreSQL credentials are missing}}\n      POSTGRES_DB: postgres\n      POSTGRES_INITDB_ARGS: --auth-host=scram-sha-256\n    volumes:\n      - data:{volume_path}\n{conf}    healthcheck:\n      test: [CMD, pg_isready, -h, 127.0.0.1, -U, {ADMIN}, -d, postgres]\n      interval: 2s\n      timeout: 3s\n      retries: 30\n      start_period: 10s\nvolumes:\n  data: {{}}\n"
    ))
}

pub(crate) fn secret() -> String {
    format!(
        "{:032x}{:032x}",
        rand::random::<u128>(),
        rand::random::<u128>()
    )
}

pub(crate) async fn database(
    store: &impl StateStore,
    id: &str,
) -> Result<(Database, ApplicationRecord), Error> {
    let definition = DATABASES.get(store, id).await?.ok_or(Error::Missing)?;
    let app = store.get_application(id).await?.ok_or(Error::Missing)?;
    Ok((definition, app))
}

pub(crate) async fn connection(
    store: &impl StateStore,
    provider: &str,
    id: &str,
) -> Result<Connection, Error> {
    CONNECTIONS
        .get(store, id)
        .await?
        .filter(|c| c.database_application_id == provider)
        .ok_or(Error::Missing)
}

pub(crate) fn url(connection: &Connection, definition: &Database) -> Result<String, Error> {
    let endpoint = if connection.native {
        format!(
            "127.0.0.1:{}",
            definition
                .native_port
                .ok_or_else(|| Error::Conflict("Native database endpoint is not ready".into()))?
        )
    } else {
        format!("{}:5432", container(&definition.application_id))
    };
    // The role and password are lowercase hexadecimal, and a database name
    // is lowercase letters, digits and underscores: none needs escaping.
    Ok(format!(
        "postgresql://{}:{}@{endpoint}/{}",
        connection.role, connection.password, connection.database
    ))
}

fn container(id: &str) -> String {
    crate::compose_app::container_name(&apps::project_name_for(id), "database")
}

async fn sql<S: StateStore>(
    state: &AppState<S>,
    provider: &str,
    db: &str,
    role: &str,
    sql: String,
) -> Result<String, Error> {
    state
        .docker
        .postgres(&runtime::Request::Sql {
            container: container(provider),
            database: db.into(),
            role: role.into(),
            sql,
        })
        .await
        .map_err(|e| Error::Runtime(e.to_string()))
}

async fn ready<S: StateStore>(state: &AppState<S>, id: &str) -> Result<(), Error> {
    for _ in 0..60 {
        let status = state
            .docker
            .container_state(&container(id))
            .await
            .map_err(|e| Error::Runtime(e.to_string()))?;
        if let Some(status) = status {
            if status.status != "running" {
                return Err(Error::Runtime(
                    "PostgreSQL stopped during startup. Inspect the Application log and retry"
                        .into(),
                ));
            }
            if status.health.as_deref() == Some("healthy") {
                sql(state, id, "postgres", ADMIN, "SELECT 1;".into()).await?;
                return Ok(());
            }
            if status.health.as_deref() == Some("unhealthy") {
                break;
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    Err(Error::Runtime(
        "PostgreSQL did not become ready within two minutes. Inspect its log and restart".into(),
    ))
}

async fn ensure_image<S: StateStore>(state: &AppState<S>, image: &str) -> Result<(), Error> {
    progress::step(
        state,
        "image",
        "Preparing PostgreSQL image",
        "PostgreSQL image is available on the Host.",
        async {
            let prepared = async {
                if state.docker.image_id(image).await?.is_none() {
                    state.docker.pull_image(image).await?;
                }
                Ok::<_, crate::docker::DockerError>(())
            }
            .await;
            if prepared.is_ok() {
                return Ok(());
            }
            // Docker's answer is never recorded (see `progress`), so the
            // failure names its cause in the Platform's words instead.
            Err(Error::Unavailable(match state.docker.ping().await {
                Err(crate::docker::DockerError::Unavailable(reason)) => reason,
                _ => format!(
                    "Docker could not pull {image}. Run 'docker pull {image}' on the Host to see why, then retry"
                ),
            }))
        },
    )
    .await
}

async fn wait_ready<S: StateStore>(state: &AppState<S>, id: &str) -> Result<(), Error> {
    progress::step(
        state,
        "ready",
        "Waiting for PostgreSQL readiness",
        "Container health is healthy and PostgreSQL accepted a test query.",
        ready(state, id),
    )
    .await
}

async fn sync_network<S: StateStore>(state: &AppState<S>, id: &str) -> Result<(), Error> {
    progress::step(
        state,
        "network",
        "Applying private database network",
        "Provider network and loopback access match the current consumers.",
        sync_provider(state, id),
    )
    .await?;
    progress::step(
        state,
        "network-ready",
        "Checking updated database readiness",
        "Updated container is healthy and PostgreSQL accepted a test query.",
        ready(state, id),
    )
    .await
}

/// Generic Application lifecycle routes use the same database progress and
/// readiness checks. The scheduler already holds the provider lock.
pub(crate) async fn operate<S: StateStore>(
    state: &AppState<S>,
    id: &str,
    action: &str,
    pull: bool,
) -> Result<Vec<audit::Change>, ErrorReport> {
    let result = async {
        let (_, app) = database(&state.store, id).await?;
        if action == "start" {
            ensure_image(state, &app.image).await?;
        }
        let (label, completed) = match action {
            "stop" => ("Stopping PostgreSQL container", "PostgreSQL container stopped. Its data volume was retained."),
            "restart" if pull => ("Pulling image and recreating PostgreSQL", "Current PostgreSQL image pulled and the container recreated with its persistent volume."),
            "restart" => ("Restarting PostgreSQL container", "PostgreSQL container restarted with its persistent volume."),
            _ => ("Starting PostgreSQL container", "PostgreSQL container started with its persistent volume."),
        };
        let changes = progress::step(state, "container", label, completed, async {
            match action {
                "stop" => apps::stop_application(&state.store, state.docker.as_ref(), state.routes.as_ref(), id).await.map(|_| Vec::new()),
                "restart" => apps::restart_application(&state.store, state.docker.as_ref(), state.routes.as_ref(), id, pull).await.map(|(_, changes)| changes),
                _ => apps::start_application(&state.store, state.docker.as_ref(), state.routes.as_ref(), id).await.map(|_| Vec::new()),
            }.map_err(|e| Error::Runtime(e.to_string()))
        }).await?;
        if action != "stop"
            && let Err(error) = wait_ready(state, id).await {
                state.store.set_application_outcome(id, "failed", Some(ErrorReport::new(&error))).await?;
                return Err(error);
        }
        Ok(changes)
    }.await;
    if let Err(error) = &result {
        // Preserve lifecycle behavior: a failed image pull leaves the current
        // container running, while a failed start already recorded its state.
        if let Ok(Some(app)) = state.store.get_application(id).await {
            let _ = state
                .store
                .set_application_outcome(id, &app.status, Some(ErrorReport::new(error)))
                .await;
        }
    }
    result.map_err(|error| ErrorReport::new(&error))
}

pub(crate) async fn run<S: StateStore>(
    state: &AppState<S>,
    operation: Operation,
) -> Result<(), ErrorReport> {
    let provider = match &operation {
        Operation::Provision { id, .. }
        | Operation::Remove { id, .. }
        | Operation::EnableBackups { id }
        | Operation::DisableBackups { id }
        | Operation::Backup { id, .. }
        // The source only archives one WAL segment: the new server is locked.
        | Operation::RestoreBackup { id, .. } => Some(id.clone()),
        // A test restore runs in its own container, beside the server.
        Operation::VerifyBackup { .. } => None,
        Operation::Connect { connection_id }
        | Operation::Disconnect { connection_id }
        | Operation::Import { connection_id, .. } => CONNECTIONS
            .get(&state.store, connection_id)
            .await
            .map_err(|e| ErrorReport::new(&e))?
            .map(|c| c.database_application_id),
        Operation::ImportDatabase { database, .. } => STANDALONE
            .get(&state.store, database)
            .await
            .map_err(|e| ErrorReport::new(&e))?
            .map(|d| d.database_application_id),
        Operation::ApplyVariable { .. } => None,
    };
    let _operation = match provider {
        Some(id) => Some(lock_database(&id).await),
        None => None,
    };
    let result = execute(state, operation.clone()).await;
    if let Err(error) = &result {
        match &operation {
            Operation::Connect { connection_id } | Operation::ApplyVariable { connection_id } => {
                let _write = CONNECTION_WRITE.lock().await;
                if let Ok(Some(mut c)) = CONNECTIONS.get(&state.store, connection_id).await
                    && c.status != "revoking"
                    && c.status != "revoked"
                {
                    c.status = "failed".into();
                    let _ = CONNECTIONS.upsert(&state.store, &c).await;
                }
            }
            Operation::RestoreBackup { id, .. } => {
                let _ = state
                    .store
                    .set_application_outcome(id, "failed", Some(ErrorReport::new(error)))
                    .await;
            }
            _ => {}
        }
    }
    result.map_err(|e| ErrorReport::new(&e))
}

async fn execute<S: StateStore>(state: &AppState<S>, operation: Operation) -> Result<(), Error> {
    use progress::step;
    let store = &state.store;
    match operation {
        Operation::Provision { id, recreate } => {
            let failed = |error: &Error| {
                let report = ErrorReport::new(error);
                async {
                    let _ = store
                        .set_application_outcome(&id, "failed", Some(report))
                        .await;
                }
            };
            let prepared = async {
                let moved = backups::follow_image(state, &id, recreate).await?;
                let app = match moved.clone() {
                    Some(app) => app,
                    None => database(store, &id).await?.1,
                };
                ensure_image(state, &app.image).await?;
                Ok::<_, Error>((app, moved.is_some()))
            }
            .await;
            let (app, moved) = match prepared {
                Ok(prepared) => prepared,
                Err(error) => {
                    if !recreate {
                        failed(&error).await;
                    }
                    return Err(error);
                }
            };
            let label = if recreate {
                "Recreating PostgreSQL container"
            } else {
                "Starting PostgreSQL container"
            };
            let deployed = async {
                step(
                    state,
                    "container",
                    label,
                    "PostgreSQL container started with its persistent volume.",
                    async {
                        // A changed compose file is deployed; `compose_recreate` only
                        // restarts what the project file on disk already says.
                        if recreate && !moved {
                            let project = apps::project_for(store, &app)
                                .await
                                .map_err(|e| Error::Runtime(e.to_string()))?;
                            state
                                .docker
                                .compose_recreate(&project)
                                .await
                                .map_err(|e| Error::Runtime(e.to_string()))?;
                            store.set_application_outcome(&id, "running", None).await?;
                        } else {
                            apps::finish_deploy(
                                store,
                                state.docker.as_ref(),
                                state.routes.as_ref(),
                                apps::PendingDeploy::managed_compose(app.clone()),
                            )
                            .await
                            .map_err(|e| Error::Runtime(e.to_string()))?;
                            if moved {
                                let (_, mut current) = database(store, &id).await?;
                                current.image = app.image.clone();
                                current.compose = app.compose.clone();
                                store.insert_application(&current).await?;
                            }
                        }
                        Ok(())
                    },
                )
                .await?;
                wait_ready(state, &id).await
            }
            .await;
            if let Err(error) = &deployed {
                failed(error).await;
            }
            deployed?;
        }
        Operation::Connect { connection_id } => {
            let c = CONNECTIONS
                .get(store, &connection_id)
                .await?
                .ok_or(Error::Missing)?;
            if c.status == "revoking" || c.status == "revoked" {
                return Ok(());
            }
            let (_, provider) = database(store, &c.database_application_id).await?;
            if provider.status != "running" {
                return Err(Error::Conflict(
                    "Start PostgreSQL before connecting an Application".into(),
                ));
            }
            wait_ready(state, &provider.id).await?;
            let owner = match &c.owner {
                None => {
                    step(state, "access", "Creating restricted database access", "Consumer database and restricted login role created. Public access revoked.", create_database(state, &provider.id, &c.database, &c.role, &c.password)).await?;
                    None
                }
                Some(_) => Some(
                    step(
                        state,
                        "access",
                        "Granting access to the existing database",
                        "Restricted login role created and given the database owner's access.",
                        grant_existing(state, &provider.id, &c),
                    )
                    .await?,
                ),
            };
            mark_database_made(store, &connection_id, owner).await?;
            if !mark_applying(store, &connection_id).await? {
                return Ok(());
            }
            sync_network(state, &provider.id).await?;
            step(
                state,
                "consumer",
                "Queuing consumer Variable update",
                "Consumer Variable update queued as a separate Application task.",
                queue_variable(state, &c),
            )
            .await?;
        }
        Operation::Disconnect { connection_id } => {
            let c = CONNECTIONS
                .get(store, &connection_id)
                .await?
                .ok_or(Error::Missing)?;
            let (_, provider) = database(store, &c.database_application_id).await?;
            wait_ready(state, &provider.id).await?;
            step(state, "revoke", "Revoking database access", "Login disabled, password removed and active sessions terminated.", async {
            // NOLOGIN plus terminating sessions revokes access before network or
            // Variable changes. Keep the role/database so revocation keeps data.
            sql(state, &provider.id, "postgres", ADMIN, format!("DO $body$ BEGIN IF EXISTS (SELECT FROM pg_roles WHERE rolname = '{}') THEN ALTER ROLE {} NOLOGIN PASSWORD NULL; END IF; END $body$; SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE usename = '{}' AND pid <> pg_backend_pid();", c.role, c.role, c.role)).await?;
            mark_sql_revoked(store, &connection_id).await?;
            Ok(())
            }).await?;
            sync_network(state, &provider.id).await?;
            step(
                state,
                "consumer",
                "Queuing consumer Variable cleanup",
                "Consumer Variable cleanup queued as a separate Application task.",
                queue_variable(state, &c),
            )
            .await?;
        }
        Operation::ApplyVariable { connection_id } => {
            step(state, "variable", "Applying database connection Variable", "Managed Variable update finished. The consumer's running or stopped intent was preserved.", async {
            let c = CONNECTIONS
                .get(store, &connection_id)
                .await?
                .ok_or(Error::Missing)?;
            let (definition, _) = database(store, &c.database_application_id).await?;
            let consumer = store
                .get_application(&c.consumer_application_id)
                .await?
                .ok_or(Error::Missing)?;
            let value = if matches!(c.status.as_str(), "revoking" | "revoked") {
                None
            } else {
                Some(url(&c, &definition)?)
            };
            let existing = store.get_env(&consumer.id, &c.variable).await?;
            let owned = existing.as_ref().is_some_and(|value| {
                value.starts_with(&format!("postgresql://{}:{}@", c.role, c.password))
                    && value.ends_with(&format!("/{}", c.database))
            });
            if value.is_some() && existing.is_some() && !owned {
                return Err(Error::Conflict("The consumer Variable changed before the connection was applied. Its value was preserved".into()));
            }
            // A Variable changed outside this managed connection belongs to the Operator.
            let should_apply = value.is_some() || owned;
            if should_apply && matches!(consumer.runtime, Runtime::Native(_)) {
                crate::native::lifecycle::environment_by_id(
                    store,
                    state.native.as_ref(),
                    state.routes.as_ref(),
                    &consumer.id,
                    &c.variable,
                    value.as_deref(),
                )
                .await
                .map_err(|e| Error::Runtime(e.to_string()))?;
            } else if should_apply && consumer.status == apps::STATUS_STOPPED {
                require_stopped_consumer(state, &consumer).await?;
                match value.as_deref() {
                    Some(value) => store.set_env(&consumer.id, &c.variable, value).await?,
                    None => store.unset_env(&consumer.id, &c.variable).await?,
                }
                // Docker cannot change an existing container's environment.
                // Leave it absent so the next explicit Start uses current
                // Variables. remove_container preserves its named volumes.
                let name = apps::container_name_for(&consumer.id);
                if consumer.compose.is_none()
                    && state
                        .docker
                        .container_state(&name)
                        .await
                        .map_err(|e| Error::Runtime(e.to_string()))?
                        .is_some()
                {
                    state
                        .docker
                        .remove_container(&name)
                        .await
                        .map_err(|e| Error::Runtime(e.to_string()))?;
                }
            } else if let Some(value) = value.as_ref() {
                apps::change_env(
                    store,
                    state.docker.as_ref(),
                    &consumer.id,
                    &c.variable,
                    Some(value),
                )
                .await
                .map_err(|e| Error::Runtime(e.to_string()))?;
            } else if should_apply {
                apps::change_env(store, state.docker.as_ref(), &consumer.id, &c.variable, None)
                    .await
                    .map_err(|e| Error::Runtime(e.to_string()))?;
            }
            if finish_variable(store, &connection_id, value.is_some()).await? {
                queue_variable(state, &c).await?;
            }
            Ok(())
            }).await?;
        }
        Operation::Import {
            connection_id,
            upload_id,
            path,
            format,
            all_or_nothing,
        } => {
            let c = CONNECTIONS
                .get(store, &connection_id)
                .await?
                .ok_or(Error::Missing)?;
            let format = format.unwrap_or(ArchiveFormat::Custom);
            match path {
                // The Operator's file stays where it is.
                Some(path) => {
                    import(state, Target::Connection(&c), &path, format, all_or_nothing).await?
                }
                None => {
                    let file = import_path(&upload_id)?;
                    let result =
                        import(state, Target::Connection(&c), &file, format, all_or_nothing).await;
                    let _ = tokio::fs::remove_file(file).await;
                    result?;
                }
            }
        }
        Operation::ImportDatabase {
            database,
            upload_id,
            path,
            format,
            all_or_nothing,
        } => {
            let upload = match path {
                Some(_) => None,
                None => Some(import_path(&upload_id)?),
            };
            let result = async {
                let d = STANDALONE
                    .get(store, &database)
                    .await?
                    .ok_or(Error::Missing)?;
                let file = upload
                    .as_deref()
                    .or(path.as_deref())
                    .ok_or(Error::Missing)?;
                import(state, Target::Standalone(&d), file, format, all_or_nothing).await
            }
            .await;
            if let Some(upload) = upload {
                let _ = tokio::fs::remove_file(upload).await;
            }
            result?;
        }
        Operation::Remove { id, delete_data } => {
            // Connect uses this same namespace. Keep the guard through Docker
            // teardown and metadata deletion so it cannot accept a reference
            // after this recheck and before the provider disappears.
            let _namespace = state.dns_records.lock_namespace().await;
            if active_reference(store, &id).await? {
                return Err(Error::Conflict(
                    "Disconnect all consumers before removing PostgreSQL".into(),
                ));
            }
            let (definition, app) = database(store, &id).await?;
            step(
                state,
                "container",
                "Removing PostgreSQL container",
                "PostgreSQL container removed.",
                async {
                    let project = apps::project_for(store, &app)
                        .await
                        .map_err(|e| Error::Runtime(e.to_string()))?;
                    state
                        .docker
                        .compose_down(&project)
                        .await
                        .map_err(|e| Error::Runtime(e.to_string()))?;
                    Ok(())
                },
            )
            .await?;
            if delete_data {
                step(
                    state,
                    "volume",
                    "Deleting PostgreSQL data volume",
                    "PostgreSQL data volume deleted.",
                    async {
                        state
                            .docker
                            .postgres(&runtime::Request::RemoveVolume {
                                name: definition.volume,
                            })
                            .await
                            .map_err(|e| Error::Runtime(e.to_string()))?;
                        Ok(())
                    },
                )
                .await?;
            }
            step(
                state,
                "record",
                "Removing database record",
                if delete_data {
                    "Database record removed."
                } else {
                    "Database record removed. The data volume was retained."
                },
                async {
                    store.delete_application(&id).await?;
                    DATABASES.remove(store, &id).await?;
                    for c in CONNECTIONS
                        .list(store)
                        .await?
                        .into_iter()
                        .filter(|c| c.database_application_id == id)
                    {
                        CONNECTIONS.remove(store, &c.id).await?;
                    }
                    for import in IMPORTS
                        .list(store)
                        .await?
                        .into_iter()
                        .filter(|import| import.database_application_id == id)
                    {
                        IMPORTS.remove(store, &import.task_id).await?;
                    }
                    for standalone in STANDALONE
                        .list(store)
                        .await?
                        .into_iter()
                        .filter(|d| d.database_application_id == id)
                    {
                        STANDALONE.remove(store, &standalone.key()).await?;
                    }
                    // The repository stays in the bucket; only the Host forgets it.
                    backups::forget(store, &id).await?;
                    Ok(())
                },
            )
            .await?;
        }
        Operation::EnableBackups { id } => Box::pin(backups::enable(state, &id)).await?,
        Operation::DisableBackups { id } => Box::pin(backups::disable(state, &id)).await?,
        Operation::Backup { id, kind } => Box::pin(backups::back_up(state, &id, kind)).await?,
        Operation::RestoreBackup { source, id, time } => {
            Box::pin(backups::restore(state, &source, &id, time)).await?
        }
        Operation::VerifyBackup { id } => Box::pin(backups::verify(state, &id)).await?,
    }
    Ok(())
}

async fn mark_applying(store: &impl StateStore, id: &str) -> Result<bool, Error> {
    let _write = CONNECTION_WRITE.lock().await;
    let mut c = CONNECTIONS.get(store, id).await?.ok_or(Error::Missing)?;
    if matches!(c.status.as_str(), "revoking" | "revoked") {
        return Ok(false);
    }
    c.status = "applying".into();
    CONNECTIONS.upsert(store, &c).await?;
    Ok(true)
}

async fn mark_sql_revoked(store: &impl StateStore, id: &str) -> Result<(), Error> {
    let _write = CONNECTION_WRITE.lock().await;
    let mut c = CONNECTIONS.get(store, id).await?.ok_or(Error::Missing)?;
    c.sql_revoked = true;
    CONNECTIONS.upsert(store, &c).await?;
    Ok(())
}

/// True means a revocation accepted during consumer redeploy needs cleanup.
async fn finish_variable(store: &impl StateStore, id: &str, applied: bool) -> Result<bool, Error> {
    let _write = CONNECTION_WRITE.lock().await;
    let mut c = CONNECTIONS.get(store, id).await?.ok_or(Error::Missing)?;
    if applied && matches!(c.status.as_str(), "revoking" | "revoked") {
        return Ok(true);
    }
    if !applied && !c.sql_revoked {
        // Connect may have queued this cleanup before Disconnect reaches SQL.
        // Keep the reference active if SQL revocation fails or is still queued.
        return Ok(false);
    }
    c.status = if applied { "ready" } else { "revoked" }.into();
    CONNECTIONS.upsert(store, &c).await?;
    Ok(false)
}

async fn queue_variable<S: StateStore>(
    state: &AppState<S>,
    connection: &Connection,
) -> Result<(), Error> {
    let _write = CONNECTION_WRITE.lock().await;
    let app = state
        .store
        .get_application(&connection.consumer_application_id)
        .await?
        .ok_or(Error::Missing)?;
    // This consumer work is a child of the provider task. Reusing its event
    // scope would overwrite the parent's persisted task and audit outcome.
    let task_id = audit::EVENT_ID
        .scope(
            None,
            tasks::enqueue(
                state,
                "configure",
                audit::Subject::new("application", app.id, app.name),
                tasks::Work::Postgres {
                    operation: Operation::ApplyVariable {
                        connection_id: connection.id.clone(),
                    },
                },
            ),
        )
        .await?;
    // Change only the task id on the latest row; a concurrent revocation wins.
    if let Some(mut c) = CONNECTIONS.get(&state.store, &connection.id).await? {
        c.task_id = Some(task_id);
        CONNECTIONS.upsert(&state.store, &c).await?;
    }
    Ok(())
}

async fn sync_provider<S: StateStore>(state: &AppState<S>, id: &str) -> Result<(), Error> {
    let _namespace = state.dns_records.lock_namespace().await;
    let (mut definition, mut app) = database(&state.store, id).await?;
    let references: Vec<_> = CONNECTIONS
        .list(&state.store)
        .await?
        .into_iter()
        .filter(|c| {
            c.database_application_id == id
                && !matches!(c.status.as_str(), "revoking" | "revoked" | "failed")
        })
        .collect();
    let consumers: BTreeSet<_> = references
        .iter()
        .filter(|c| !c.native)
        .map(|c| c.consumer_application_id.clone())
        .collect();
    app.network_policy = NetworkPolicy::Private {
        consumers: consumers.into_iter().collect(),
    };
    let needs_loopback = references.iter().any(|c| c.native);
    if needs_loopback && definition.native_port.is_none() {
        let mut taken: BTreeSet<_> = state
            .store
            .list_applications()
            .await?
            .iter()
            .filter_map(|a| a.web_target_port)
            .collect();
        taken.extend(reserved_ports(&state.store).await?);
        definition.native_port =
            Some(crate::ports::allocate(&taken).map_err(|e| Error::Runtime(e.to_string()))?);
    } else if !needs_loopback {
        definition.native_port = None;
    }
    DATABASES.upsert(&state.store, &definition).await?;
    state.store.insert_application(&app).await?;
    apps::finish_deploy(
        &state.store,
        state.docker.as_ref(),
        state.routes.as_ref(),
        apps::PendingDeploy::managed_compose(app),
    )
    .await
    .map_err(|e| Error::Runtime(e.to_string()))?;
    Ok(())
}

/// Where an import restores: a connection's database, as its role, or a
/// standalone database, as the role that owns it.
#[derive(Clone, Copy)]
enum Target<'a> {
    Connection(&'a Connection),
    Standalone(&'a StandaloneDatabase),
}

impl Target<'_> {
    fn provider(&self) -> &str {
        match self {
            Self::Connection(c) => &c.database_application_id,
            Self::Standalone(d) => &d.database_application_id,
        }
    }

    fn database(&self) -> &str {
        match self {
            Self::Connection(c) => &c.database,
            Self::Standalone(d) => &d.name,
        }
    }

    fn role(&self) -> &str {
        match self {
            Self::Connection(c) => &c.role,
            Self::Standalone(d) => &d.role,
        }
    }

    fn password(&self) -> &str {
        match self {
            Self::Connection(c) => &c.password,
            Self::Standalone(d) => &d.password,
        }
    }
}

/// Makes a standalone database on the server unless it is there already,
/// owned by its own role.
async fn prepare_standalone<S: StateStore>(
    state: &AppState<S>,
    d: &StandaloneDatabase,
) -> Result<(), Error> {
    progress::step(
        state,
        "database",
        "Preparing the database",
        "Consumer database is on the server, owned by its own restricted role.",
        async {
            let provider = &d.database_application_id;
            match server_owner(state, provider, &d.name).await? {
                None => create_database(state, provider, &d.name, &d.role, &d.password).await?,
                // An earlier try made it: finish what it may have left.
                Some(owner) if owner == d.role => {
                    create_role(state, provider, &d.role, &d.password).await?;
                    restrict_database(state, provider, &d.name, &d.role).await?;
                }
                // A connection shares it now: its login is a member of the
                // shared owner and restores as that owner.
                Some(owner)
                    if d.made
                        && platform_roles(&state.store, provider)
                            .await?
                            .owners
                            .contains(&owner) => {}
                Some(_) => {
                    return Err(Error::Conflict(format!(
                        "A database named {} already exists on this server and belongs to another role",
                        d.name
                    )));
                }
            }
            let _write = CONNECTION_WRITE.lock().await;
            if let Some(mut current) = STANDALONE.get(&state.store, &d.key()).await? {
                current.made = true;
                STANDALONE.upsert(&state.store, &current).await?;
            }
            Ok(())
        },
    )
    .await
}

async fn import<S: StateStore>(
    state: &AppState<S>,
    target: Target<'_>,
    file: &std::path::Path,
    format: ArchiveFormat,
    all_or_nothing: bool,
) -> Result<(), Error> {
    use progress::step;
    if let Target::Connection(c) = target {
        step(
            state,
            "consumer",
            "Checking import safety",
            "Connection is ready.",
            async {
                if c.status != "ready" {
                    return Err(Error::Conflict(
                        "Wait for the connection to become ready before importing".into(),
                    ));
                }
                // The consumer may be running: what it writes during a restore is
                // the Operator's to manage, as with any client of the database.
                state
                    .store
                    .get_application(&c.consumer_application_id)
                    .await?
                    .ok_or(Error::Missing)?;
                Ok(())
            },
        )
        .await?;
    }
    wait_ready(state, target.provider()).await?;
    if let Target::Standalone(d) = target {
        prepare_standalone(state, d).await?;
    }
    // A database that already holds data takes the import too: what clashes
    // fails the restore and shows the tool's error. All or nothing rolls the
    // whole restore back; without it the rest stays and the stage still
    // fails, so an import with errors never reads as a clean one.
    step(
        state,
        "restore",
        "Restoring PostgreSQL archive",
        "Archive restored using the consumer's restricted database role.",
        async {
            let (definition, _) = database(&state.store, target.provider()).await?;
            let result = state
                .docker
                .postgres(&runtime::Request::Restore {
                    container: container(target.provider()),
                    database: target.database().into(),
                    role: target.role().into(),
                    file: file.into(),
                    format,
                    all_or_nothing,
                    image: format!("postgres:{}-bookworm", definition.major),
                    password: target.password().into(),
                })
                .await;
            match result {
                Ok(_) => Ok(()),
                // pg_restore's own last error line, passwords cut out; the
                // stage shows its whole log.
                Err(crate::docker::DockerError::Command(failure, source))
                    if source.downcast_ref::<runtime::RestoreLog>().is_some() =>
                {
                    Err(Error::Unavailable(redact(
                        &failure,
                        &secrets(&state.store).await?,
                    )))
                }
                Err(e) => Err(Error::Runtime(e.to_string())),
            }
        },
    )
    .await?;
    step(
        state,
        "validate",
        "Validating imported database",
        "Imported database object count verified and saved.",
        async {
            let count = sql(
                state,
                target.provider(),
                target.database(),
                target.role(),
                RELATION_COUNT.into(),
            )
            .await?;
            let count: u64 = count.parse().map_err(|_| {
                Error::Runtime("Import completed but object validation failed".into())
            })?;
            let _write = CONNECTION_WRITE.lock().await;
            if let Target::Connection(c) = target {
                let mut current = CONNECTIONS
                    .get(&state.store, &c.id)
                    .await?
                    .ok_or(Error::Missing)?;
                current.imported_tables = Some(count);
                CONNECTIONS.upsert(&state.store, &current).await?;
            }
            if let Some(task) = audit::event_id()
                && let Some(mut import) = IMPORTS.get(&state.store, &task).await?
            {
                import.imported_objects = Some(count);
                IMPORTS.upsert(&state.store, &import).await?;
            }
            Ok(())
        },
    )
    .await
}

async fn require_stopped_consumer<S: StateStore>(
    state: &AppState<S>,
    consumer: &ApplicationRecord,
) -> Result<(), Error> {
    let stopped = if consumer.status != apps::STATUS_STOPPED {
        false
    } else if matches!(consumer.runtime, Runtime::Native(_)) {
        let observed = state
            .native
            .status(consumer)
            .await
            .map_err(|e| Error::Runtime(e.to_string()))?;
        !observed.running && !observed.intended_running
    } else {
        let mut containers: BTreeSet<_> = apps::containers_of(consumer)
            .into_iter()
            .map(|(_, name)| name)
            .collect();
        containers.extend(
            state
                .docker
                .application_containers(&consumer.id)
                .await
                .map_err(|e| Error::Runtime(e.to_string()))?,
        );
        let mut stopped = true;
        for name in containers {
            let observed = state
                .docker
                .container_state(&name)
                .await
                .map_err(|e| Error::Runtime(e.to_string()))?;
            stopped &=
                observed.is_none_or(|s| matches!(s.status.as_str(), "created" | "exited" | "dead"));
        }
        stopped
    };
    if !stopped {
        return Err(Error::Conflict(
            "Stop the consumer Application and wait for its processes to exit before continuing"
                .into(),
        ));
    }
    Ok(())
}

pub(crate) fn import_path(id: &str) -> Result<PathBuf, Error> {
    if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::Invalid("Invalid private import identifier".into()));
    }
    Ok(crate::file_store::state_dir()
        .join("postgres-imports")
        .join(id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        docker::{DockerRuntime, FakeDocker},
        store::FakeStateStore,
    };

    pub(super) fn reference(status: &str) -> Connection {
        Connection {
            id: "reference".into(),
            database_application_id: "provider".into(),
            consumer_application_id: "consumer".into(),
            variable: "DATABASE_URL".into(),
            database: "db_fixture".into(),
            role: "role_fixture".into(),
            password: "private-fixture".into(),
            status: status.into(),
            sql_revoked: false,
            native: false,
            task_id: None,
            imported_tables: None,
            owner: None,
            database_made: None,
        }
    }

    async fn fixture() -> (axum::Router, AppState<FakeStateStore>) {
        fixture_with_docker(Arc::new(FakeDocker::new())).await
    }

    pub(super) async fn fixture_with_docker(
        docker: Arc<dyn DockerRuntime>,
    ) -> (axum::Router, AppState<FakeStateStore>) {
        let store = FakeStateStore::new();
        store
            .store_state("dns_suffix", "example.invalid")
            .await
            .unwrap();
        store.store_state("api_key", "fixture-key").await.unwrap();
        for id in ["provider", "consumer"] {
            let app: ApplicationRecord = serde_json::from_value(serde_json::json!({
                "id":id,"name":id,"hostname":"","aliases":[],"image":"postgres:17-bookworm","status":"stopped","source":"compose","compose":"services:\n  app:\n    image: postgres:17-bookworm\n    command: sleep infinity\n","web_service":null,"web_port":null,"web_target_port":null,"development":null,"last_error":null,"publication":{"kind":"unpublished"},"network_policy":{"kind":"private","consumers":[]}
            })).unwrap();
            store.insert_application(&app).await.unwrap();
        }
        DATABASES
            .upsert(
                &store,
                &Database {
                    application_id: "provider".into(),
                    major: 17,
                    volume: "fixture_data".into(),
                    native_port: None,
                    custom_image: None,
                },
            )
            .await
            .unwrap();
        crate::build_platform(
            store,
            docker,
            Arc::new(crate::routes::FakeRoutes::new()),
            crate::metrics::Metrics::new(),
            Arc::new(crate::vms::LimaRuntime::default()),
            Arc::new(crate::dns_records::UnservedZone),
            None,
        )
    }

    #[tokio::test]
    async fn a_provider_with_backups_on_renders_its_own_bridge() {
        let (_, state) = fixture().await;
        let mut provider = state
            .store
            .get_application("provider")
            .await
            .unwrap()
            .unwrap();
        provider.network_policy = crate::store::NetworkPolicy::Private {
            consumers: vec!["consumer".into()],
        };
        let mut settings = backups::default_settings("provider");
        for enabled in [false, true] {
            settings.enabled = enabled;
            backups::SETTINGS
                .upsert(&state.store, &settings)
                .await
                .unwrap();
            let project = crate::apps::project_for(&state.store, &provider)
                .await
                .unwrap();
            let doc: serde_yaml::Value = serde_yaml::from_str(&project.yaml).unwrap();
            assert_eq!(
                doc["networks"].get("default").is_some(),
                enabled,
                "{}",
                project.yaml
            );
        }
    }

    #[tokio::test]
    async fn backup_egress_follows_enabled_backups_and_a_live_enable() {
        let store = FakeStateStore::new();
        assert!(!backup_egress(&store, "db").await.unwrap());
        let mut settings = backups::default_settings("db");
        settings.enabled = true;
        backups::SETTINGS.upsert(&store, &settings).await.unwrap();
        assert!(backup_egress(&store, "db").await.unwrap());

        settings.enabled = false;
        settings.change = Some(backups::Change {
            task_id: "task".into(),
            enable: true,
        });
        backups::SETTINGS.upsert(&store, &settings).await.unwrap();
        assert!(!backup_egress(&store, "db").await.unwrap());

        crate::collection::TASKS
            .replace_all(
                &store,
                &[crate::tasks::Task {
                    id: "task".into(),
                    action: "backup".into(),
                    subject: crate::audit::Subject::new("database", "db", "db"),
                    api_name: None,
                    status: "running".into(),
                    work: crate::tasks::Work::Prune,
                }],
            )
            .await
            .unwrap();
        assert!(backup_egress(&store, "db").await.unwrap());

        settings.change = Some(backups::Change {
            task_id: "task".into(),
            enable: false,
        });
        backups::SETTINGS.upsert(&store, &settings).await.unwrap();
        assert!(!backup_egress(&store, "db").await.unwrap());
    }

    #[tokio::test]
    async fn disconnect_waits_for_a_restarting_consumer_to_stop() {
        use axum::{
            body::{Body, to_bytes},
            http::{Request, StatusCode},
        };
        use tower::ServiceExt;
        let docker = FakeDocker::new();
        let restarting = docker.restarting.clone();
        let (router, state) = fixture_with_docker(Arc::new(docker)).await;
        let consumer = state
            .store
            .get_application("consumer")
            .await
            .unwrap()
            .unwrap();
        restarting.lock().unwrap().extend(
            crate::apps::containers_of(&consumer)
                .into_iter()
                .map(|(_, c)| c),
        );
        CONNECTIONS
            .upsert(&state.store, &reference("failed"))
            .await
            .unwrap();
        let request = Request::builder()
            .method("DELETE")
            .uri("/databases/provider/connections/reference")
            .header("authorization", "Bearer fixture-key")
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("Stop consumer, then disconnect again"));
        let kept = CONNECTIONS
            .get(&state.store, "reference")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(kept.status, "failed");
    }

    #[tokio::test]
    async fn connect_names_the_failed_connection_that_holds_the_variable() {
        use axum::{
            body::{Body, to_bytes},
            http::{Request, StatusCode},
        };
        use tower::ServiceExt;
        let (router, state) = fixture().await;
        CONNECTIONS
            .upsert(&state.store, &reference("failed"))
            .await
            .unwrap();
        state
            .store
            .set_application_outcome("provider", "running", None)
            .await
            .unwrap();
        let request = Request::builder()
            .method("POST")
            .uri("/databases/provider/connections")
            .header("authorization", "Bearer fixture-key")
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"consumer_application_id":"consumer","variable":"DATABASE_URL"}"#,
            ))
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        assert!(
            String::from_utf8_lossy(&body)
                .contains("A failed connection to provider holds DATABASE_URL. Disconnect it, then connect again"),
            "{}",
            String::from_utf8_lossy(&body)
        );
    }

    #[tokio::test]
    async fn removal_accepts_the_name_with_other_case_and_spaces() {
        use axum::{
            body::Body,
            http::{Request, StatusCode},
        };
        use tower::ServiceExt;
        let (router, _) = fixture().await;
        for (typed, expected) in [
            (" Provider ", StatusCode::ACCEPTED),
            ("provder", StatusCode::BAD_REQUEST),
        ] {
            let request = Request::builder()
                .method("DELETE")
                .uri("/databases/provider")
                .header("authorization", "Bearer fixture-key")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({"confirm_name": typed, "delete_data": false}).to_string(),
                ))
                .unwrap();
            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), expected, "{typed:?}");
        }
    }

    #[tokio::test]
    async fn a_restored_shared_database_keeps_its_owner_as_a_platform_role() {
        let store = FakeStateStore::new();
        STANDALONE
            .upsert(
                &store,
                &StandaloneDatabase {
                    database_application_id: "restored".into(),
                    name: "db_fixture".into(),
                    role: "role_fixture".into(),
                    password: "private-fixture".into(),
                    made: true,
                    owner: Some("owner_fixture".into()),
                },
            )
            .await
            .unwrap();
        let roles = platform_roles(&store, "restored").await.unwrap();
        assert!(roles.contains("role_fixture"));
        assert!(roles.owners.contains("owner_fixture"));
    }

    #[tokio::test]
    async fn revoke_accepted_during_connect_or_variable_apply_cannot_be_overwritten() {
        let store = FakeStateStore::new();
        for status in ["revoking", "revoked"] {
            CONNECTIONS
                .upsert(&store, &reference(status))
                .await
                .unwrap();
            // These are the late completions after SQL or a consumer redeploy.
            assert!(!mark_applying(&store, "reference").await.unwrap());
            assert!(finish_variable(&store, "reference", true).await.unwrap());
            assert_eq!(
                CONNECTIONS
                    .get(&store, "reference")
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                status
            );
        }
    }

    #[tokio::test]
    async fn queued_apply_after_revocation_removes_only_its_own_variable() {
        let (_, state) = fixture().await;
        let mut c = reference("revoking");
        c.sql_revoked = true;
        CONNECTIONS.upsert(&state.store, &c).await.unwrap();
        let definition = DATABASES
            .get(&state.store, "provider")
            .await
            .unwrap()
            .unwrap();
        state
            .store
            .set_env("consumer", "DATABASE_URL", &url(&c, &definition).unwrap())
            .await
            .unwrap();
        execute(
            &state,
            Operation::ApplyVariable {
                connection_id: c.id.clone(),
            },
        )
        .await
        .unwrap();
        assert!(
            state
                .store
                .get_env("consumer", "DATABASE_URL")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            CONNECTIONS
                .get(&state.store, &c.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "revoked"
        );
        // A queued duplicate cleanup cannot erase an Operator's newer value.
        state
            .store
            .set_env("consumer", "DATABASE_URL", "operator-owned")
            .await
            .unwrap();
        execute(
            &state,
            Operation::ApplyVariable {
                connection_id: c.id,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            state
                .store
                .get_env("consumer", "DATABASE_URL")
                .await
                .unwrap()
                .as_deref(),
            Some("operator-owned")
        );
    }

    #[tokio::test]
    async fn stopped_consumers_stay_stopped_until_start_applies_the_changed_variable() {
        for compose in [false, true] {
            let docker = Arc::new(FakeDocker::new());
            let (_, state) = fixture_with_docker(docker.clone()).await;
            let mut consumer = state
                .store
                .get_application("consumer")
                .await
                .unwrap()
                .unwrap();
            if !compose {
                consumer.compose = None;
                consumer.source = "image".into();
                state.store.insert_application(&consumer).await.unwrap();
            }
            apps::start_application(
                &state.store,
                docker.as_ref(),
                state.routes.as_ref(),
                "consumer",
            )
            .await
            .unwrap();
            apps::stop_application(
                &state.store,
                docker.as_ref(),
                state.routes.as_ref(),
                "consumer",
            )
            .await
            .unwrap();
            let mut c = reference("applying");
            CONNECTIONS.upsert(&state.store, &c).await.unwrap();
            let definition = DATABASES
                .get(&state.store, "provider")
                .await
                .unwrap()
                .unwrap();
            let expected = url(&c, &definition).unwrap();
            execute(
                &state,
                Operation::ApplyVariable {
                    connection_id: c.id.clone(),
                },
            )
            .await
            .unwrap();
            assert_eq!(
                state
                    .store
                    .get_env("consumer", "DATABASE_URL")
                    .await
                    .unwrap(),
                Some(expected.clone())
            );
            let stopped = state
                .store
                .get_application("consumer")
                .await
                .unwrap()
                .unwrap();
            require_stopped_consumer(&state, &stopped).await.unwrap();
            if !compose {
                assert!(
                    docker
                        .container_state(&apps::container_name_for("consumer"))
                        .await
                        .unwrap()
                        .is_none()
                );
            }
            apps::start_application(
                &state.store,
                docker.as_ref(),
                state.routes.as_ref(),
                "consumer",
            )
            .await
            .unwrap();
            if !compose {
                assert!(
                    docker.apps.lock().unwrap().iter().any(|container| container
                        .env
                        .contains(&format!("DATABASE_URL={expected}")))
                );
            } else {
                assert!(
                    docker
                        .projects
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|project| project.yaml.contains(&expected))
                );
            }

            apps::stop_application(
                &state.store,
                docker.as_ref(),
                state.routes.as_ref(),
                "consumer",
            )
            .await
            .unwrap();
            c.status = "revoking".into();
            c.sql_revoked = true;
            CONNECTIONS.upsert(&state.store, &c).await.unwrap();
            execute(
                &state,
                Operation::ApplyVariable {
                    connection_id: c.id.clone(),
                },
            )
            .await
            .unwrap();
            assert!(
                state
                    .store
                    .get_env("consumer", "DATABASE_URL")
                    .await
                    .unwrap()
                    .is_none()
            );
            let stopped = state
                .store
                .get_application("consumer")
                .await
                .unwrap()
                .unwrap();
            require_stopped_consumer(&state, &stopped).await.unwrap();
            apps::start_application(
                &state.store,
                docker.as_ref(),
                state.routes.as_ref(),
                "consumer",
            )
            .await
            .unwrap();
            if !compose {
                assert!(docker.apps.lock().unwrap().iter().all(|container| {
                    container
                        .env
                        .iter()
                        .all(|value| !value.starts_with("DATABASE_URL="))
                }));
            } else {
                assert!(
                    docker
                        .projects
                        .lock()
                        .unwrap()
                        .iter()
                        .all(|project| !project.yaml.contains(&expected))
                );
            }
        }
    }

    #[tokio::test]
    async fn consumer_tasks_get_their_own_id_inside_a_provider_task() {
        let (_, state) = fixture().await;
        let c = reference("applying");
        CONNECTIONS.upsert(&state.store, &c).await.unwrap();
        audit::EVENT_ID
            .scope(Some("provider-task".into()), async {
                queue_variable(&state, &c).await.unwrap();
                assert_eq!(audit::event_id().as_deref(), Some("provider-task"));
            })
            .await;
        let child = CONNECTIONS
            .get(&state.store, &c.id)
            .await
            .unwrap()
            .unwrap()
            .task_id
            .unwrap();
        assert_ne!(child, "provider-task");
        assert!(state.store.get_audit_event(&child).await.unwrap().is_some());
        assert!(
            state
                .store
                .get_audit_event("provider-task")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn cleanup_before_failed_sql_revocation_keeps_the_reference_active() {
        let docker = Arc::new(FakeDocker::new());
        let (_, state) = fixture_with_docker(docker.clone()).await;
        let mut provider = state
            .store
            .get_application("provider")
            .await
            .unwrap()
            .unwrap();
        provider.compose = Some(template(17).unwrap());
        state.store.insert_application(&provider).await.unwrap();
        state
            .store
            .set_env("provider", PASSWORD, "fixture-admin")
            .await
            .unwrap();
        let project = apps::project_for(&state.store, &provider).await.unwrap();
        docker.compose_up(&project).await.unwrap();
        docker.compose_stop(&project).await.unwrap();
        let c = reference("revoking");
        CONNECTIONS.upsert(&state.store, &c).await.unwrap();
        let definition = DATABASES
            .get(&state.store, "provider")
            .await
            .unwrap()
            .unwrap();
        state
            .store
            .set_env("consumer", "DATABASE_URL", &url(&c, &definition).unwrap())
            .await
            .unwrap();

        // Connect's consumer task can run before the provider's Disconnect.
        execute(
            &state,
            Operation::ApplyVariable {
                connection_id: c.id.clone(),
            },
        )
        .await
        .unwrap();
        assert!(
            execute(
                &state,
                Operation::Disconnect {
                    connection_id: c.id.clone()
                }
            )
            .await
            .is_err()
        );
        let current = CONNECTIONS.get(&state.store, &c.id).await.unwrap().unwrap();
        assert_eq!(current.status, "revoking");
        assert!(!current.sql_revoked);
        assert!(active_reference(&state.store, "provider").await.unwrap());
        assert!(
            managed_variable(&state.store, "consumer", "DATABASE_URL")
                .await
                .unwrap()
        );
        assert!(
            state
                .store
                .get_env("consumer", "DATABASE_URL")
                .await
                .unwrap()
                .is_none()
        );

        // A successful SQL retry still needs its following consumer cleanup.
        mark_sql_revoked(&state.store, &c.id).await.unwrap();
        assert_eq!(
            CONNECTIONS
                .get(&state.store, &c.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "revoking"
        );
        execute(
            &state,
            Operation::ApplyVariable {
                connection_id: c.id.clone(),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            CONNECTIONS
                .get(&state.store, &c.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "revoked"
        );
    }

    #[tokio::test]
    async fn connect_cannot_be_accepted_during_provider_removal() {
        use axum::{
            body::Body,
            http::{Request, StatusCode},
        };
        use tower::ServiceExt;

        let docker = Arc::new(test_runtime::PausedRemoval::default());
        let (router, state) = fixture_with_docker(docker.clone()).await;
        state
            .store
            .set_application_outcome("provider", "running", None)
            .await
            .unwrap();
        let remove_state = state.clone();
        let removal = tokio::spawn(async move {
            execute(
                &remove_state,
                Operation::Remove {
                    id: "provider".into(),
                    delete_data: false,
                },
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(1), docker.entered.notified())
            .await
            .unwrap();
        let request = Request::builder()
            .method("POST")
            .uri("/databases/provider/connections")
            .header("authorization", "Bearer fixture-key")
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"consumer_application_id":"consumer","variable":"DATABASE_URL"}"#,
            ))
            .unwrap();
        let mut connect = Box::pin(router.oneshot(request));
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut connect)
                .await
                .is_err()
        );
        docker.release.notify_one();
        removal.await.unwrap().unwrap();
        assert_eq!(connect.await.unwrap().status(), StatusCode::NOT_FOUND);
        assert!(CONNECTIONS.list(&state.store).await.unwrap().is_empty());
        assert!(
            state
                .store
                .get_application("provider")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn detail_reports_the_size_docker_measured_for_the_volume() {
        use axum::{
            body::{Body, to_bytes},
            http::Request,
        };
        use tower::ServiceExt;
        let docker = FakeDocker::new();
        docker
            .volumes
            .lock()
            .unwrap()
            .insert("fixture_data".into(), 50_331_648);
        let (router, _) = fixture_with_docker(Arc::new(docker)).await;
        let request = Request::builder()
            .uri("/databases/provider")
            .header("authorization", "Bearer fixture-key")
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap())
                .unwrap();
        assert_eq!(body["volume_bytes"], 50_331_648);
    }

    #[tokio::test]
    async fn an_upload_is_listed_with_its_file_consumer_and_task() {
        use axum::{
            body::{Body, to_bytes},
            http::{Request, StatusCode},
        };
        use tower::ServiceExt;
        let (router, state) = fixture().await;
        CONNECTIONS
            .upsert(&state.store, &reference("ready"))
            .await
            .unwrap();
        let request = Request::builder()
            .method("POST")
            .uri("/databases/provider/connections/reference/import")
            .header("authorization", "Bearer fixture-key")
            .header("x-upload-name", "%2Fhome%2Fseba%2Fmochi%20cut%0A.dump")
            .body(Body::from(&b"PGDMP archive bytes"[..]))
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let accepted: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap())
                .unwrap();
        let request = Request::builder()
            .uri("/databases/provider/imports")
            .header("authorization", "Bearer fixture-key")
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let listed: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap())
                .unwrap();
        let import = &listed[0];
        assert_eq!(import["task_id"], accepted["task_id"]);
        assert_eq!(
            import["file_name"], "mochi cut.dump",
            "no path, no control characters"
        );
        assert_eq!(import["file_bytes"], 19);
        assert_eq!(import["consumer_application_id"], "consumer");
        assert_eq!(import["task"]["id"], accepted["task_id"]);
    }

    #[test]
    fn dumps_are_told_apart_by_their_first_bytes() {
        let mut tar = vec![0u8; 512];
        tar[257..262].copy_from_slice(b"ustar");
        assert_eq!(
            ArchiveFormat::detect_bytes(b"PGDMP\x01\x0e"),
            Some(ArchiveFormat::Custom)
        );
        assert_eq!(ArchiveFormat::detect_bytes(&tar), Some(ArchiveFormat::Tar));
        assert_eq!(
            ArchiveFormat::detect_bytes(b"--\n-- PostgreSQL database dump\n--\n"),
            Some(ArchiveFormat::Sql)
        );
        assert_eq!(
            ArchiveFormat::detect_bytes(b"\x1f\x8b\x08gzip"),
            None,
            "compressed: the Operator says what it is"
        );
        assert_eq!(ArchiveFormat::detect_bytes(b"hello"), None);
        let directory =
            std::env::temp_dir().join(format!("sf-dump-{:032x}", rand::random::<u128>()));
        std::fs::create_dir_all(&directory).unwrap();
        assert_eq!(
            ArchiveFormat::detect(&directory),
            None,
            "a directory without toc.dat"
        );
        std::fs::write(directory.join("toc.dat"), b"PGDMP").unwrap();
        assert_eq!(
            ArchiveFormat::detect(&directory),
            Some(ArchiveFormat::Directory)
        );
        let fifo = directory.join("pipe");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(ArchiveFormat::detect(&fifo), None, "a pipe is never opened");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn an_upload_of_unknown_type_needs_the_operator_to_name_it() {
        use axum::{
            body::Body,
            http::{Request, StatusCode},
        };
        use tower::ServiceExt;
        let (router, state) = fixture().await;
        CONNECTIONS
            .upsert(&state.store, &reference("ready"))
            .await
            .unwrap();
        let upload = |format: Option<&str>| {
            let mut request = Request::builder()
                .method("POST")
                .uri("/databases/provider/connections/reference/import")
                .header("authorization", "Bearer fixture-key");
            if let Some(format) = format {
                request = request.header("x-import-format", format);
            }
            request
                .body(Body::from(&b"\x1f\x8b compressed"[..]))
                .unwrap()
        };
        let refused = router.clone().oneshot(upload(None)).await.unwrap();
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        assert!(IMPORTS.list(&state.store).await.unwrap().is_empty());
        let accepted = router.oneshot(upload(Some("sql"))).await.unwrap();
        assert_eq!(accepted.status(), StatusCode::ACCEPTED);
    }

    #[tokio::test]
    async fn a_dump_on_the_host_imports_from_its_path() {
        use axum::{
            body::{Body, to_bytes},
            http::{Request, StatusCode},
        };
        use tower::ServiceExt;
        let (router, state) = fixture().await;
        CONNECTIONS
            .upsert(&state.store, &reference("ready"))
            .await
            .unwrap();
        let dump =
            std::env::temp_dir().join(format!("sf-dump-{:032x}.sql", rand::random::<u128>()));
        std::fs::write(
            &dump,
            b"--\n-- PostgreSQL database dump\nCREATE TABLE t (id int);\n",
        )
        .unwrap();
        let request = |path: &str| {
            Request::builder()
                .method("POST")
                .uri("/databases/provider/connections/reference/import-path")
                .header("authorization", "Bearer fixture-key")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::json!({ "path": path }).to_string()))
                .unwrap()
        };
        let response = router
            .clone()
            .oneshot(request(dump.to_str().unwrap()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let accepted: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap())
                .unwrap();
        let import = IMPORTS
            .get(&state.store, accepted["task_id"].as_str().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(import.file_name, dump.display().to_string());
        assert_eq!(import.file_bytes, std::fs::metadata(&dump).unwrap().len());
        assert!(dump.exists(), "the Operator's file is never moved");
        // A directory that links back to itself is sized without looping.
        let looped = std::env::temp_dir().join(format!("sf-dump-{:032x}", rand::random::<u128>()));
        std::fs::create_dir_all(&looped).unwrap();
        std::fs::write(looped.join("toc.dat"), b"PGDMP").unwrap();
        std::os::unix::fs::symlink(&looped, looped.join("a")).unwrap();
        std::os::unix::fs::symlink(&looped, looped.join("b")).unwrap();
        assert_eq!(super::api::size_of(&looped), 5);
        std::fs::remove_dir_all(looped).unwrap();
        assert_eq!(
            router
                .oneshot(request("relative/dump.sql"))
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        std::fs::remove_file(dump).unwrap();
    }

    #[tokio::test]
    async fn a_database_remembers_its_last_fifty_imports() {
        let (_, state) = fixture().await;
        for n in 0..52 {
            remember_import(
                &state.store,
                &Import {
                    task_id: format!("task-{n:02}"),
                    database_application_id: "provider".into(),
                    connection_id: "reference".into(),
                    consumer_application_id: "consumer".into(),
                    file_name: "a.dump".into(),
                    file_bytes: 1,
                    created_at: format!("2026-10-16T10:{n:02}:00Z"),
                    imported_objects: None,
                    database: None,
                },
            )
            .await
            .unwrap();
        }
        let kept = IMPORTS.list(&state.store).await.unwrap();
        assert_eq!(kept.len(), IMPORTS_KEPT);
        assert!(
            kept.iter()
                .all(|import| import.task_id != "task-00" && import.task_id != "task-01")
        );
    }

    #[tokio::test]
    async fn connection_reveal_requires_authentication_and_metadata_has_no_password() {
        use axum::{
            body::{Body, to_bytes},
            http::{Request, StatusCode},
        };
        use tower::ServiceExt;
        let (router, state) = fixture().await;
        CONNECTIONS
            .upsert(&state.store, &reference("ready"))
            .await
            .unwrap();
        let request = Request::builder()
            .method("POST")
            .uri("/databases/provider/connections/reference/reveal")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            router.clone().oneshot(request).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        let request = Request::builder()
            .uri("/databases/provider")
            .header("authorization", "Bearer fixture-key")
            .body(Body::empty())
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        assert!(!String::from_utf8_lossy(&body).contains("private-fixture"));
        let request = Request::builder()
            .method("POST")
            .uri("/databases/provider/connections/reference/reveal")
            .header("authorization", "Bearer fixture-key")
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response.headers()["cache-control"]
                .to_str()
                .unwrap()
                .contains("no-store")
        );
    }

    #[tokio::test]
    async fn managed_database_cannot_be_overwritten_or_removed_through_ordinary_app_paths() {
        let (_, state) = fixture().await;
        assert!(matches!(
            apps::prepare_update(&state.store, "provider", apps::ApplicationUpdate::default())
                .await,
            Err(apps::DeployError::Connectivity(_))
        ));
        let provider = state
            .store
            .get_application("provider")
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            apps::require_removable(&state.store, &provider).await,
            Err(apps::RemoveError::ManagedDatabase)
        ));
        CONNECTIONS
            .upsert(&state.store, &reference("connecting"))
            .await
            .unwrap();
        let consumer = state
            .store
            .get_application("consumer")
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            apps::require_removable(&state.store, &consumer).await,
            Err(apps::RemoveError::ConnectionsExist)
        ));
    }
    #[test]
    fn template_has_durable_storage_and_no_listener_or_plain_credentials() {
        assert_eq!(MAJORS, [16, 17, 18, 19]);
        for (major, mount) in [
            (16, "data:/var/lib/postgresql/data"),
            (17, "data:/var/lib/postgresql/data"),
            (18, "data:/var/lib/postgresql"),
            (19, "data:/var/lib/postgresql"),
        ] {
            let yaml = template(major).unwrap();
            let value: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
            assert_eq!(
                value["services"]["database"]["image"],
                format!("postgres:{major}-bookworm")
            );
            assert!(value["services"]["database"].get("ports").is_none());
            assert_eq!(
                value["services"]["database"]["volumes"],
                serde_yaml::to_value(vec![mount]).unwrap()
            );
            assert!(
                value["services"]["database"]["environment"]
                    .get("PGDATA")
                    .is_none()
            );
            assert!(yaml.contains("${SF_POSTGRES_PASSWORD:?"));
        }
        assert!(template(15).is_err());
        assert!(template(20).is_err());
    }
    #[test]
    fn a_server_runs_the_custom_image_it_was_created_from() {
        let yaml = template_with(17, "sf-img-abc:123", None).unwrap();
        assert!(yaml.contains("    image: sf-img-abc:123\n"), "{yaml}");
        assert!(!yaml.contains("postgres:17-bookworm"), "{yaml}");
        // A record written before custom images still reads, as the official image.
        let old: Database = serde_json::from_str(
            r#"{"application_id":"a","major":17,"volume":"v","native_port":null}"#,
        )
        .unwrap();
        assert!(old.custom_image.is_none());
    }
    #[test]
    fn the_major_version_is_read_from_what_postgres_prints() {
        assert_eq!(
            major_of("postgres (PostgreSQL) 17.6 (Debian 17.6-1.pgdg12+1)\n"),
            Some(17)
        );
        assert_eq!(major_of("postgres (PostgreSQL) 18beta1"), Some(18));
        assert_eq!(major_of("pgbackrest 2.54"), None);
        assert_eq!(major_of(""), None);
    }
    #[test]
    fn upload_ids_cannot_escape_private_storage() {
        assert!(import_path("../../other").is_err());
        assert!(import_path(&secret()).is_ok());
    }
    #[test]
    fn redaction_cuts_managed_passwords_and_passwords_where_postgres_writes_them() {
        let secrets = vec!["s3cret-managed-password".to_owned()];
        let text = "env SF_POSTGRES_PASSWORD=s3cret-managed-password\nDATABASE_URL=postgresql://role_x:other-pass@db:5432/db_x\nCREATE ROLE role_x LOGIN PASSWORD 'it''s-secret'\nPOSTGRES_PASSWORD: \"quoted\"\nfailed to create network: all predefined address pools have been fully subnetted";
        let cut = redact(text, &secrets);
        for secret in [
            "s3cret-managed-password",
            "other-pass",
            "it''s-secret",
            "quoted",
        ] {
            assert!(!cut.contains(secret), "{cut}");
        }
        assert!(
            cut.contains("postgresql://role_x:***@db:5432/db_x"),
            "{cut}"
        );
        assert!(
            cut.contains("CREATE ROLE role_x LOGIN PASSWORD '***'"),
            "{cut}"
        );
        assert!(cut.contains("all predefined address pools have been fully subnetted"));
    }
}
