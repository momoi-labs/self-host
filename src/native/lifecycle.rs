//! Application lifecycle on the existing N1 launcher and N2 s6 tree.

use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use tokio::sync::mpsc;

#[cfg(not(target_os = "macos"))]
use super::CgroupRoot;
use super::account_name_for;
use super::supervision::{
    ServiceDefinition, ServiceStatus, SlotStatus, Supervisor, slot_service_id,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::{AccountName, ProvisionRequest, provision};
use crate::apps::{self, ApplicationRecord, DeployError};
use crate::error::ErrorReport;
use crate::routes::RouteStore;
use crate::store::{NativeDefinition, Publication, Runtime, StateStore};

const STARTUP: Duration = Duration::from_secs(15);
const STOP: Duration = Duration::from_secs(15);
pub const MAX_REPLICAS: u32 = 64;

/// Desired s6 slot keys for an Application with `replicas`. Slot 1 is
/// always `None`, the legacy `<id>` service, so scaling never replaces it.
pub fn desired_slots(replicas: u32) -> Vec<Option<u32>> {
    std::iter::once(None)
        .chain((2..=replicas).map(Some))
        .collect()
}

/// Slot 1 runs in the base working directory. Slot `k >= 2` runs in
/// `<base>/slots/<k>`.
pub fn slot_working_dir(base: &Path, slot: Option<u32>) -> PathBuf {
    match slot {
        None | Some(1) => base.to_path_buf(),
        Some(k) => base.join("slots").join(k.to_string()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcilePlan {
    /// Existing services not in `desired`, ordered highest-slot first.
    pub remove: Vec<Option<u32>>,
    /// Existing services in `desired` whose config is unchanged (no restart).
    pub keep_in_place: Vec<Option<u32>>,
    /// Existing services in `desired` whose config changed (stop + replace).
    pub replace: Vec<Option<u32>>,
    /// New services in `desired` not yet created (prepare + start).
    pub prepare: Vec<Option<u32>>,
}

/// Computes a deterministic reconciliation plan between existing and desired
/// slot service keys. Scaling `2 -> 4` or `4 -> 2` keeps existing healthy
/// slots in `keep_in_place` so they are never restarted.
pub fn plan_reconcile(
    existing: &[Option<u32>],
    desired: &[Option<u32>],
    unchanged: impl Fn(Option<u32>) -> bool,
) -> ReconcilePlan {
    let mut remove: Vec<Option<u32>> = existing
        .iter()
        .copied()
        .filter(|slot| !desired.contains(slot))
        .collect();
    remove.sort();
    remove.reverse();
    let mut keep_in_place = Vec::new();
    let mut replace = Vec::new();
    let mut prepare = Vec::new();
    for &slot in desired {
        if !existing.contains(&slot) {
            prepare.push(slot);
        } else if unchanged(slot) {
            keep_in_place.push(slot);
        } else {
            replace.push(slot);
        }
    }
    ReconcilePlan {
        remove,
        keep_in_place,
        replace,
        prepare,
    }
}

/// Validates an optional 1-based slot target against a native Application's
/// configured replica count, returning the effective replica count.
pub fn validate_slot_target(record: &ApplicationRecord, slot: Option<u32>) -> Result<u32> {
    let replicas = match &record.runtime {
        Runtime::Native(def) => def.replicas.max(1),
        _ => bail!("slot targeting is only supported for native Applications"),
    };
    if let Some(target) = slot
        && (target == 0 || target > replicas)
    {
        bail!("slot {target} is out of range for replicas = {replicas}");
    }
    Ok(replicas)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn target_service_ids(record: &ApplicationRecord, slot: Option<u32>) -> Result<Vec<(u32, String)>> {
    let replicas = validate_slot_target(record, slot)?;
    let slots: Vec<u32> = slot
        .map(|k| vec![k])
        .unwrap_or_else(|| (1..=replicas).collect());
    Ok(slots
        .into_iter()
        .map(|k| (k, slot_service_id(&record.id, Some(k))))
        .collect())
}

/// Runs `action` on every slot and reports each failure by slot. A single
/// target keeps its original error.
fn for_each_slot<T>(
    targets: impl IntoIterator<Item = (u32, T)>,
    mut action: impl FnMut(&T) -> Result<()>,
) -> Result<()> {
    let mut failures = Vec::new();
    let mut count = 0;
    for (slot, target) in targets {
        count += 1;
        if let Err(error) = action(&target) {
            failures.push((slot, error));
        }
    }
    match failures.len() {
        0 => Ok(()),
        1 if count == 1 => Err(failures.remove(0).1),
        _ => bail!(
            "{}",
            failures
                .iter()
                .map(|(slot, error)| format!("slot {slot}: {error:#}"))
                .collect::<Vec<_>>()
                .join("; ")
        ),
    }
}

/// Creates `<working_dir>/slots/<k>` for the Application Account. It walks
/// from the home with no-follow directory descriptors, so a symlink the
/// account planted cannot redirect the privileged chown outside its home.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn ensure_slot_dir(home: &Path, working_dir: &Path, uid: u32, gid: u32) -> Result<()> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    let relative = working_dir
        .strip_prefix(home)
        .context("native slot directory is outside the Application data home")?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let path = CString::new(home.as_os_str().as_bytes())?;
    let fd = unsafe { libc::open(path.as_ptr(), flags) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).context("open Application data home");
    }
    let mut current = unsafe { OwnedFd::from_raw_fd(fd) };
    let components: Vec<_> = relative.components().collect();
    let create_from = components.len().saturating_sub(2);
    for (index, component) in components.iter().enumerate() {
        let Component::Normal(name) = component else {
            bail!("native slot directory must not contain '.' or '..'");
        };
        let name = CString::new(name.as_bytes())?;
        let mut created = false;
        if index >= create_from {
            if unsafe { libc::mkdirat(current.as_raw_fd(), name.as_ptr(), 0o750) } == 0 {
                created = true;
            } else {
                let error = std::io::Error::last_os_error();
                if error.kind() != std::io::ErrorKind::AlreadyExists {
                    return Err(error).context("create native slot directory");
                }
            }
        }
        let fd = unsafe { libc::openat(current.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error()).with_context(|| {
                format!(
                    "native slot directory must be a real directory, never a symlink: {}",
                    working_dir.display()
                )
            });
        }
        current = unsafe { OwnedFd::from_raw_fd(fd) };
        if created
            && (unsafe { libc::fchown(current.as_raw_fd(), uid, gid) } != 0
                || unsafe { libc::fchmod(current.as_raw_fd(), 0o750) } != 0)
        {
            return Err(std::io::Error::last_os_error()).context("own native slot directory");
        }
    }
    Ok(())
}

/// Every implementation runs commands through N1/N2. The API can inject this
/// boundary without making Docker pretend to be a native process supervisor.
#[allow(
    clippy::double_must_use,
    reason = "async_trait adds must_use to methods that already return must-use Futures"
)]
#[async_trait]
pub trait NativeRuntime: Send + Sync {
    async fn deploy(
        &self,
        record: &ApplicationRecord,
        env: Vec<(String, String)>,
        running: bool,
    ) -> Result<()>;
    async fn build_git(
        &self,
        _: &ApplicationRecord,
        _: super::git::BuildInput,
        _: Vec<(String, String)>,
    ) -> Result<()> {
        bail!("native Git builds are unavailable on this Host")
    }
    async fn start(&self, record: &ApplicationRecord, slot: Option<u32>) -> Result<()>;
    async fn stop(&self, record: &ApplicationRecord, slot: Option<u32>) -> Result<()>;
    async fn restart(&self, record: &ApplicationRecord, slot: Option<u32>) -> Result<()>;
    /// Retires the Application's service and account. Its home stays,
    /// root-owned, unless `delete_data` asks for it to go too.
    async fn remove(&self, record: &ApplicationRecord, delete_data: bool) -> Result<()>;
    async fn status(&self, record: &ApplicationRecord) -> Result<ServiceStatus>;
    async fn logs(
        &self,
        record: &ApplicationRecord,
        slot: Option<u32>,
    ) -> Result<mpsc::Receiver<String>>;
    async fn open_terminal(
        &self,
        _: &ApplicationRecord,
        _: Vec<(String, String)>,
        _: crate::terminal::Size,
    ) -> Result<crate::terminal::Session> {
        bail!("native terminals are unavailable on this Host")
    }
    async fn sample(&self, _: &ApplicationRecord) -> Result<Option<crate::metrics::AppSample>> {
        Ok(None)
    }
    /// Every process in the Application's tree, terminals included.
    async fn processes(&self, _: &ApplicationRecord) -> Result<Vec<crate::processes::Process>> {
        bail!("This Host cannot list a native Application's processes yet.")
    }
}

#[cfg(target_os = "macos")]
pub type HostRuntime = super::macos::HelperRuntime;
#[cfg(not(target_os = "macos"))]
pub type HostRuntime = S6Runtime;

#[derive(Debug, Clone)]
pub struct S6Runtime {
    root: PathBuf,
    binary: PathBuf,
    build_binary: PathBuf,
    data_root: PathBuf,
    #[cfg(not(target_os = "macos"))]
    cgroup_root: Option<PathBuf>,
    #[cfg(target_os = "linux")]
    samples: std::sync::Arc<std::sync::Mutex<super::metrics::Sampler>>,
}

impl Default for S6Runtime {
    fn default() -> Self {
        Self {
            #[cfg(not(target_os = "macos"))]
            root: "/var/lib/self-host/native".into(),
            #[cfg(target_os = "macos")]
            root: super::macos::ROOT.into(),
            #[cfg(not(target_os = "macos"))]
            binary: "/usr/local/bin/self-host".into(),
            #[cfg(target_os = "macos")]
            binary: super::macos::HELPER.into(),
            #[cfg(not(target_os = "macos"))]
            build_binary: "/usr/libexec/self-host/native-source-build".into(),
            #[cfg(target_os = "macos")]
            build_binary: super::macos::HELPER.into(),
            #[cfg(not(target_os = "macos"))]
            data_root: crate::paths::native_data_root()
                .unwrap_or_else(|| "/var/lib/self-host/native-data".into()),
            #[cfg(target_os = "macos")]
            data_root: super::macos::DATA.into(),
            #[cfg(not(target_os = "macos"))]
            cgroup_root: None,
            #[cfg(target_os = "linux")]
            samples: Default::default(),
        }
    }
}

impl S6Runtime {
    /// Explicit paths are for a protected, disposable Linux fixture.
    #[cfg(not(target_os = "macos"))]
    pub fn at(root: PathBuf, binary: PathBuf, cgroup_root: PathBuf, data_root: PathBuf) -> Self {
        let build_binary = binary.with_file_name("native-source-build");
        Self {
            root,
            binary,
            build_binary,
            data_root,
            cgroup_root: Some(cgroup_root),
            #[cfg(target_os = "linux")]
            samples: Default::default(),
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn supervisor(&self) -> Result<Supervisor> {
        let cgroup = match &self.cgroup_root {
            Some(path) => path.clone(),
            None => PathBuf::from(
                std::fs::read_to_string(self.root.join("cgroup-root"))
                    .context("native supervision is unavailable; enable self-host-native.service")?
                    .trim(),
            ),
        };
        Supervisor::connect(
            self.root.clone(),
            self.binary.clone(),
            CgroupRoot::at(cgroup)?,
        )
    }

    #[cfg(target_os = "macos")]
    fn supervisor(&self) -> Result<Supervisor> {
        Supervisor::connect(self.root.clone(), self.binary.clone())
    }

    pub fn home(&self, id: &str) -> Result<PathBuf> {
        account_name_for(id)?;
        Ok(self.data_root.join(id))
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn setup(
        &self,
        record: &ApplicationRecord,
        env: Vec<(String, String)>,
    ) -> Result<ServiceDefinition> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let definition = definition(record)?;
        validate_environment(&env)?;
        // This parent must be traversable by Application Accounts, unlike the
        // private supervisor root. Its ancestors must remain root controlled.
        if !self.data_root.exists() {
            protected_parent(self.data_root.parent().context("data root has no parent")?)?;
            std::fs::create_dir(&self.data_root)?;
            std::fs::set_permissions(&self.data_root, std::fs::Permissions::from_mode(0o711))?;
        }
        protected_parent(&self.data_root)?;
        // An Application Account walks down to its home, so a data directory
        // the Operator made 0700 would fail later as a bare permission error.
        for ancestor in self.data_root.ancestors() {
            if std::fs::metadata(ancestor)?.mode() & 0o001 == 0 {
                bail!(
                    "native Applications cannot reach {}: give {} execute permission for others (chmod o+x)",
                    self.data_root.display(),
                    ancestor.display()
                );
            }
        }
        let home = self.home(&record.id)?;
        if home.exists() {
            let metadata = std::fs::symlink_metadata(&home)?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                bail!("Application data home must be a directory, never a symlink");
            }
        }
        let account = AccountName::parse(&definition.account)?;
        match super::identity::verify_owned(&ProvisionRequest {
            application_id: &record.id,
            account: &account,
            home: &home,
        }) {
            Ok(_) | Err(super::ProvisionError::Identity(super::IdentityError::Unknown(_))) => (),
            Err(error) => return Err(error.into()),
        }
        let identity = provision(&ProvisionRequest {
            application_id: &record.id,
            account: &account,
            home: &home,
        })?;
        if identity.home != home || std::fs::symlink_metadata(&home)?.uid() != identity.uid {
            bail!("Application Account does not own its dedicated data home");
        }
        let working_dir = if record.git_build.is_some() || record.git.is_none() {
            super::git::working_dir(&home, record)?
        } else {
            home.clone()
        };
        let command = if definition.worker.is_some() {
            let mut command = vec![
                self.binary.display().to_string(),
                "native-worker-run".into(),
                "--port".into(),
                definition
                    .port
                    .context("Worker requires a Web Target")?
                    .to_string(),
            ];
            for (key, _) in &env {
                command.extend(["--variable".into(), key.clone()]);
            }
            command
        } else {
            definition.command.clone()
        };
        Ok(ServiceDefinition {
            application_id: record.id.clone(),
            account: definition.account.clone(),
            command,
            working_dir,
            environment: env,
            limits: definition.limits.clone(),
            recipe: definition.recipe.clone(),
            git_build: None,
            build_binary: None,
            readiness: None,
            startup_timeout_ms: STARTUP.as_millis() as u64,
            stop_grace_ms: 1000,
            slot: None,
            replicas: Some(definition.replicas.max(1)),
            slot_dir: None,
        })
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn setup(&self, _: &ApplicationRecord, _: Vec<(String, String)>) -> Result<ServiceDefinition> {
        bail!("native Applications require Linux or macOS")
    }

    fn start_checked_service(
        &self,
        supervisor: &Supervisor,
        record: &ApplicationRecord,
        service_id: &str,
    ) -> Result<()> {
        let result = supervisor
            .start(service_id, STARTUP)
            .and_then(|_| self.wait_for_web(record));
        if result.is_err() {
            let _ = supervisor.stop(service_id, STOP);
        }
        result
    }

    #[cfg(target_os = "linux")]
    fn wait_for_web(&self, record: &ApplicationRecord) -> Result<()> {
        if record.publication == Publication::Unpublished {
            return Ok(());
        }
        let definition = definition(record)?;
        let port = definition.port.context("native Web Target needs a port")?;
        let uid = super::resolve(&AccountName::parse(&definition.account)?)?.uid;
        let deadline = std::time::Instant::now() + STARTUP;
        loop {
            if private_listener(port, uid)? {
                std::net::TcpStream::connect_timeout(
                    &([127, 0, 0, 1], port).into(),
                    Duration::from_millis(250),
                )?;
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                bail!(
                    "native Web Target did not listen on 127.0.0.1:{port} under its Application Account; inspect Application logs"
                );
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn wait_for_web(&self, _: &ApplicationRecord) -> Result<()> {
        bail!("native Applications require Linux or macOS")
    }

    #[cfg(target_os = "macos")]
    fn wait_for_web(&self, record: &ApplicationRecord) -> Result<()> {
        if record.publication == Publication::Unpublished {
            return Ok(());
        }
        let definition = definition(record)?;
        let port = definition.port.context("native Web Target needs a port")?;
        let uid = super::resolve(&AccountName::parse(&definition.account)?)?.uid;
        let deadline = std::time::Instant::now() + STARTUP;
        loop {
            let pid = self
                .supervisor()?
                .status(&record.id)?
                .runner_pid
                .context("native runner stopped before readiness")?;
            if super::macos::private_listener(port, uid, pid)? {
                std::net::TcpStream::connect_timeout(
                    &([127, 0, 0, 1], port).into(),
                    Duration::from_millis(250),
                )?;
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                bail!("native Web Target did not bind its loopback port; inspect Application logs");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce(Self) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let runtime = self.clone();
        tokio::task::spawn_blocking(move || work(runtime)).await?
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn protected_parent(path: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    if !path.is_absolute()
        || path
            .components()
            .any(|c| !matches!(c, Component::RootDir | Component::Normal(_)))
    {
        bail!("native data root must be an absolute path without '..'");
    }
    for ancestor in path.ancestors() {
        let metadata = std::fs::symlink_metadata(ancestor)?;
        if metadata.file_type().is_symlink() || metadata.uid() != 0 || metadata.mode() & 0o022 != 0
        {
            bail!(
                "native data root and ancestors must be root-owned, without symlinks or write access for other accounts"
            );
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn private_listener(port: u16, uid: u32) -> Result<bool> {
    let mut ready = false;
    for (path, loopback) in [
        ("/proc/net/tcp", "0100007F"),
        ("/proc/net/tcp6", "00000000000000000000000001000000"),
    ] {
        for line in std::fs::read_to_string(path)?.lines().skip(1) {
            let fields: Vec<_> = line.split_whitespace().collect();
            if fields.len() < 8 || fields[3] != "0A" {
                continue;
            }
            let Some((address, encoded_port)) = fields[1].split_once(':') else {
                continue;
            };
            if u16::from_str_radix(encoded_port, 16).ok() != Some(port) {
                continue;
            }
            if address != loopback || fields[7].parse::<u32>().ok() != Some(uid) {
                bail!(
                    "native Web Target port {port} must be bound only to loopback by its Application Account"
                );
            }
            if path == "/proc/net/tcp" {
                ready = true;
            }
        }
    }
    Ok(ready)
}

#[async_trait]
impl NativeRuntime for S6Runtime {
    async fn build_git(
        &self,
        record: &ApplicationRecord,
        input: super::git::BuildInput,
        env: Vec<(String, String)>,
    ) -> Result<()> {
        input.validate()?;
        let record = record.clone();
        self.blocking(move |runtime| {
            let supervisor = runtime.supervisor()?;
            let mut service = runtime.setup(&record, env)?;
            service.application_id = super::git::build_id(&record.id);
            service.command = vec!["/usr/bin/false".into()];
            service.working_dir = runtime.home(&record.id)?;
            service.git_build = Some(input);
            service.build_binary = Some(runtime.build_binary.clone());
            if supervisor.exists(&service.application_id)? {
                supervisor.replace(&service, STOP)?;
            } else {
                supervisor.prepare(&service)?;
            }
            // Linux uses a separate candidate cgroup. Darwin reuses the existing
            // s6 preparation runner and its foreground process-group cleanup.
            supervisor.prepare_environment(&service)
        })
        .await
    }

    async fn deploy(
        &self,
        record: &ApplicationRecord,
        env: Vec<(String, String)>,
        running: bool,
    ) -> Result<()> {
        let record = record.clone();
        self.blocking(move |runtime| {
            let supervisor = runtime.supervisor()?;
            let base = runtime.setup(&record, env)?;
            let def = definition(&record)?;
            let replicas = def.replicas.max(1);
            let home = runtime.home(&record.id)?;
            let desired = desired_slots(replicas);
            let existing = supervisor.list_slots(&record.id)?;
            let build_slot_def = |slot: Option<u32>| -> ServiceDefinition {
                let working_dir = slot_working_dir(&base.working_dir, slot);
                let mut d = base.clone();
                d.slot = slot;
                d.replicas = Some(replicas);
                d.slot_dir = Some(working_dir.clone());
                d.working_dir = working_dir;
                d
            };
            // Each surviving slot keeps its own run intent. New slots follow
            // the Application's intent.
            let intent: std::collections::HashMap<Option<u32>, bool> = existing
                .iter()
                .map(|&slot| {
                    let sid = slot_service_id(&record.id, slot);
                    let intended = supervisor
                        .status(&sid)
                        .map(|s| s.intended_running)
                        .unwrap_or(running);
                    (slot, intended)
                })
                .collect();

            // Determine whether the environment recipe is already satisfied so
            // scaling up/down never stops healthy slots to re-run mise setup.
            let recipe_satisfied = if base.recipe.is_empty() {
                true
            } else {
                let fingerprint = base.environment_fingerprint();
                let shared = runtime
                    .root
                    .join("receipts")
                    .join(format!("{}.sha256", record.id));
                let shared_ok = shared.exists()
                    && std::fs::read_to_string(&shared).ok().as_deref() == Some(&fingerprint);
                shared_ok
                    || existing.iter().any(|&slot| {
                        let sid = slot_service_id(&record.id, slot);
                        let p = runtime
                            .root
                            .join("services")
                            .join(sid)
                            .join("data/recipe-sha256");
                        p.exists()
                            && std::fs::read_to_string(&p).ok().as_deref() == Some(&fingerprint)
                    })
            };

            if !recipe_satisfied {
                for &slot in &existing {
                    let sid = slot_service_id(&record.id, slot);
                    supervisor.stop(&sid, STOP)?;
                }
            }

            let plan = plan_reconcile(&existing, &desired, |slot| {
                if !recipe_satisfied {
                    return false;
                }
                let sid = slot_service_id(&record.id, slot);
                let target = build_slot_def(slot);
                supervisor
                    .read_definition(&sid)
                    .ok()
                    .flatten()
                    .is_some_and(|stored| stored.config_matches(&target))
            });

            // 1. Gracefully stop and remove excess slot services. Slot
            // directories stay on disk unless explicit data deletion runs.
            for &slot in &plan.remove {
                let sid = slot_service_id(&record.id, slot);
                supervisor.remove(&sid, STOP)?;
            }

            // 2. Materialize new/changed slots and refresh replica metadata on
            // kept slots without stopping healthy running processes.
            for &slot in &plan.replace {
                supervisor.replace(&build_slot_def(slot), STOP)?;
            }
            for &slot in &plan.prepare {
                supervisor.prepare(&build_slot_def(slot))?;
            }
            for &slot in &plan.keep_in_place {
                supervisor.update_definition_in_place(&build_slot_def(slot))?;
            }

            // 3. Apply environment recipe once (if needed) and sync receipt to
            // every slot service directory.
            if let Some(&first_slot) = desired.first() {
                supervisor.prepare_environment(&build_slot_def(first_slot))?;
            }
            for &slot in desired.iter().skip(1) {
                supervisor.sync_environment_receipt(&build_slot_def(slot))?;
            }

            // 4. Verify the base working directory, then create the slot
            // directories that do not share it.
            let canonical = std::fs::canonicalize(&base.working_dir)
                .context("native working directory does not exist after setup")?;
            if !canonical.starts_with(&home) {
                bail!("native working directory resolves outside the Application data home");
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if replicas > 1 {
                let account = AccountName::parse(&def.account)?;
                let identity = super::identity::resolve(&account)?;
                for &slot in desired.iter().skip(1) {
                    ensure_slot_dir(
                        &home,
                        &slot_working_dir(&base.working_dir, slot),
                        identity.uid,
                        identity.gid,
                    )?;
                }
            }

            // 5. Reconcile run state: leave healthy unchanged slots running,
            // start new or replaced slots, and keep stopped slots stopped.
            for_each_slot(
                desired.iter().map(|&slot| (slot.unwrap_or(1), slot)),
                |&slot| {
                    let sid = slot_service_id(&record.id, slot);
                    let wanted = running && intent.get(&slot).copied().unwrap_or(true);
                    if plan.keep_in_place.contains(&slot) {
                        let current = supervisor.status(&sid)?;
                        if wanted {
                            if !(current.running && current.ready && current.intended_running) {
                                runtime.start_checked_service(&supervisor, &record, &sid)?;
                            }
                        } else if current.running || current.intended_running {
                            supervisor.stop(&sid, STOP)?;
                        }
                    } else if wanted {
                        runtime.start_checked_service(&supervisor, &record, &sid)?;
                    }
                    Ok(())
                },
            )
        })
        .await
    }
    async fn start(&self, record: &ApplicationRecord, slot: Option<u32>) -> Result<()> {
        let record = record.clone();
        self.blocking(move |runtime| {
            let supervisor = runtime.supervisor()?;
            for_each_slot(target_service_ids(&record, slot)?, |sid| {
                runtime.start_checked_service(&supervisor, &record, sid)
            })
        })
        .await
    }
    async fn stop(&self, record: &ApplicationRecord, slot: Option<u32>) -> Result<()> {
        let record = record.clone();
        self.blocking(move |runtime| {
            let supervisor = runtime.supervisor()?;
            let existing = supervisor.list_slots(&record.id)?;
            let targets = if slot.is_some() || existing.is_empty() {
                target_service_ids(&record, slot)?
            } else {
                existing
                    .into_iter()
                    .map(|key| (key.unwrap_or(1), slot_service_id(&record.id, key)))
                    .collect()
            };
            for_each_slot(targets, |sid| supervisor.stop(sid, STOP))
        })
        .await
    }
    async fn restart(&self, record: &ApplicationRecord, slot: Option<u32>) -> Result<()> {
        let record = record.clone();
        self.blocking(move |runtime| {
            let supervisor = runtime.supervisor()?;
            for_each_slot(target_service_ids(&record, slot)?, |sid| {
                supervisor.stop(sid, STOP)?;
                runtime.start_checked_service(&supervisor, &record, sid)
            })
        })
        .await
    }
    async fn remove(&self, record: &ApplicationRecord, delete_data: bool) -> Result<()> {
        let record = record.clone();
        self.blocking(move |runtime| {
            let supervisor = runtime.supervisor()?;
            for key in supervisor.list_slots(&record.id)? {
                let sid = slot_service_id(&record.id, key);
                if supervisor.exists(&sid)? {
                    supervisor.remove(&sid, STOP)?;
                }
            }
            supervisor.remove_shared_receipt(&record.id);
            let builder = super::git::build_id(&record.id);
            if supervisor.exists(&builder)? {
                supervisor.remove(&builder, STOP)?;
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                use std::os::unix::fs::PermissionsExt;
                let home = runtime.home(&record.id)?;
                let account = account_name_for(&record.id)?;
                let request = ProvisionRequest {
                    application_id: &record.id,
                    account: &account,
                    home: &home,
                };
                match super::identity::verify_owned(&request) {
                    Ok(_) => (),
                    Err(super::ProvisionError::Identity(super::IdentityError::Unknown(_))) => (),
                    // A retried deletion finds the account already retired.
                    #[cfg(target_os = "macos")]
                    Err(super::ProvisionError::NotOurs(_))
                        if super::identity::retired(&request) => {}
                    Err(error) => return Err(error.into()),
                }
                // Retained data must not become readable if userdel's uid is reused.
                if home.exists() {
                    if std::fs::symlink_metadata(&home)?.file_type().is_symlink() {
                        bail!("refusing symlink Application home");
                    }
                    if delete_data && cfg!(not(target_os = "macos")) {
                        std::fs::remove_dir_all(&home)?;
                    } else {
                        // macOS refuses to delete the home of a registered
                        // account, even as root, and the account can only be
                        // retired here: deleting it, or moving its home,
                        // needs an approval on the Mac's screen. So the data
                        // goes and the empty folder stays.
                        if delete_data {
                            remove_contents(&home)?;
                        }
                        std::os::unix::fs::chown(&home, Some(0), Some(0))?;
                        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700))?;
                    }
                }
                super::identity::revoke(&request)?;
            }
            Ok(())
        })
        .await
    }
    async fn status(&self, record: &ApplicationRecord) -> Result<ServiceStatus> {
        let record = record.clone();
        self.blocking(move |runtime| {
            let supervisor = runtime.supervisor()?;
            status_for(&supervisor, &record)
        })
        .await
    }
    #[cfg(target_os = "linux")]
    async fn sample(
        &self,
        record: &ApplicationRecord,
    ) -> Result<Option<crate::metrics::AppSample>> {
        let record = record.clone();
        self.blocking(move |runtime| {
            let supervisor = runtime.supervisor()?;
            let limited = definition(&record)?.limits.memory_bytes.is_some();
            let running = status_for(&supervisor, &record)?.running;
            let mut samples = runtime
                .samples
                .lock()
                .map_err(|_| anyhow::anyhow!("native metrics lock failed"))?;
            let mut total: Option<crate::metrics::AppSample> = None;
            for key in supervisor.list_slots(&record.id)? {
                let sid = slot_service_id(&record.id, key);
                let cgroup = supervisor.application_cgroup(&sid)?;
                if !running || !cgroup.path().exists() {
                    samples.forget(&sid);
                    continue;
                }
                let Some(sample) = samples.sample(&sid, cgroup.path())? else {
                    continue;
                };
                total = Some(match total {
                    None => sample,
                    Some(mut sum) => {
                        sum.cpu_percent += sample.cpu_percent;
                        sum.memory_bytes += sample.memory_bytes;
                        sum.memory_limit_bytes = if limited {
                            sum.memory_limit_bytes + sample.memory_limit_bytes
                        } else {
                            sum.memory_limit_bytes.max(sample.memory_limit_bytes)
                        };
                        sum.tasks = Some(sum.tasks.unwrap_or(0) + sample.tasks.unwrap_or(0));
                        sum
                    }
                });
            }
            Ok(total)
        })
        .await
    }
    #[cfg(target_os = "linux")]
    async fn processes(
        &self,
        record: &ApplicationRecord,
    ) -> Result<Vec<crate::processes::Process>> {
        let record = record.clone();
        self.blocking(move |runtime| {
            let supervisor = runtime.supervisor()?;
            let mut pids = Vec::new();
            for key in supervisor.list_slots(&record.id)? {
                let cgroup = supervisor.application_cgroup(&slot_service_id(&record.id, key))?;
                // A stopped slot has no cgroup until it starts again.
                if cgroup.path().exists() {
                    pids.extend(cgroup.processes()?);
                }
            }
            if pids.is_empty() {
                return Ok(Vec::new());
            }
            let account = &definition(&record)?.account;
            let uid = super::identity::resolve(&AccountName::parse(account)?)?.uid;
            Ok(crate::processes::read_proc(
                &pids,
                &[(uid, account.as_str()), (0, "root")],
            ))
        })
        .await
    }
    async fn open_terminal(
        &self,
        record: &ApplicationRecord,
        env: Vec<(String, String)>,
        size: crate::terminal::Size,
    ) -> Result<crate::terminal::Session> {
        #[cfg(target_os = "linux")]
        {
            let record = record.clone();
            self.blocking(move |runtime| {
                let supervisor = runtime.supervisor()?;
                let current = status_for(&supervisor, &record)?;
                if !current.running {
                    bail!("The Application is not running.");
                }
                let definition = definition(&record)?;
                validate_environment(&env)?;
                let account = AccountName::parse(&definition.account)?;
                let home = runtime.home(&record.id)?;
                super::identity::verify_owned(&ProvisionRequest {
                    application_id: &record.id,
                    account: &account,
                    home: &home,
                })?;
                let working_dir = super::git::working_dir(&home, &record)?;
                let canonical = std::fs::canonicalize(&working_dir)?;
                if !canonical.starts_with(runtime.home(&record.id)?) {
                    bail!("native working directory resolves outside the Application home");
                }
                let active_slot = current
                    .slots
                    .iter()
                    .find(|s| s.running)
                    .map(|s| s.slot)
                    .unwrap_or(1);
                let cgroup = supervisor
                    .application_cgroup(&slot_service_id(&record.id, Some(active_slot)))?;
                super::terminal::open(
                    &cgroup,
                    super::LaunchRequest {
                        application_id: record.id.clone(),
                        account,
                        command: super::mise::command_at(
                            &home,
                            &definition.recipe,
                            &working_dir,
                            vec!["/bin/sh".into(), "-i".into()],
                        ),
                        working_dir,
                        environment: super::mise::environment(&home, &env),
                        limits: definition.limits.clone(),
                        purpose: super::Purpose::Terminal,
                    },
                    size,
                )
            })
            .await
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (record, env, size);
            bail!("native terminals run on Linux only")
        }
    }
    async fn logs(
        &self,
        record: &ApplicationRecord,
        slot: Option<u32>,
    ) -> Result<mpsc::Receiver<String>> {
        // Files live in protected supervision storage. Preparation has its own
        // bounded log so it is visible before the first main launch.
        let record = record.clone();
        let sources: Vec<(Option<String>, PathBuf)> = self
            .blocking(move |runtime| {
                runtime.supervisor()?;
                account_name_for(&record.id)?;
                let replicas = validate_slot_target(&record, slot)?;
                let logs = runtime.root.join("logs");
                let mut files = Vec::new();
                if replicas <= 1 {
                    files.push((None, logs.join(&record.id).join("recipe.log")));
                    files.push((None, logs.join(&record.id).join("current")));
                    files.push((
                        None,
                        logs.join(super::git::build_id(&record.id))
                            .join("recipe.log"),
                    ));
                    files.push((
                        None,
                        logs.join(super::git::build_id(&record.id)).join("current"),
                    ));
                } else if let Some(k) = slot {
                    let sid = slot_service_id(&record.id, Some(k));
                    files.push((None, logs.join(sid).join("current")));
                } else {
                    files.push((
                        Some("[setup] ".into()),
                        logs.join(&record.id).join("recipe.log"),
                    ));
                    for k in 1..=replicas {
                        let sid = slot_service_id(&record.id, Some(k));
                        files.push((Some(format!("[slot-{k}] ")), logs.join(sid).join("current")));
                    }
                    files.push((
                        Some("[build] ".into()),
                        logs.join(super::git::build_id(&record.id))
                            .join("recipe.log"),
                    ));
                    files.push((
                        Some("[build] ".into()),
                        logs.join(super::git::build_id(&record.id)).join("current"),
                    ));
                }
                Ok(files)
            })
            .await?;
        let (sender, receiver) = mpsc::channel(64);
        tokio::spawn(async move {
            let count = sources.len();
            let mut positions = vec![0usize; count];
            let mut identities = vec![0u64; count];
            let mut partials = vec![String::new(); count];
            loop {
                tokio::select! { _ = sender.closed() => break, _ = tokio::time::sleep(Duration::from_millis(100)) => () }
                for (index, (prefix, name)) in sources.iter().enumerate() {
                    use tokio::io::AsyncReadExt;
                    let Ok(mut file) = tokio::fs::File::open(name).await else {
                        continue;
                    };
                    let Ok(metadata) = file.metadata().await else {
                        continue;
                    };
                    #[cfg(unix)]
                    let identity = {
                        use std::os::unix::fs::MetadataExt;
                        metadata.ino()
                    };
                    #[cfg(not(unix))]
                    let identity = 0;
                    let mut bytes = Vec::new();
                    if file.read_to_end(&mut bytes).await.is_err() {
                        continue;
                    }
                    let position = &mut positions[index];
                    let partial = &mut partials[index];
                    if identities[index] != identity || bytes.len() < *position {
                        *position = 0;
                        partial.clear();
                    }
                    identities[index] = identity;
                    partial.push_str(&String::from_utf8_lossy(&bytes[*position..]));
                    *position = bytes.len();
                    while let Some(end) = partial.find('\n') {
                        let raw = partial[..end].to_owned();
                        partial.drain(..=end);
                        let line = match prefix {
                            Some(p) => format!("{p}{raw}"),
                            None => raw,
                        };
                        if sender.send(line).await.is_err() {
                            return;
                        }
                    }
                }
            }
        });
        Ok(receiver)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn status_for(supervisor: &Supervisor, record: &ApplicationRecord) -> Result<ServiceStatus> {
    let replicas = definition(record)?.replicas.max(1);
    let mut stale_slots = supervisor.list_slots(&record.id)? != desired_slots(replicas);
    if replicas <= 1 {
        let mut status = supervisor.status(&record.id)?;
        status.slots = vec![SlotStatus {
            slot: 1,
            running: status.running,
            ready: status.ready,
            intended_running: status.intended_running,
            runner_pid: status.runner_pid,
            uptime_seconds: status.uptime_seconds,
            exit_code: status.exit_code,
        }];
        status.stale_slots = stale_slots;
        return Ok(status);
    }
    let mut slots = Vec::with_capacity(replicas as usize);
    let mut observed_any = false;
    for k in 1..=replicas {
        let sid = slot_service_id(&record.id, Some(k));
        if supervisor.exists(&sid)? {
            let s = supervisor.status(&sid)?;
            observed_any = true;
            if k > 1
                && supervisor
                    .read_definition(&sid)?
                    .is_some_and(|stored| !stored.working_dir.is_dir())
            {
                stale_slots = true;
            }
            slots.push(SlotStatus {
                slot: k,
                running: s.running,
                ready: s.ready,
                intended_running: s.intended_running,
                runner_pid: s.runner_pid,
                uptime_seconds: s.uptime_seconds,
                exit_code: s.exit_code,
            });
        } else {
            slots.push(SlotStatus {
                slot: k,
                running: false,
                ready: false,
                intended_running: false,
                runner_pid: None,
                uptime_seconds: None,
                exit_code: None,
            });
        }
    }
    if !observed_any {
        bail!("s6 has no slot services for Application {}", record.id);
    }
    let mut status = ServiceStatus::aggregate(slots);
    status.stale_slots = stale_slots;
    Ok(status)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn definition(record: &ApplicationRecord) -> Result<&NativeDefinition> {
    match &record.runtime {
        Runtime::Native(definition) => Ok(definition),
        _ => bail!("Application Runtime is not native"),
    }
}

pub fn validate_definition(
    id: &str,
    definition: &mut NativeDefinition,
    publication: Publication,
) -> Result<()> {
    definition.recipe.validate().map_err(anyhow::Error::msg)?;
    let account = account_name_for(id)?.to_string();
    if definition.account.is_empty() {
        definition.account = account.clone();
    }
    if definition.account != account {
        bail!("native Application Account must be {account}");
    }
    super::git::validate_definition(definition)?;
    if definition.worker.is_none()
        && (definition.command.is_empty()
            || definition.command[0].is_empty()
            || definition.command.iter().any(|arg| arg.contains('\0')))
    {
        bail!("native command must contain a program and no NUL bytes");
    }
    if let Some(relative) = &definition.working_dir
        && (Path::new(relative).is_absolute()
            || Path::new(relative)
                .components()
                .any(|c| !matches!(c, Component::Normal(_)))
            || relative.contains('\0')
            || relative
                .split('/')
                .any(|part| matches!(part, "." | ".." | "")))
    {
        bail!(
            "native working_dir must be relative to the Application data home without '.' or '..'"
        );
    }
    match (publication, definition.port) {
        (Publication::Web, Some(port)) if port >= 1024 && !reserved_port(port) => (),
        (Publication::Web, _) => {
            bail!("native Web Target needs an unprivileged, non-reserved loopback port")
        }
        (Publication::Unpublished, None) => (),
        (Publication::Unpublished, Some(_)) => {
            bail!("an unpublished native Application has no Web Target port")
        }
    }
    if definition.replicas < 1 || definition.replicas > MAX_REPLICAS {
        bail!("native replicas must be between 1 and {MAX_REPLICAS}");
    }
    if definition.replicas > 1 && publication == Publication::Web {
        bail!(
            "native replicas > 1 requires an unpublished Application (a Web Target binds one loopback port)"
        );
    }
    if definition.limits.cpu_percent == Some(0)
        || definition.limits.memory_bytes == Some(0)
        || definition.limits.max_tasks == Some(0)
    {
        bail!("native resource limits must be nonzero when set");
    }
    #[cfg(target_os = "macos")]
    if definition.limits != super::ResourceLimits::NONE {
        bail!("native resource limits are unavailable on macOS");
    }
    Ok(())
}

fn reserved_port(port: u16) -> bool {
    if [3721, 15432].contains(&port) {
        return true;
    }
    if ["SELF_HOST_PROXY_HTTP_PORT", "SELF_HOST_PROXY_HTTPS_PORT"]
        .iter()
        .any(|name| std::env::var(name).ok().and_then(|v| v.parse::<u16>().ok()) == Some(port))
    {
        return true;
    }
    std::env::var("SELF_HOST_LISTEN")
        .ok()
        .and_then(|v| v.parse::<std::net::SocketAddr>().ok())
        .is_some_and(|address| address.port() == port)
}

pub async fn validate_port(
    store: &impl StateStore,
    id: &str,
    port: Option<u16>,
) -> Result<(), DeployError> {
    let Some(port) = port else {
        return Ok(());
    };
    if crate::postgres::reserved_ports(store)
        .await?
        .contains(&port)
    {
        return Err(DeployError::InvalidNative(
            "native Web Target port is reserved for a managed database".into(),
        ));
    }
    if store
        .list_applications()
        .await?
        .iter()
        .any(|a| a.id != id && a.web_target_port == Some(port))
    {
        return Err(DeployError::InvalidNative(
            "native Web Target port is already assigned to another Application".into(),
        ));
    }
    if store
        .get_state("api_listen_addr")
        .await?
        .and_then(|v| v.parse::<std::net::SocketAddr>().ok())
        .is_some_and(|address| address.port() == port)
    {
        return Err(DeployError::InvalidNative(
            "native Web Target port is reserved for the Operator API".into(),
        ));
    }
    Ok(())
}

/// Everything inside `dir`, never `dir` itself or what a symlink points at.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn remove_contents(dir: &Path) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if std::fs::symlink_metadata(&path)?.is_dir() {
            std::fs::remove_dir_all(&path)?;
        } else {
            std::fs::remove_file(&path)?;
        }
    }
    Ok(())
}

pub fn validate_environment(env: &[(String, String)]) -> Result<()> {
    for (key, value) in env {
        if key.is_empty()
            || key.contains(['=', '\0'])
            || value.contains('\0')
            || ["HOME", "USER", "LOGNAME"].contains(&key.as_str())
            || super::mise::reserved_variable(key)
        {
            bail!("invalid or reserved native Application Variable '{key}'");
        }
    }
    Ok(())
}

/// Validates Variables a caller sets now. Slot variables are Platform-owned:
/// an older Application may still hold one and can remove it, but no
/// caller can set one again.
pub fn validate_new_environment(env: &[(String, String)]) -> Result<()> {
    validate_environment(env)?;
    if let Some((key, _)) = env
        .iter()
        .find(|(key, _)| super::supervision::is_slot_variable(key))
    {
        bail!("invalid or reserved native Application Variable '{key}'");
    }
    Ok(())
}

/// A Git release has one working directory, so its slots would share it.
pub fn refuse_git_replicas(definition: &NativeDefinition) -> Result<()> {
    if definition.replicas > 1 {
        bail!("native replicas > 1 is only supported for Applications without a Git source");
    }
    Ok(())
}

pub async fn deploy(
    store: &impl StateStore,
    runtime: &dyn NativeRuntime,
    routes: &dyn RouteStore,
    record: ApplicationRecord,
    running: bool,
) -> Result<ApplicationRecord, DeployError> {
    routes.withdraw(&record.id);
    // The service keeps intent even after a failed recipe changed the row's
    // status. Reapplying configuration must not turn a stopped app on.
    let running = runtime
        .status(&record)
        .await
        .map(|s| s.intended_running)
        .unwrap_or(running);
    let env = store.get_all_env(&record.id).await?;
    settle(
        store,
        routes,
        &record,
        runtime.deploy(&record, env, running).await,
        if running {
            apps::STATUS_RUNNING
        } else {
            apps::STATUS_STOPPED
        },
    )
    .await
}

pub async fn operate(
    store: &impl StateStore,
    runtime: &dyn NativeRuntime,
    routes: &dyn RouteStore,
    id: &str,
    action: &str,
    slot: Option<u32>,
) -> Result<ApplicationRecord, DeployError> {
    let record = apps::get_application(store, id).await?;
    let replicas = validate_slot_target(&record, slot)
        .map_err(|error| DeployError::InvalidNative(error.to_string()))?;
    // Slot 1 of a single replica is the whole Application.
    let slot = slot.filter(|_| replicas > 1);
    if slot.is_none() {
        routes.withdraw(id);
    }
    let result = match action {
        "start" => runtime.start(&record, slot).await,
        "stop" => runtime.stop(&record, slot).await,
        "restart" => runtime.restart(&record, slot).await,
        _ => unreachable!(),
    };
    let next_status = if slot.is_some() && result.is_ok() {
        match runtime.status(&record).await {
            Ok(status) if !status.intended_running => apps::STATUS_STOPPED,
            Ok(_) => apps::STATUS_RUNNING,
            Err(_) if action == "stop" => apps::STATUS_STOPPED,
            Err(_) => apps::STATUS_RUNNING,
        }
    } else if action == "stop" {
        apps::STATUS_STOPPED
    } else {
        apps::STATUS_RUNNING
    };
    settle(store, routes, &record, result, next_status).await
}

async fn settle(
    store: &impl StateStore,
    routes: &dyn RouteStore,
    record: &ApplicationRecord,
    result: Result<()>,
    status: &str,
) -> Result<ApplicationRecord, DeployError> {
    match result {
        Ok(()) => {
            let current = store
                .set_application_outcome(&record.id, status, None)
                .await?;
            if status == apps::STATUS_RUNNING {
                routes.publish(&current);
            }
            Ok(current)
        }
        Err(error) => {
            let error = DeployError::Native(error);
            let _ = store
                .set_application_outcome(
                    &record.id,
                    apps::STATUS_FAILED,
                    Some(ErrorReport::new(&error)),
                )
                .await;
            Err(error)
        }
    }
}

pub async fn remove(
    store: &impl StateStore,
    runtime: &dyn NativeRuntime,
    routes: &dyn RouteStore,
    record: &ApplicationRecord,
    delete_data: bool,
) -> Result<(), DeployError> {
    routes.withdraw(&record.id);
    if let Err(error) = runtime.remove(record, delete_data).await {
        let error = DeployError::Native(error);
        let _ = store
            .set_application_outcome(
                &record.id,
                apps::STATUS_FAILED,
                Some(ErrorReport::new(&error)),
            )
            .await;
        return Err(error);
    }
    store.delete_application(&record.id).await?;
    Ok(())
}

pub async fn environment(
    store: &impl StateStore,
    runtime: &dyn NativeRuntime,
    routes: &dyn RouteStore,
    name: &str,
    key: &str,
    value: Option<&str>,
) -> Result<ApplicationRecord, DeployError> {
    let record = store
        .find_application_by_name(name)
        .await?
        .ok_or_else(|| DeployError::NotFound(name.into()))?;
    apply_environment(store, runtime, routes, record, key, value).await
}

pub(crate) async fn environment_by_id(
    store: &impl StateStore,
    runtime: &dyn NativeRuntime,
    routes: &dyn RouteStore,
    id: &str,
    key: &str,
    value: Option<&str>,
) -> Result<ApplicationRecord, DeployError> {
    let record = apps::get_application(store, id).await?;
    apply_environment(store, runtime, routes, record, key, value).await
}

async fn apply_environment(
    store: &impl StateStore,
    runtime: &dyn NativeRuntime,
    routes: &dyn RouteStore,
    record: ApplicationRecord,
    key: &str,
    value: Option<&str>,
) -> Result<ApplicationRecord, DeployError> {
    // Old records may contain paths that became Platform-owned when native
    // mise environments were added. Operators must still be able to remove them.
    if let Some(value) = value {
        validate_new_environment(&[(key.into(), value.into())])
            .map_err(|e| DeployError::InvalidNative(e.to_string()))?;
    } else if !super::mise::reserved_variable(key) {
        validate_environment(&[(key.into(), String::new())])
            .map_err(|e| DeployError::InvalidNative(e.to_string()))?;
    }
    let running = runtime
        .status(&record)
        .await
        .map(|status| status.intended_running)
        .unwrap_or(record.status != apps::STATUS_STOPPED);
    match value {
        Some(value) => store.set_env(&record.id, key, value).await?,
        None => store.unset_env(&record.id, key).await?,
    }
    deploy(store, runtime, routes, record, running).await
}

pub async fn reconcile(
    store: &impl StateStore,
    runtime: &dyn NativeRuntime,
    routes: &dyn RouteStore,
) -> Result<(), DeployError> {
    let queued = crate::tasks::queued_application_ids(store).await?;
    for mut record in store
        .list_applications()
        .await?
        .into_iter()
        .filter(|r| matches!(r.runtime, Runtime::Native(_)))
    {
        let mut observation = runtime.status(&record).await;
        // A daemon that stopped mid-scale leaves the slot set behind the
        // record. Converge it before reading the outcome.
        if !queued.contains(&record.id)
            && let Ok(status) = &observation
            && status.stale_slots
        {
            let env = store.get_all_env(&record.id).await?;
            if let Err(error) = runtime.deploy(&record, env, status.intended_running).await {
                tracing::warn!(application_id = %record.id, error = %format!("{error:#}"), "native slot reconciliation failed");
            }
            observation = runtime.status(&record).await;
        }
        if !queued.contains(&record.id)
            && let Ok(status) = &observation
        {
            if !status.intended_running {
                // A previous daemon may have died during non-root recipe
                // preparation, outside the already-down s6 service.
                runtime
                    .stop(&record, None)
                    .await
                    .map_err(DeployError::Native)?;
                record.status = apps::STATUS_STOPPED.into();
                record.last_error = None;
            } else if status.running && status.ready {
                record.status = apps::STATUS_RUNNING.into();
                record.last_error = None;
            } else {
                record.status = apps::STATUS_FAILED.into();
                record.last_error = Some(ErrorReport::plain(
                    "native Application is not ready; inspect Application logs",
                ));
            }
            store.insert_application(&record).await?;
        } else if record.status == apps::STATUS_PENDING
            && !queued.contains(&record.id)
            && observation.is_err()
        {
            // An unavailable supervisor cannot tell whether a launch finished.
            tracing::warn!(application_id = %record.id, "native supervision unavailable; interrupted work stays pending");
        }
        if record.status == apps::STATUS_RUNNING
            && observation.is_ok_and(|s| s.running && s.ready && s.intended_running)
        {
            routes.publish(&record);
        } else {
            routes.withdraw(&record.id);
        }
    }
    Ok(())
}

/// The one service a native Application has, as its service states name it.
pub const SERVICE: &str = "main";

pub async fn service_states(
    runtime: &dyn NativeRuntime,
    record: &ApplicationRecord,
) -> Vec<apps::ServiceState> {
    let replicas = match &record.runtime {
        Runtime::Native(def) => def.replicas.max(1),
        _ => 1,
    };
    let status = match runtime.status(record).await {
        Ok(status) => status,
        Err(error) => {
            return vec![apps::ServiceState {
                service: SERVICE.into(),
                container: String::new(),
                state: "unknown".into(),
                exit_code: None,
                restarts: None,
                health: Some(format!("native supervision unavailable: {error:#}")),
                slot: None,
                pid: None,
                uptime_seconds: None,
            }];
        }
    };
    if replicas <= 1 {
        return vec![apps::ServiceState {
            service: SERVICE.into(),
            container: String::new(),
            state: if status.running { "running" } else { "exited" }.into(),
            exit_code: status.exit_code,
            restarts: None,
            health: Some(if status.ready { "healthy" } else { "unhealthy" }.into()),
            slot: None,
            pid: status.runner_pid,
            uptime_seconds: status.uptime_seconds,
        }];
    }
    status
        .slots
        .into_iter()
        .map(|slot| {
            let state = if slot.running {
                "running"
            } else if !slot.intended_running {
                "stopped"
            } else {
                "failed"
            };
            let health = if slot.running && slot.ready {
                Some("healthy".into())
            } else if !slot.intended_running {
                None
            } else {
                Some("unhealthy".into())
            };
            apps::ServiceState {
                service: format!("slot-{}", slot.slot),
                container: String::new(),
                state: state.into(),
                exit_code: slot.exit_code,
                restarts: None,
                health,
                slot: Some(slot.slot),
                pid: slot.runner_pid,
                uptime_seconds: slot.uptime_seconds,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// On macOS a native Application's data goes but its home folder stays,
    /// and nothing a symlink in it points at is touched.
    #[test]
    fn emptying_a_home_keeps_the_folder_and_what_links_point_at() {
        let base = std::env::temp_dir().join(format!("sh-contents-{}", std::process::id()));
        let home = base.join("home");
        let outside = base.join("outside");
        std::fs::create_dir_all(home.join("sub/deeper")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(home.join("note.txt"), "x").unwrap();
        std::fs::write(home.join("sub/deeper/f"), "x").unwrap();
        std::fs::write(outside.join("kept"), "x").unwrap();
        std::os::unix::fs::symlink(&outside, home.join("link")).unwrap();

        remove_contents(&home).unwrap();

        assert!(home.is_dir());
        assert_eq!(std::fs::read_dir(&home).unwrap().count(), 0);
        assert!(outside.join("kept").exists());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_rejects_each_resource_limit() {
        for limits in [
            super::super::ResourceLimits {
                cpu_percent: Some(100),
                ..Default::default()
            },
            super::super::ResourceLimits {
                memory_bytes: Some(1048576),
                ..Default::default()
            },
            super::super::ResourceLimits {
                max_tasks: Some(32),
                ..Default::default()
            },
        ] {
            let mut definition = NativeDefinition {
                account: String::new(),
                command: vec!["/bin/sleep".into(), "60".into()],
                build: vec![],
                worker: None,
                working_dir: None,
                port: None,
                replicas: 1,
                recipe: Default::default(),
                limits,
            };
            assert!(
                validate_definition("fixture", &mut definition, Publication::Unpublished)
                    .unwrap_err()
                    .to_string()
                    .contains("unavailable on macOS")
            );
        }
    }
    fn spec() -> NativeDefinition {
        NativeDefinition {
            account: String::new(),
            command: vec!["/bin/sleep".into(), "300".into()],
            build: vec![],
            worker: None,
            working_dir: None,
            port: None,
            replicas: 1,
            limits: Default::default(),
            recipe: Default::default(),
        }
    }
    #[test]
    fn account_is_dedicated_and_worker_has_no_port() {
        let mut definition = spec();
        validate_definition("synthetic", &mut definition, Publication::Unpublished).unwrap();
        assert_eq!(definition.account, "sf-app-synthetic");
        definition.account = "root".into();
        assert!(
            validate_definition("synthetic", &mut definition, Publication::Unpublished).is_err()
        );
    }
    #[test]
    fn native_definition_refuses_outside_paths_and_missing_web_port() {
        for path in ["/root", "../outside", "a/../outside", ".", "a/./b"] {
            let mut definition = spec();
            definition.working_dir = Some(path.into());
            assert!(
                validate_definition("synthetic", &mut definition, Publication::Unpublished)
                    .is_err(),
                "{path}"
            );
        }
        assert!(validate_definition("synthetic", &mut spec(), Publication::Web).is_err());
    }
    #[test]
    fn common_unprivileged_port_is_allowed_but_platform_ports_are_reserved() {
        let mut definition = spec();
        definition.port = Some(8080);
        validate_definition("synthetic", &mut definition, Publication::Web).unwrap();
        for port in [80, 443, 3721, 15432] {
            definition.port = Some(port);
            assert!(validate_definition("synthetic", &mut definition, Publication::Web).is_err());
        }
    }
    #[test]
    fn identity_variables_are_refused_before_any_record_or_launch() {
        for key in [
            "HOME",
            "USER",
            "LOGNAME",
            "",
            "A=B",
            "MISE_DATA_DIR",
            "MISE_AUTO_INSTALL",
            "XDG_CONFIG_HOME",
            "CARGO_HOME",
        ] {
            assert!(validate_environment(&[(key.into(), "value".into())]).is_err());
        }
        for key in [
            "SELF_HOST_SLOT",
            "SELF_HOST_REPLICA_INDEX",
            "SELF_HOST_REPLICAS",
            "SELF_HOST_SLOT_DIR",
        ] {
            assert!(validate_new_environment(&[(key.into(), "value".into())]).is_err());
            validate_environment(&[(key.into(), "legacy".into())]).unwrap();
        }
        validate_environment(&[("SYNTHETIC".into(), "value".into())]).unwrap();
    }

    #[test]
    fn replicas_validation_enforces_bounds_and_unpublished_publication() {
        let mut definition = spec();
        definition.replicas = 0;
        assert!(
            validate_definition("synthetic", &mut definition, Publication::Unpublished).is_err()
        );

        definition.replicas = MAX_REPLICAS + 1;
        assert!(
            validate_definition("synthetic", &mut definition, Publication::Unpublished).is_err()
        );

        definition.replicas = 3;
        validate_definition("synthetic", &mut definition, Publication::Unpublished).unwrap();

        definition.port = Some(8080);
        assert!(validate_definition("synthetic", &mut definition, Publication::Web).is_err());

        definition.replicas = 1;
        validate_definition("synthetic", &mut definition, Publication::Web).unwrap();
    }

    #[test]
    fn slot_one_keeps_the_working_dir_and_later_slots_get_their_own() {
        let workdir = Path::new("/var/lib/self-host/native-data/app/runner");
        assert_eq!(slot_working_dir(workdir, None), workdir);
        assert_eq!(slot_working_dir(workdir, Some(1)), workdir);
        assert_eq!(slot_working_dir(workdir, Some(2)), workdir.join("slots/2"));
    }

    #[test]
    fn reconcile_plan_scales_up_and_down_without_restarting_healthy_slots() {
        assert_eq!(desired_slots(1), vec![None]);
        assert_eq!(desired_slots(3), vec![None, Some(2), Some(3)]);

        let up = plan_reconcile(&[None], &desired_slots(3), |_| true);
        assert!(up.remove.is_empty());
        assert_eq!(up.keep_in_place, vec![None]);
        assert_eq!(up.prepare, vec![Some(2), Some(3)]);

        let down = plan_reconcile(
            &[None, Some(2), Some(3), Some(4)],
            &desired_slots(2),
            |_| true,
        );
        assert_eq!(down.remove, vec![Some(4), Some(3)]);
        assert_eq!(down.keep_in_place, vec![None, Some(2)]);
        assert!(down.prepare.is_empty());

        let to_one = plan_reconcile(&[None, Some(2)], &desired_slots(1), |_| true);
        assert_eq!(to_one.remove, vec![Some(2)]);
        assert_eq!(to_one.keep_in_place, vec![None]);

        let changed = plan_reconcile(&[None, Some(2)], &desired_slots(2), |_| false);
        assert!(changed.keep_in_place.is_empty());
        assert_eq!(changed.replace, vec![None, Some(2)]);
    }

    #[test]
    fn one_failing_slot_does_not_stop_the_others() {
        let mut seen = Vec::new();
        let error = for_each_slot([(1, "a"), (2, "b"), (3, "c")], |name| {
            seen.push(*name);
            if *name == "b" { bail!("boom") } else { Ok(()) }
        })
        .unwrap_err();
        assert_eq!(seen, ["a", "b", "c"]);
        assert_eq!(error.to_string(), "slot 2: boom");
        let single = for_each_slot([(1, "a")], |_| bail!("plain")).unwrap_err();
        assert_eq!(single.to_string(), "plain");
    }

    #[tokio::test]
    async fn a_stopped_database_keeps_its_native_transport_port_reserved() {
        let store = crate::store::FakeStateStore::new();
        crate::postgres::DATABASES
            .upsert(
                &store,
                &crate::postgres::Database {
                    application_id: "synthetic-database".into(),
                    major: 17,
                    volume: "synthetic-data".into(),
                    native_port: Some(28432),
                    custom_image: None,
                },
            )
            .await
            .unwrap();

        // No running container or socket is needed for the reservation.
        let error = validate_port(&store, "synthetic-native", Some(28432))
            .await
            .unwrap_err();
        assert!(matches!(error, DeployError::InvalidNative(_)));
        validate_port(&store, "synthetic-native", Some(28433))
            .await
            .unwrap();
        validate_port(&store, "synthetic-native", None)
            .await
            .unwrap();
    }
}
