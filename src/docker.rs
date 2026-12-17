mod gateway;
mod private_networks;
pub use gateway::AppNetwork;

use crate::compose_app::ComposeProject;
use async_trait::async_trait;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use tokio::sync::mpsc;

/// Checked checkout paths and declared inputs for a Git build. Credential
/// files stay outside the build context and never reach command arguments.
#[derive(Clone, Debug)]
pub struct SourceBuild {
    pub context: std::path::PathBuf,
    pub dockerfile: std::path::PathBuf,
    pub tag: String,
    pub build_args: std::collections::BTreeMap<String, String>,
    pub secret_files: std::collections::BTreeMap<String, std::path::PathBuf>,
    pub registry_config: Option<std::path::PathBuf>,
    pub base_images: Vec<String>,
    /// Route every `RUN` through the build guard (ADR-0034).
    pub strict: bool,
    pub target: Option<String>,
    pub secrets: crate::redaction::Secrets,
    pub timeouts: crate::settings::SourceTimeouts,
}

#[derive(Debug)]
pub enum DockerError {
    /// Docker is not there to talk to: not installed, or the daemon is down.
    Unavailable(String),
    /// A `docker` command did not work out. The step is ours to name; the
    /// reason belongs to whatever refused, and stays underneath instead of
    /// being glued into our sentence.
    Command(String, Box<dyn std::error::Error + Send + Sync>),
}

/// Docker answered and refused, in Docker's own words.
///
/// Docker is written in Go, and Go wraps an error by writing `outer: inner`.
/// A refusal is therefore already a chain, serialised onto one line — so it
/// gets taken apart into the layers Docker had, rather than reworded by us.
#[derive(Debug)]
pub struct DockerRefusal {
    message: String,
    inner: Option<Box<DockerRefusal>>,
}

impl DockerRefusal {
    /// Rebuilds the layers Docker flattened.
    ///
    /// The separator is a colon *and a space*, which is the whole reason this
    /// is safe: `nginx:1.2.3` and `1.2.3.4:443` have no space after the colon
    /// and come through untouched.
    ///
    /// Output spanning several lines is not a wrapped error — it is a build
    /// log — so it stays as it is.
    fn parse(stderr: &str) -> Option<Self> {
        let stderr = stderr.trim();
        if stderr.is_empty() {
            return None;
        }

        let layers: Vec<&str> = if stderr.lines().count() > 1 {
            vec![stderr]
        } else {
            stderr.split(": ").map(str::trim).collect()
        };

        // Fold from the innermost layer out, so each one points at its cause.
        layers
            .into_iter()
            .filter(|layer| !layer.is_empty())
            .rev()
            .fold(None, |inner, message| {
                Some(DockerRefusal {
                    message: message.to_string(),
                    inner: inner.map(Box::new),
                })
            })
    }
}

impl std::fmt::Display for DockerRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for DockerRefusal {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.inner.as_deref().map(|e| e as &dyn std::error::Error)
    }
}

impl DockerError {
    /// A command that ran and was refused, with Docker's own layers underneath.
    fn refused(step: impl Into<String>, output: &std::process::Output) -> Self {
        let stderr = String::from_utf8_lossy(&output.stderr);
        match DockerRefusal::parse(&stderr) {
            Some(refusal) => DockerError::Command(step.into(), Box::new(refusal)),
            // Docker refused and said nothing. The exit code is all there is.
            None => DockerError::Command(
                step.into(),
                Box::new(DockerRefusal {
                    message: "docker exited without saying why".into(),
                    inner: None,
                }),
            ),
        }
    }

    /// A command that never started.
    fn spawn(step: impl Into<String>, e: std::io::Error) -> Self {
        DockerError::Command(step.into(), Box::new(e))
    }
}

impl std::fmt::Display for DockerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DockerError::Unavailable(msg) => write!(f, "Docker unavailable: {msg}"),
            DockerError::Command(step, _) => write!(f, "{step}"),
        }
    }
}

impl std::error::Error for DockerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DockerError::Command(_, e) => Some(&**e),
            _ => None,
        }
    }
}

/// The bridge Applications share. The Platform is not on it: it reaches an
/// Application through the Host port its Web Target publishes (ADR-0019),
/// which is also why an Application can no longer open a socket on anything
/// of the Platform's.
pub const APP_NETWORK: &str = "sf-apps";

/// Application container: routed by Hostname, and publishing its Web Target
/// on loopback so the Host's proxy can reach it (ADR-0019).
#[derive(Debug, Clone)]
pub struct ApplicationContainer {
    pub name: String,
    pub image: String,
    pub labels: Vec<(String, String)>,
    pub network: String,
    pub additional_networks: Vec<String>,
    pub ports: Vec<String>,
    pub env: Vec<String>,
}

/// What Docker says about one container, as far as the console needs to know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerState {
    pub id: String,
    pub started_at: String,
    /// Docker's own word: `running`, `exited`, `restarting`, `created`, …
    pub status: String,
    pub exit_code: i64,
    pub restarts: u32,
    pub health: Option<String>,
}

impl ContainerState {
    pub fn is_running(&self) -> bool {
        self.status == "running"
    }
}

/// One Application container's resource usage, as `docker stats` reports it.
/// Cumulative where Docker counts cumulatively: network I/O is since the
/// container started, and a collector reading two ticks apart derives the
/// rate.
#[derive(Debug, Clone, PartialEq)]
pub struct ContainerStats {
    pub container: String,
    /// The Application the container belongs to, from its `sf.app.id` label.
    pub application: String,
    pub cpu_percent: f64,
    pub memory_bytes: u64,
    pub memory_limit_bytes: u64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

#[allow(
    clippy::double_must_use,
    reason = "async_trait adds must_use to methods that already return must-use Futures"
)]
#[async_trait]
pub trait DockerRuntime: Send + Sync {
    async fn postgres(
        &self,
        _request: &crate::postgres::runtime::Request,
    ) -> Result<String, DockerError> {
        Err(DockerError::Unavailable(
            "PostgreSQL operations are unavailable in this runtime".into(),
        ))
    }
    async fn build_source(&self, _build: &SourceBuild) -> Result<String, DockerError> {
        Err(DockerError::Unavailable(
            "Git builds are unavailable in this runtime".into(),
        ))
    }
    async fn pin_source_image(
        &self,
        _image: &str,
        _registry_config: Option<&Path>,
        _secrets: &crate::redaction::Secrets,
        _limit: std::time::Duration,
    ) -> Result<String, DockerError> {
        Err(DockerError::Unavailable(
            "Git image pinning is unavailable in this runtime".into(),
        ))
    }
    async fn ping(&self) -> Result<(), DockerError>;
    async fn container_running(&self, name: &str) -> Result<bool, DockerError>;
    /// Sorted names owned by the Application, or its legacy name when no labels match.
    /// Always returns at least one name; a name does not imply a running container.
    async fn application_containers(&self, id: &str) -> Result<Vec<String>, DockerError>;
    /// How many times the runtime restarted the container. `None` when there
    /// is no container to ask about.
    async fn restart_count(&self, name: &str) -> Result<Option<u32>, DockerError>;
    async fn network_gateway(
        &self,
        network: AppNetwork<'_>,
    ) -> Result<std::net::IpAddr, DockerError>;
    async fn image_nonroot(&self, image: &str, pull_missing: bool) -> Result<bool, DockerError>;
    async fn ensure_network(&self, name: &str) -> Result<(), DockerError>;
    async fn ensure_private_network(&self, name: &str) -> Result<(), DockerError>;
    /// Reconciles only Platform private networks. Never starts a container.
    async fn sync_private_networks(
        &self,
        container: &str,
        networks: &[String],
    ) -> Result<(), DockerError>;
    /// Removes a network when it is there, and says whether it was. A network
    /// with members is left alone and reported as an error, never force-removed.
    async fn remove_network_if_exists(&self, name: &str) -> Result<bool, DockerError>;
    async fn pull_image(&self, image: &str) -> Result<(), DockerError>;
    /// The id of the image a reference points to on this Host, or `None`
    /// when the Host does not have it.
    async fn image_id(&self, image: &str) -> Result<Option<String>, DockerError>;
    async fn container_images(&self) -> Result<Vec<String>, DockerError>;
    async fn remove_image_repository(&self, repository: &str) -> Result<(), DockerError>;
    async fn build_image(&self, path: &str, tag: &str) -> Result<(), DockerError>;
    async fn build_image_with_logs(
        &self,
        path: &str,
        tag: &str,
        _logs: mpsc::Sender<String>,
    ) -> Result<(), DockerError> {
        self.build_image(path, tag).await
    }
    async fn run_application(&self, config: ApplicationContainer) -> Result<(), DockerError>;
    async fn remove_container(&self, name: &str) -> Result<(), DockerError>;
    async fn stream_logs(
        &self,
        container_name: &str,
    ) -> Result<mpsc::Receiver<String>, DockerError>;

    /// The container's state, or `None` when there is no such container.
    async fn container_state(&self, name: &str) -> Result<Option<ContainerState>, DockerError>;
    /// The immutable image the container actually runs, never its moving tag.
    async fn container_image_id(&self, name: &str) -> Result<String, DockerError>;

    /// Resource usage of every running Application container, joined to its
    /// Application by label. Containers the Platform does not own are not
    /// the Platform's to report.
    async fn container_stats(&self) -> Result<Vec<ContainerStats>, DockerError>;
    /// The bytes each local volume holds, by name. Measuring walks every
    /// volume, so a caller keeps the answer for a while.
    async fn volume_sizes(&self) -> Result<std::collections::HashMap<String, u64>, DockerError> {
        Ok(Default::default())
    }
    /// What `docker top` lists for a running container.
    async fn container_processes(
        &self,
        _name: &str,
    ) -> Result<Vec<crate::processes::Process>, DockerError> {
        Ok(Vec::new())
    }
    async fn open_terminal(
        &self,
        container: &str,
        size: crate::terminal::Size,
        user: Option<&str>,
    ) -> Result<crate::terminal::Session, DockerError>;
    async fn start_container(&self, name: &str) -> Result<(), DockerError>;
    async fn stop_container(&self, name: &str) -> Result<(), DockerError>;
    async fn restart_container(&self, name: &str) -> Result<(), DockerError>;

    /// Writes the project and brings it up. Images are pulled as needed and
    /// only the services whose definition changed are recreated.
    async fn compose_up(&self, project: &ComposeProject) -> Result<(), DockerError>;
    /// Explicit recovery must use local immutable images and never pull.
    async fn compose_up_pinned(&self, project: &ComposeProject) -> Result<(), DockerError>;
    async fn compose_start(&self, project: &ComposeProject) -> Result<(), DockerError>;
    async fn compose_stop(&self, project: &ComposeProject) -> Result<(), DockerError>;
    async fn compose_restart(&self, project: &ComposeProject) -> Result<(), DockerError>;
    /// Replaces every container of the project with a new one from the image
    /// on the Host, the way a restart would, but picking up a newer image.
    async fn compose_recreate(&self, project: &ComposeProject) -> Result<(), DockerError>;
    /// Removes the containers and the project network. Volumes stay: they
    /// are the Application's data, and removing an Application is not
    /// permission to delete what it wrote.
    async fn compose_down(&self, project: &ComposeProject) -> Result<(), DockerError>;
    /// `compose_down`, and the project's named volumes with it, for an
    /// Application whose data the Operator chose to delete. A volume the
    /// file declares `external` is not the project's and stays.
    async fn compose_down_with_volumes(&self, project: &ComposeProject) -> Result<(), DockerError> {
        self.compose_down(project).await
    }
    /// Removes one image reference, never by force: an image a container
    /// still uses stays, and that is not an error. Says whether it went.
    async fn remove_image(&self, _reference: &str) -> Result<bool, DockerError> {
        Ok(false)
    }
    /// Every image on the Host: its reference (its id, when nothing tags it
    /// any more), its immutable id (`sha256:…`) and the bytes it takes.
    async fn image_references(&self) -> Result<Vec<(String, String, u64)>, DockerError> {
        Ok(Vec::new())
    }
    /// Removes a volume no container uses; says whether it went.
    async fn remove_volume(&self, _name: &str) -> Result<bool, DockerError> {
        Ok(false)
    }
    /// The name of every container on the Host, running or not, whoever owns it.
    async fn container_names(&self) -> Result<Vec<String>, DockerError> {
        Ok(Vec::new())
    }
    /// Every service's output, interleaved and prefixed by service name.
    async fn stream_compose_logs(
        &self,
        project: &ComposeProject,
    ) -> Result<mpsc::Receiver<String>, DockerError>;
}

/// Docker, as the Platform drives it: the `docker` CLI on this Host.
#[derive(Default)]
pub struct CliDocker;

impl CliDocker {
    pub fn new() -> Self {
        CliDocker
    }
}

#[async_trait]
impl DockerRuntime for CliDocker {
    async fn postgres(
        &self,
        request: &crate::postgres::runtime::Request,
    ) -> Result<String, DockerError> {
        crate::postgres::runtime::execute(request).await
    }
    async fn pin_source_image(
        &self,
        image: &str,
        registry_config: Option<&Path>,
        secrets: &crate::redaction::Secrets,
        limit: std::time::Duration,
    ) -> Result<String, DockerError> {
        source_docker(
            registry_config,
            &["pull", "--quiet", image],
            false,
            secrets,
            limit,
        )
        .await?;
        let info = source_image_info(registry_config, image, secrets, limit).await?;
        source_image_id(&info)
    }

    async fn build_source(&self, build: &SourceBuild) -> Result<String, DockerError> {
        if build.build_args.contains_key("BUILDKIT_SYNTAX") {
            return Err(source_refusal(
                "BUILDKIT_SYNTAX cannot replace the checked Dockerfile frontend",
            ));
        }
        let mut pinned = std::collections::BTreeMap::new();
        let mut base_shells = std::collections::BTreeMap::new();
        for image in &build.base_images {
            source_docker(
                build.registry_config.as_deref(),
                &["pull", "--quiet", image],
                false,
                &build.secrets,
                build.timeouts.image,
            )
            .await?;
            let info = source_image_info(
                build.registry_config.as_deref(),
                image,
                &build.secrets,
                build.timeouts.image,
            )
            .await?;
            if info.get("onbuild").is_some_and(|value| {
                !value.is_null() && value.as_array().is_none_or(|values| !values.is_empty())
            }) {
                return Err(source_refusal(
                    "base images with inherited ONBUILD instructions are refused",
                ));
            }
            let digest = info
                .get("digests")
                .and_then(serde_json::Value::as_array)
                .and_then(|values| values.first())
                .and_then(serde_json::Value::as_str)
                .filter(|value| value.contains("@sha256:"))
                .ok_or_else(|| source_refusal("base image has no immutable registry digest"))?;
            pinned.insert(image.clone(), digest.to_string());
            if let Some(shell) = info
                .get("shell")
                .and_then(serde_json::Value::as_array)
                .filter(|shell| !shell.is_empty())
            {
                let shell: Option<Vec<String>> = shell
                    .iter()
                    .map(|value| value.as_str().map(str::to_owned))
                    .collect();
                base_shells.insert(
                    digest.to_string(),
                    shell.ok_or_else(|| source_refusal("base image shell metadata is invalid"))?,
                );
            }
        }
        let text = std::fs::read_to_string(&build.dockerfile)
            .map_err(|_| source_refusal("Dockerfile cannot be read"))?;
        // The source parser refuses multiline FROM and custom frontends. Only
        // literal registry image tokens change; stage names remain intact.
        let mut text = text
            .lines()
            .map(|line| {
                let trimmed = line.trim_start();
                if trimmed
                    .split_whitespace()
                    .next()
                    .is_some_and(|word| word.eq_ignore_ascii_case("FROM"))
                {
                    let words: Vec<_> = trimmed.split_whitespace().collect();
                    if let Some(digest) = words.get(1).and_then(|image| pinned.get(*image)) {
                        let tail = if words.len() == 4 {
                            format!(" AS {}", words[3])
                        } else {
                            String::new()
                        };
                        return format!("FROM {digest}{tail}");
                    }
                }
                line.to_string()
            })
            .collect::<Vec<_>>()
            .join("\n");
        if let Some(target) = &build.target {
            text = crate::source::stages_for(
                crate::source::dockerfile_instructions(&text)
                    .map_err(|_| source_refusal("Dockerfile cannot be parsed"))?,
                target,
            )
            .map_err(|_| source_refusal("build target needs stages the Dockerfile lacks"))?
            .join("\n");
        }
        let needs_guard = build.strict
            && crate::source::dockerfile_instructions(&text)
                .map_err(|_| source_refusal("Dockerfile cannot be parsed"))?
                .iter()
                .any(|line| {
                    line.split_whitespace()
                        .next()
                        .is_some_and(|word| word.eq_ignore_ascii_case("RUN"))
                });
        let guard_name = format!("sf_guard_{:032x}", rand::random::<u128>());
        let mut guard_context = None;
        let mut cleanup = TemporaryFiles::default();
        if needs_guard {
            let architecture = source_docker(
                build.registry_config.as_deref(),
                &["info", "--format", "{{.OSType}}/{{.Architecture}}"],
                true,
                &build.secrets,
                build.timeouts.image,
            )
            .await?;
            let architecture = String::from_utf8_lossy(&architecture);
            let host = match std::env::consts::ARCH {
                "aarch64" => "aarch64",
                "x86_64" => "x86_64",
                _ => "unsupported",
            };
            let server = architecture
                .trim()
                .replace("/arm64", "/aarch64")
                .replace("/amd64", "/x86_64");
            if std::env::consts::OS != "linux"
                || server != format!("linux/{host}")
                || host == "unsupported"
            {
                return Err(source_refusal(
                    "Dockerfile RUN requires a Linux Host matching the Docker architecture",
                ));
            }
            let directory = build
                .registry_config
                .as_deref()
                .and_then(Path::parent)
                .or_else(|| build.context.parent())
                .ok_or_else(|| source_refusal("Dockerfile has no private directory"))?
                .join(format!(".sf-guard-{:032x}", rand::random::<u128>()));
            cleanup.directories.push(directory.clone());
            let launcher = crate::source_build_guard::compile(&directory).map_err(|_| {
                source_refusal(
                    "Dockerfile RUN requires the release build guard, or /usr/bin/cc and static libc, on the Linux Host",
                )
            })?;
            let context = directory.join("context");
            std::fs::create_dir(&context)
                .map_err(|_| source_refusal("trusted build context cannot be created"))?;
            std::fs::set_permissions(&context, std::fs::Permissions::from_mode(0o700))
                .map_err(|_| source_refusal("trusted build context cannot be protected"))?;
            let guard_path = context.join(&guard_name);
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o555)
                .open(&guard_path)
                .map_err(|_| {
                    source_refusal("build guard filename collided with checkout content")
                })?;
            cleanup.files.push(guard_path.clone());
            file.write_all(
                &std::fs::read(launcher)
                    .map_err(|_| source_refusal("trusted build guard cannot be read"))?,
            )
            .map_err(|_| source_refusal("trusted build guard cannot be copied"))?;
            file.set_permissions(std::fs::Permissions::from_mode(0o555))
                .map_err(|_| source_refusal("trusted build guard cannot be protected"))?;
            let mut ignore = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(context.join(".dockerignore"))
                .map_err(|_| source_refusal("trusted context ignore rules cannot be written"))?;
            ignore
                .write_all(format!("*\n!/{guard_name}\n").as_bytes())
                .map_err(|_| source_refusal("trusted context ignore rules cannot be written"))?;
            guard_context = Some(context);
            text = crate::source::guard::dockerfile(&text, &guard_name, &base_shells)
                .map_err(|_| source_refusal("Dockerfile RUN or SHELL is unsupported"))?;
        }
        let prepared = build.dockerfile.with_file_name(format!(
            ".platform-dockerfile-{:032x}",
            rand::random::<u128>()
        ));
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&prepared)
            .map_err(|_| source_refusal("prepared Dockerfile cannot be written"))?;
        cleanup.files.push(prepared.clone());
        file.write_all(text.as_bytes())
            .map_err(|_| source_refusal("prepared Dockerfile cannot be written"))?;
        {
            let source_ignore = build.dockerfile.with_file_name(format!(
                "{}.dockerignore",
                build
                    .dockerfile
                    .file_name()
                    .ok_or_else(|| source_refusal("Dockerfile name is invalid"))?
                    .to_string_lossy()
            ));
            let source_ignore = if source_ignore.exists() {
                source_ignore
            } else {
                build.context.join(".dockerignore")
            };
            let ignore = if source_ignore.exists() {
                std::fs::read_to_string(source_ignore)
                    .map_err(|_| source_refusal("Docker context ignore rules cannot be read"))?
            } else {
                String::new()
            };
            let prepared_ignore = prepared.with_file_name(format!(
                "{}.dockerignore",
                prepared.file_name().unwrap().to_string_lossy()
            ));
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&prepared_ignore)
                .map_err(|_| {
                    source_refusal("prepared Docker context ignore rules cannot be written")
                })?;
            cleanup.files.push(prepared_ignore);
            file.write_all(ignore.as_bytes()).map_err(|_| {
                source_refusal("prepared Docker context ignore rules cannot be written")
            })?;
        }
        let mut args = vec![
            "build".to_owned(),
            "--progress=plain".into(),
            "--file".into(),
            prepared.to_string_lossy().into_owned(),
            "--tag".into(),
            build.tag.clone(),
        ];
        if let Some(context) = guard_context {
            args.extend([
                "--build-context".into(),
                format!("{guard_name}={}", context.display()),
            ]);
        }
        if let Some(target) = &build.target {
            args.extend(["--target".into(), target.clone()]);
        }
        for (name, value) in &build.build_args {
            args.extend(["--build-arg".into(), format!("{name}={value}")]);
        }
        for (name, path) in &build.secret_files {
            args.extend([
                "--secret".into(),
                format!("id={name},src={}", path.display()),
            ]);
        }
        args.push(build.context.to_string_lossy().into_owned());
        let refs: Vec<_> = args.iter().map(String::as_str).collect();
        source_docker(
            build.registry_config.as_deref(),
            &refs,
            false,
            &build.secrets,
            build.timeouts.build,
        )
        .await?;
        let info = source_image_info(
            build.registry_config.as_deref(),
            &build.tag,
            &build.secrets,
            build.timeouts.image,
        )
        .await?;
        if !info
            .get("user")
            .and_then(serde_json::Value::as_str)
            .is_some_and(crate::source::nonroot_user)
        {
            return Err(source_refusal(
                "built image must have an explicit numeric nonzero user",
            ));
        }
        source_image_id(&info)
    }
    async fn open_terminal(
        &self,
        container: &str,
        size: crate::terminal::Size,
        user: Option<&str>,
    ) -> Result<crate::terminal::Session, DockerError> {
        crate::terminal::open(container, size, user).await
    }

    async fn volume_sizes(&self) -> Result<std::collections::HashMap<String, u64>, DockerError> {
        let step = "failed to measure volumes";
        let output = docker_output_async(["system", "df", "-v", "--format", "{{json .Volumes}}"])
            .await
            .map_err(|error| DockerError::spawn(step, error))?;
        if !output.status.success() {
            return Err(DockerError::refused(step, &output));
        }
        Ok(parse_volume_sizes(&String::from_utf8_lossy(&output.stdout)))
    }

    async fn container_images(&self) -> Result<Vec<String>, DockerError> {
        let step = "failed to check images used by containers";
        let output = docker_output_async(["ps", "-a", "--format", "{{.Image}}"])
            .await
            .map_err(|error| DockerError::spawn(step, error))?;
        if !output.status.success() {
            return Err(DockerError::refused(step, &output));
        }
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::to_owned)
            .collect())
    }

    async fn remove_image_repository(&self, repository: &str) -> Result<(), DockerError> {
        let step = format!("failed to remove image '{repository}'");
        let output = docker_output_async([
            "image",
            "ls",
            "--filter",
            &format!("reference={repository}:*"),
            "--format",
            "{{.Repository}}:{{.Tag}}",
        ])
        .await
        .map_err(|error| DockerError::spawn(&step, error))?;
        if !output.status.success() {
            return Err(DockerError::refused(&step, &output));
        }
        let tags = String::from_utf8_lossy(&output.stdout);
        if tags.trim().is_empty() {
            return Ok(());
        }
        let output = tokio::process::Command::new("docker")
            .args(["image", "rm"])
            .args(tags.lines())
            .output()
            .await
            .map_err(|error| DockerError::spawn(&step, error))?;
        if !output.status.success() {
            return Err(DockerError::refused(&step, &output));
        }
        Ok(())
    }

    async fn ping(&self) -> Result<(), DockerError> {
        // Check if docker is available
        let output = docker_output(["info"]).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                DockerError::Unavailable(
                    "Docker is not installed. Install Docker and try again.".into(),
                )
            } else {
                DockerError::spawn("failed to run 'docker info'", e)
            }
        })?;

        if !output.status.success() {
            return Err(DockerError::Unavailable(
                "Docker daemon is not running. Start Docker and try again.".into(),
            ));
        }

        Ok(())
    }

    async fn container_running(&self, name: &str) -> Result<bool, DockerError> {
        let output = docker_output(["inspect", "-f", "{{.State.Running}}", name])
            .map_err(|e| DockerError::Unavailable(e.to_string()))?;

        // A container that is not there at all makes `inspect` exit non-zero,
        // which is an answer, not an error.
        Ok(output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == "true")
    }

    async fn application_containers(&self, id: &str) -> Result<Vec<String>, DockerError> {
        let output = docker_output([
            "ps",
            "-a",
            "--filter",
            &format!("label=sf.app.id={id}"),
            "--format",
            "{{.Names}}",
        ])
        .map_err(|e| DockerError::spawn("failed to list Application containers", e))?;
        if !output.status.success() {
            return Err(DockerError::refused(
                "failed to list Application containers",
                &output,
            ));
        }
        let mut names: Vec<String> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::to_owned)
            .collect();
        names.sort();
        // Older Applications predate identity labels.
        if names.is_empty() {
            names.push(crate::apps::container_name_for(id));
        }
        Ok(names)
    }

    async fn restart_count(&self, name: &str) -> Result<Option<u32>, DockerError> {
        let output = docker_output(["inspect", "-f", "{{.RestartCount}}", name])
            .map_err(|e| DockerError::Unavailable(e.to_string()))?;

        // As with `container_running`, a missing container is an answer.
        if !output.status.success() {
            return Ok(None);
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().parse().ok())
    }

    async fn image_id(&self, image: &str) -> Result<Option<String>, DockerError> {
        let output = docker_output(["image", "inspect", "-f", "{{.Id}}", image])
            .map_err(|e| DockerError::spawn(format!("failed to inspect image '{image}'"), e))?;

        // An image the Host does not have yet is an answer, not a failure.
        if !output.status.success() {
            return Ok(None);
        }
        let id = String::from_utf8_lossy(&output.stdout).trim().to_string();
        Ok((!id.is_empty()).then_some(id))
    }

    async fn network_gateway(
        &self,
        network: AppNetwork<'_>,
    ) -> Result<std::net::IpAddr, DockerError> {
        network.gateway(|args| docker_output(args))
    }

    async fn image_nonroot(&self, image: &str, pull_missing: bool) -> Result<bool, DockerError> {
        inspect_image_user(self, image, pull_missing, || {
            docker_output([
                "image",
                "inspect",
                "--format",
                r#"{{with index .Config "User"}}{{.}}{{end}}"#,
                image,
            ])
        })
        .await
    }

    async fn ensure_network(&self, name: &str) -> Result<(), DockerError> {
        let output = docker_output(["network", "inspect", name])
            .map_err(|e| DockerError::spawn("failed to inspect the Docker network", e))?;

        if output.status.success() {
            return Ok(());
        }

        let create = docker_output(["network", "create", name])
            .map_err(|e| DockerError::spawn("failed to create the Docker network", e))?;

        // Deploys run side by side, and each makes sure every Application's
        // network exists, so another one may have created it a moment ago.
        if !create.status.success() && !created_meanwhile(name, &create) {
            return Err(DockerError::refused(
                format!("failed to create the Docker network '{name}'"),
                &create,
            ));
        }

        Ok(())
    }

    async fn ensure_private_network(&self, name: &str) -> Result<(), DockerError> {
        let inspect = docker_output(["network", "inspect", "--format", "{{.Internal}}", name])
            .map_err(|error| DockerError::spawn("failed to inspect private network", error))?;
        if inspect.status.success() {
            return if String::from_utf8_lossy(&inspect.stdout).trim() == "true" {
                Ok(())
            } else {
                Err(DockerError::Unavailable(format!(
                    "network '{name}' exists but is not internal"
                )))
            };
        }
        let create = docker_output(["network", "create", "--internal", name])
            .map_err(|error| DockerError::spawn("failed to create private network", error))?;
        // As for ensure_network: a deploy running beside this one may have
        // just created it. It must still be internal.
        if !create.status.success() {
            let internal = docker_output(["network", "inspect", "--format", "{{.Internal}}", name])
                .is_ok_and(|output| {
                    output.status.success()
                        && String::from_utf8_lossy(&output.stdout).trim() == "true"
                });
            if !(already_exists(&create) && internal) {
                return Err(DockerError::refused(
                    "failed to create private network",
                    &create,
                ));
            }
        }
        Ok(())
    }

    async fn sync_private_networks(
        &self,
        container: &str,
        networks: &[String],
    ) -> Result<(), DockerError> {
        private_networks::reconcile(container, networks, |args, step| {
            docker_output(args).map_err(|error| DockerError::spawn(step, error))
        })
    }

    async fn remove_network_if_exists(&self, name: &str) -> Result<bool, DockerError> {
        let inspect = docker_output(["network", "inspect", name])
            .map_err(|e| DockerError::spawn("failed to inspect the Docker network", e))?;

        if !inspect.status.success() {
            return Ok(false);
        }

        let remove = docker_output(["network", "rm", name])
            .map_err(|e| DockerError::spawn("failed to remove the Docker network", e))?;

        if !remove.status.success() {
            return Err(DockerError::refused(
                format!("failed to remove the Docker network '{name}'"),
                &remove,
            ));
        }

        Ok(true)
    }

    async fn pull_image(&self, image: &str) -> Result<(), DockerError> {
        if built_on_host(image) {
            let step =
                format!("custom image '{image}' is not available on this Host; build it again");
            let output = docker_output(["image", "inspect", image])
                .map_err(|error| DockerError::spawn(step.clone(), error))?;
            return if output.status.success() {
                Ok(())
            } else {
                Err(DockerError::refused(step, &output))
            };
        }
        let output = docker_output(["pull", image])
            .map_err(|e| DockerError::spawn(format!("failed to pull image '{image}'"), e))?;

        if !output.status.success() {
            return Err(DockerError::refused(
                format!("failed to pull image '{image}'"),
                &output,
            ));
        }

        Ok(())
    }

    async fn build_image(&self, path: &str, tag: &str) -> Result<(), DockerError> {
        let output = tokio::process::Command::new("docker")
            .args(["build", "-t", tag, path])
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|e| DockerError::spawn(format!("failed to build image from '{path}'"), e))?;

        if !output.status.success() {
            return Err(DockerError::refused(
                format!("failed to build image from '{path}'"),
                &output,
            ));
        }

        Ok(())
    }

    async fn build_image_with_logs(
        &self,
        path: &str,
        tag: &str,
        logs: mpsc::Sender<String>,
    ) -> Result<(), DockerError> {
        use std::process::Stdio;
        use tokio::io::AsyncReadExt;

        let step = format!("failed to build image '{tag}'");
        let mut child = tokio::process::Command::new("docker")
            .args(["build", "--progress=plain", "-t", tag, path])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| DockerError::spawn(&step, error))?;
        async fn forward(
            mut reader: impl tokio::io::AsyncRead + Unpin,
            logs: mpsc::Sender<String>,
        ) -> std::io::Result<()> {
            let mut buffer = [0; 4096];
            loop {
                let count = reader.read(&mut buffer).await?;
                if count == 0 {
                    return Ok(());
                }
                let _ = logs
                    .send(String::from_utf8_lossy(&buffer[..count]).into_owned())
                    .await;
            }
        }
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let (_, _, status) = tokio::try_join!(
            forward(stdout, logs.clone()),
            forward(stderr, logs),
            child.wait()
        )
        .map_err(|error| DockerError::spawn(&step, error))?;
        if !status.success() {
            return Err(DockerError::Command(
                step,
                Box::new(std::io::Error::other(format!(
                    "Docker exited with {status}. See the build log."
                ))),
            ));
        }
        Ok(())
    }

    async fn run_application(&self, config: ApplicationContainer) -> Result<(), DockerError> {
        let nonroot = config
            .labels
            .iter()
            .any(|(key, value)| key == "sf.source" && value == "git")
            || self.image_nonroot(&config.image, true).await?;
        config.run(nonroot, docker_command_output)
    }

    async fn remove_container(&self, name: &str) -> Result<(), DockerError> {
        let output = docker_output(["rm", "-f", name])
            .map_err(|e| DockerError::spawn(format!("failed to remove container '{name}'"), e))?;

        if !output.status.success() {
            return Err(DockerError::refused(
                format!("failed to remove container '{name}'"),
                &output,
            ));
        }

        Ok(())
    }

    async fn stream_logs(
        &self,
        container_name: &str,
    ) -> Result<mpsc::Receiver<String>, DockerError> {
        let (tx, rx) = mpsc::channel::<String>(64);
        let name = container_name.to_string();

        tokio::task::spawn(async move {
            let mut child = match tokio::process::Command::new("docker")
                .args(["logs", "-f", &name])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
            {
                Ok(c) => c,
                Err(e) => {
                    let _ = tx.send(format!("failed to start log stream: {e}")).await;
                    return;
                }
            };

            use tokio::io::AsyncBufReadExt;
            let stdout = child.stdout.take().unwrap();
            let stderr = child.stderr.take().unwrap();

            let mut stdout_lines = tokio::io::BufReader::new(stdout).lines();
            let mut stderr_lines = tokio::io::BufReader::new(stderr).lines();

            loop {
                tokio::select! {
                    _ = tx.closed() => break,
                    result = stdout_lines.next_line() => {
                        match result {
                            Ok(Some(line)) => {
                                if tx.send(line).await.is_err() {
                                    break; // receiver dropped (client disconnected)
                                }
                            }
                            Ok(None) => break,
                            Err(_) => break,
                        }
                    }
                    result = stderr_lines.next_line() => {
                        match result {
                            Ok(Some(line)) => {
                                if tx.send(line).await.is_err() {
                                    break;
                                }
                            }
                            Ok(None) => break,
                            Err(_) => break,
                        }
                    }
                }
            }

            let _ = child.kill().await;
        });

        Ok(rx)
    }

    async fn container_state(&self, name: &str) -> Result<Option<ContainerState>, DockerError> {
        let args = [
            "inspect",
            "-f",
            "{{.ID}} {{.State.StartedAt}} {{.State.Status}} {{.State.ExitCode}} {{.RestartCount}} {{if .State.Health}}{{.State.Health.Status}}{{end}}",
            name,
        ];
        let output = tokio::process::Command::new("docker")
            .args(args)
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|e| DockerError::spawn(format!("failed to inspect container '{name}'"), e))?;
        crate::command_log::record(&args, &output);

        // No such container is an answer, not an error.
        if !output.status.success() {
            return Ok(None);
        }

        let text = String::from_utf8_lossy(&output.stdout);
        let mut parts = text.split_whitespace();
        let id = parts.next().unwrap_or_default().to_owned();
        let started_at = parts.next().unwrap_or_default().to_owned();
        let status = parts.next().unwrap_or("unknown").to_string();
        let exit_code = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
        let restarts = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
        Ok(Some(ContainerState {
            id,
            started_at,
            status,
            exit_code,
            restarts,
            health: parts.next().map(str::to_owned),
        }))
    }

    async fn container_image_id(&self, name: &str) -> Result<String, DockerError> {
        let output = tokio::process::Command::new("docker")
            .args(["inspect", "--format", "{{.Image}}", name])
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|e| DockerError::spawn("could not read the deployed image", e))?;
        if !output.status.success() {
            return Err(DockerError::refused(
                "could not read the deployed image",
                &output,
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    async fn container_stats(&self) -> Result<Vec<ContainerStats>, DockerError> {
        // Two calls, not one: `docker stats` does not print labels, and the
        // join key is the container name both outputs share.
        let stats = docker_output(["stats", "--no-stream", "--format", "{{json .}}"])
            .map_err(|e| DockerError::spawn("failed to sample Application stats", e))?;
        if !stats.status.success() {
            return Err(DockerError::refused(
                "failed to sample Application stats",
                &stats,
            ));
        }
        let owners = docker_output([
            "ps",
            "--filter",
            "label=sf.app.id",
            "--format",
            "{{.Names}}\t{{.Label \"sf.app.id\"}}",
        ])
        .map_err(|e| DockerError::spawn("failed to list Application containers", e))?;
        if !owners.status.success() {
            return Err(DockerError::refused(
                "failed to list Application containers",
                &owners,
            ));
        }
        let owners: Vec<(String, String)> = String::from_utf8_lossy(&owners.stdout)
            .lines()
            .filter_map(|line| line.split_once('\t').map(|(n, id)| (n.into(), id.into())))
            .collect();

        let mut result = Vec::new();
        for line in String::from_utf8_lossy(&stats.stdout).lines() {
            let Some(raw) = parse_stats_line(line) else {
                continue;
            };
            let Some(application) = owners.iter().find(|(name, _)| *name == raw.name) else {
                continue;
            };
            result.push(ContainerStats {
                container: raw.name,
                application: application.1.clone(),
                cpu_percent: raw.cpu_percent,
                memory_bytes: raw.memory_bytes,
                memory_limit_bytes: raw.memory_limit_bytes,
                rx_bytes: raw.rx_bytes,
                tx_bytes: raw.tx_bytes,
            });
        }
        Ok(result)
    }

    async fn container_processes(
        &self,
        name: &str,
    ) -> Result<Vec<crate::processes::Process>, DockerError> {
        let step = format!("failed to list the processes of container '{name}'");
        let output = docker_output(["top", name, "-eo", "pid,ppid,user,pcpu,rss,args"])
            .map_err(|e| DockerError::spawn(&step, e))?;
        if !output.status.success() {
            return Err(DockerError::refused(&step, &output));
        }
        Ok(crate::processes::parse_ps(&String::from_utf8_lossy(
            &output.stdout,
        )))
    }

    async fn start_container(&self, name: &str) -> Result<(), DockerError> {
        docker(
            &["start", name],
            format!("failed to start container '{name}'"),
        )
    }

    async fn stop_container(&self, name: &str) -> Result<(), DockerError> {
        docker(
            &["stop", name],
            format!("failed to stop container '{name}'"),
        )
    }

    async fn restart_container(&self, name: &str) -> Result<(), DockerError> {
        docker(
            &["restart", name],
            format!("failed to restart container '{name}'"),
        )
    }

    async fn compose_up(&self, project: &ComposeProject) -> Result<(), DockerError> {
        write_project(project)?;
        compose(
            project,
            &["up", "-d", "--remove-orphans"],
            "failed to bring the Application up",
        )
    }

    async fn compose_up_pinned(&self, project: &ComposeProject) -> Result<(), DockerError> {
        write_project(project)?;
        compose(
            project,
            &["up", "-d", "--remove-orphans", "--pull", "never"],
            "failed to recover the Application",
        )
    }

    async fn compose_start(&self, project: &ComposeProject) -> Result<(), DockerError> {
        compose(project, &["start"], "failed to start the Application")
    }

    async fn compose_stop(&self, project: &ComposeProject) -> Result<(), DockerError> {
        compose(project, &["stop"], "failed to stop the Application")
    }

    async fn compose_restart(&self, project: &ComposeProject) -> Result<(), DockerError> {
        compose(project, &["restart"], "failed to restart the Application")
    }

    async fn compose_recreate(&self, project: &ComposeProject) -> Result<(), DockerError> {
        write_project(project)?;
        compose(
            project,
            &["up", "-d", "--force-recreate", "--remove-orphans"],
            "failed to recreate the Application",
        )
    }

    async fn compose_down(&self, project: &ComposeProject) -> Result<(), DockerError> {
        if !project_file(project).exists() {
            return Ok(());
        }
        compose(
            project,
            &["down", "--remove-orphans"],
            "failed to remove the Application",
        )
    }

    async fn compose_down_with_volumes(&self, project: &ComposeProject) -> Result<(), DockerError> {
        if !project_file(project).exists() {
            return Ok(());
        }
        compose(
            project,
            &["down", "--remove-orphans", "--volumes"],
            "failed to remove the Application and its volumes",
        )
    }

    async fn remove_image(&self, reference: &str) -> Result<bool, DockerError> {
        let output = docker_output_async(["image", "rm", reference])
            .await
            .map_err(|e| DockerError::spawn(format!("failed to remove image '{reference}'"), e))?;
        Ok(output.status.success())
    }

    async fn image_references(&self) -> Result<Vec<(String, String, u64)>, DockerError> {
        let step = "failed to list images";
        let listed = docker_output_async([
            "image",
            "ls",
            "--format",
            "{{.Repository}}:{{.Tag}} {{.ID}}",
        ])
        .await
        .map_err(|e| DockerError::spawn(step, e))?;
        if !listed.status.success() {
            return Err(DockerError::refused(step, &listed));
        }
        let references: Vec<(String, String)> = String::from_utf8_lossy(&listed.stdout)
            .lines()
            .filter_map(|line| line.split_once(' '))
            .map(|(reference, id)| (reference.to_string(), id.to_string()))
            .collect();
        let mut ids: Vec<&str> = references.iter().map(|(_, id)| id.as_str()).collect();
        ids.sort_unstable();
        ids.dedup();
        let mut sizes = std::collections::HashMap::new();
        if !ids.is_empty() {
            let inspected = tokio::process::Command::new("docker")
                .args(["image", "inspect", "--format", "{{.Id}} {{.Size}}"])
                .args(&ids)
                .output()
                .await
                .map_err(|e| DockerError::spawn(step, e))?;
            for line in String::from_utf8_lossy(&inspected.stdout).lines() {
                if let Some((id, size)) = line.split_once(' ') {
                    sizes.insert(id.to_string(), size.trim().parse::<u64>().unwrap_or(0));
                }
            }
        }
        Ok(references
            .into_iter()
            .filter_map(|(reference, short)| {
                let (full, bytes) = sizes
                    .iter()
                    .find(|(full, _)| full.trim_start_matches("sha256:").starts_with(&short))?;
                // An image a newer pull took the tag from is known by its id.
                let reference = if reference.contains("<none>") {
                    full.clone()
                } else {
                    reference
                };
                Some((reference, full.clone(), *bytes))
            })
            .collect())
    }

    async fn remove_volume(&self, name: &str) -> Result<bool, DockerError> {
        let output = docker_output_async(["volume", "rm", name])
            .await
            .map_err(|e| DockerError::spawn(format!("failed to remove volume '{name}'"), e))?;
        Ok(output.status.success())
    }

    async fn container_names(&self) -> Result<Vec<String>, DockerError> {
        let step = "failed to list containers";
        let output = docker_output_async(["ps", "-a", "--format", "{{.Names}}"])
            .await
            .map_err(|error| DockerError::spawn(step, error))?;
        if !output.status.success() {
            return Err(DockerError::refused(step, &output));
        }
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::to_owned)
            .collect())
    }

    async fn stream_compose_logs(
        &self,
        project: &ComposeProject,
    ) -> Result<mpsc::Receiver<String>, DockerError> {
        let file = project_file(project);
        let mut args = compose_args(project, &file);
        args.extend(
            ["logs", "--follow", "--no-color", "--tail", "200"]
                .iter()
                .map(|s| s.to_string()),
        );
        Ok(spawn_log_stream("docker", args))
    }
}

/// Images the Platform builds itself: custom images and development images.
/// They have no registry to be pulled from.
/// The Operator's Docker configuration directory, as the CLI finds it.
fn operator_docker_config() -> Option<std::path::PathBuf> {
    std::env::var_os("DOCKER_CONFIG")
        .map(std::path::PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".docker")))
}

/// The endpoint the Operator's Docker CLI talks to now, for commands that run
/// with an isolated DOCKER_CONFIG. Asked each time, since a context switch
/// moves the rest of the runtime's commands too. None when DOCKER_HOST
/// already says, since those commands inherit it, or when the CLI cannot
/// tell.
fn operator_docker_host() -> Option<String> {
    if std::env::var_os("DOCKER_HOST").is_some() {
        return None;
    }
    let output = std::process::Command::new("docker")
        .args([
            "context",
            "inspect",
            "--format",
            "{{.Endpoints.docker.Host}}",
        ])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let host = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (output.status.success() && !host.is_empty()).then_some(host)
}

/// The configuration a Docker command with an isolated DOCKER_CONFIG uses:
/// these registry `auths`, and the Operator's plugin directories, since the
/// CLI looks for buildx under DOCKER_CONFIG and Homebrew puts it in
/// ~/.docker/cli-plugins.
pub fn isolated_config(auths: serde_json::Value) -> serde_json::Value {
    // In the order the Operator's CLI searches: their configured extra
    // directories first, then the config's own cli-plugins.
    let mut dirs = Vec::new();
    if let Some(config) = operator_docker_config() {
        if let Some(extra) = std::fs::read(config.join("config.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .and_then(|config| config["cliPluginsExtraDirs"].as_array().cloned())
        {
            dirs.extend(
                extra
                    .iter()
                    .filter_map(|dir| dir.as_str().map(str::to_owned)),
            );
        }
        let plugins = config.join("cli-plugins");
        if plugins.is_dir() {
            dirs.push(plugins.display().to_string());
        }
    }
    with_plugin_dirs(auths, dirs)
}

fn with_plugin_dirs(auths: serde_json::Value, dirs: Vec<String>) -> serde_json::Value {
    let mut config = serde_json::json!({ "auths": auths });
    if !dirs.is_empty() {
        config["cliPluginsExtraDirs"] = serde_json::json!(dirs);
    }
    config
}

/// Whether a failed `docker network create` says the name is taken.
fn already_exists(create: &std::process::Output) -> bool {
    String::from_utf8_lossy(&create.stderr).contains("already exists")
}

/// Whether a create that failed because the name is taken lost a race: the
/// network is there now.
fn created_meanwhile(name: &str, create: &std::process::Output) -> bool {
    already_exists(create)
        && docker_output(["network", "inspect", name]).is_ok_and(|output| output.status.success())
}

async fn inspect_image_user(
    docker: &impl DockerRuntime,
    image: &str,
    pull_missing: bool,
    inspect: impl Fn() -> std::io::Result<std::process::Output>,
) -> Result<bool, DockerError> {
    let step = format!("failed to inspect the user of image '{image}'");
    let inspect = || inspect().map_err(|error| DockerError::spawn(&step, error));
    let mut result = inspect()?;
    if !result.status.success() && String::from_utf8_lossy(&result.stderr).contains("No such image")
    {
        if !pull_missing || crate::deployments::immutable_image(image) {
            return Ok(false);
        }
        if !built_on_host(image) {
            docker.pull_image(image).await?;
            result = inspect()?;
        }
    }
    if !result.status.success() {
        return Err(DockerError::refused(step, &result));
    }
    Ok(nonroot_user(&String::from_utf8_lossy(&result.stdout)))
}

pub(crate) fn nonroot_user(user: &str) -> bool {
    let uid = user.split(':').next().unwrap_or_default().trim();
    !uid.is_empty() && uid != "root" && uid.parse::<u32>() != Ok(0)
}

pub fn built_on_host(image: &str) -> bool {
    image.starts_with("sf-img-")
        || image.starts_with("self-host-dev-")
        || image.starts_with("sha256:")
        || image.starts_with("sf-source-")
}

/// Runs one `docker` command and reports a refusal in Docker's words.
fn source_refusal(reason: impl Into<String>) -> DockerError {
    DockerError::Command(
        "Git build runtime refused the candidate".into(),
        Box::new(std::io::Error::other(reason.into())),
    )
}

#[derive(Default)]
struct TemporaryFiles {
    files: Vec<std::path::PathBuf>,
    directories: Vec<std::path::PathBuf>,
}
impl Drop for TemporaryFiles {
    fn drop(&mut self) {
        for file in &self.files {
            let _ = std::fs::remove_file(file);
        }
        for directory in &self.directories {
            let _ = std::fs::remove_dir_all(directory);
        }
    }
}

const DOCKER_RUN_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "TMPDIR",
    "DOCKER_HOST",
    "DOCKER_CONTEXT",
    "DOCKER_CONFIG",
    "DOCKER_TLS_VERIFY",
    "DOCKER_CERT_PATH",
    "XDG_RUNTIME_DIR",
    "XDG_CONFIG_HOME",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "all_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
];

fn prepare_run_env<'a>(
    env: &'a [String],
    command: &mut std::process::Command,
) -> std::io::Result<Vec<&'a str>> {
    let mut lines = Vec::new();
    let mut multiline = Vec::new();
    for entry in env {
        let (key, value) = entry
            .split_once('=')
            .filter(|(key, _)| {
                !key.is_empty()
                    && !key.contains('#')
                    && !key.contains(char::is_whitespace)
                    && !entry.contains('\0')
            })
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "invalid Docker environment entry",
                )
            })?;
        if value.contains(['\n', '\r']) {
            multiline.push((key, value));
        } else {
            lines.push(entry.as_str());
        }
    }
    if multiline.is_empty() {
        return Ok(lines);
    }

    command.env_clear();
    let mut host_keys = std::collections::HashSet::new();
    for (key, value) in std::env::vars_os() {
        if key
            .to_str()
            .is_some_and(|name| DOCKER_RUN_ENV.contains(&name))
        {
            command.env(&key, value);
        }
        host_keys.insert(key.to_ascii_uppercase());
    }
    for (key, value) in multiline {
        let name = key.to_ascii_uppercase();
        if DOCKER_RUN_ENV.contains(&name.as_str())
            || name.starts_with("DOCKER_")
            || name.starts_with("LD_")
            || name.starts_with("DYLD_")
            || name.ends_with("_PROXY")
            || host_keys.contains(std::ffi::OsStr::new(&name))
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "multiline Variable '{key}' uses a reserved Docker or Platform environment name"
                ),
            ));
        }
        command.arg("-e").arg(key).env(key, value);
    }
    Ok(lines)
}

impl TemporaryFiles {
    fn env_file(
        &mut self,
        env: &[String],
        command: &mut std::process::Command,
    ) -> std::io::Result<std::path::PathBuf> {
        use std::io::Write;
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

        let lines = prepare_run_env(env, command)?;
        let directory = crate::file_store::state_dir().join("env-files");
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&directory)?;
        let metadata = directory.symlink_metadata()?;
        if !metadata.is_dir() || metadata.permissions().mode() & 0o7777 != 0o700 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Docker environment directory must have mode 0700",
            ));
        }
        let path = directory.join(format!("sf-env-{}", uuid::Uuid::new_v4()));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        self.files.push(path.clone());
        for entry in lines {
            writeln!(file, "{entry}")?;
        }
        Ok(path)
    }
}

impl ApplicationContainer {
    fn run(
        &self,
        nonroot: bool,
        mut docker: impl FnMut(&mut std::process::Command) -> std::io::Result<std::process::Output>,
    ) -> Result<(), DockerError> {
        let mut args = vec![
            "run".to_string(),
            "-d".to_string(),
            "--name".to_string(),
            self.name.clone(),
            "--restart".to_string(),
            "unless-stopped".to_string(),
            "--network".to_string(),
            self.network.clone(),
        ];

        if crate::deployments::immutable_image(&self.image) {
            args.extend(["--pull".into(), "never".into()]);
        }

        for network in &self.additional_networks {
            args.extend(["--network".into(), network.clone()]);
        }
        if let Some(resolver) = crate::dns::container_resolver() {
            args.extend(["--dns".into(), resolver.to_string()]);
        }

        if nonroot {
            args.extend([
                "--security-opt".into(),
                "no-new-privileges:true".into(),
                "--cap-drop".into(),
                "ALL".into(),
            ]);
        }

        for (key, value) in &self.labels {
            args.push("--label".into());
            args.push(format!("{key}={value}"));
        }

        for port in &self.ports {
            args.push("-p".into());
            args.push(port.clone());
        }

        let mut command = std::process::Command::new("docker");
        command.args(args);
        let mut cleanup = TemporaryFiles::default();
        if !self.env.is_empty() {
            let path = cleanup.env_file(&self.env, &mut command).map_err(|error| {
                DockerError::spawn("failed to prepare the Application environment", error)
            })?;
            command.arg("--env-file").arg(path);
        }
        command.arg(&self.image);

        let _ = docker(std::process::Command::new("docker").args(["rm", "-f", &self.name]));
        let output = docker(&mut command);
        drop(cleanup);
        let output = output.map_err(|e| {
            DockerError::spawn(
                format!("failed to start Application container '{}'", self.name),
                e,
            )
        })?;

        if !output.status.success() {
            return Err(DockerError::refused(
                format!("failed to start Application container '{}'", self.name),
                &output,
            ));
        }

        Ok(())
    }
}

fn fake_source_id(value: &str) -> String {
    use sha2::Digest;
    format!("sha256:{:x}", sha2::Sha256::digest(value.as_bytes()))
}

async fn source_docker(
    registry_config: Option<&Path>,
    args: &[&str],
    capture: bool,
    secrets: &crate::redaction::Secrets,
    limit: std::time::Duration,
) -> Result<Vec<u8>, DockerError> {
    let mut command = tokio::process::Command::new("docker");
    if let Some(path) = registry_config {
        command.env("DOCKER_CONFIG", path);
        // The isolated config has no current context, so the CLI would dial
        // /var/run/docker.sock, which Colima on a Mac does not create.
        if let Some(host) = operator_docker_host() {
            command.env("DOCKER_HOST", host);
        }
    }
    source_command(command, args, capture, secrets, limit).await
}

const SOURCE_METADATA_BYTES: usize = 65536;
const SOURCE_LOG_LINES: usize = 400;
const SOURCE_LOG_FLUSH: std::time::Duration = std::time::Duration::from_millis(1500);

async fn source_command(
    mut command: tokio::process::Command,
    args: &[&str],
    capture: bool,
    secrets: &crate::redaction::Secrets,
    limit: std::time::Duration,
) -> Result<Vec<u8>, DockerError> {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;
    command
        .args(args)
        .env("DOCKER_BUILDKIT", "1")
        .env_remove("BUILDKIT_SYNTAX")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|_| source_refusal("Docker could not start"))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    if capture {
        let mut errors = Vec::new();
        let result = tokio::time::timeout(limit, async {
            let mut output = Vec::new();
            let (read, _) = tokio::join!(
                async {
                    match stdout {
                        Some(reader) => {
                            reader
                                .take(SOURCE_METADATA_BYTES as u64 + 1)
                                .read_to_end(&mut output)
                                .await
                        }
                        None => Ok(0),
                    }
                },
                drain_tail(stderr, &mut errors),
            );
            read.map_err(|_| source_refusal("Docker metadata could not be read"))?;
            if output.len() > SOURCE_METADATA_BYTES {
                return Err(source_refusal("Docker metadata exceeded the size limit"));
            }
            let status = child
                .wait()
                .await
                .map_err(|_| source_refusal("Docker did not finish"))?;
            Ok((status, output))
        })
        .await;
        let mut log = SourceLog::new(secrets);
        log.push(1, &errors, true);
        return match result {
            Err(_) => Err(log.refusal(&exceeded(limit))),
            Ok(Err(error)) => Err(error),
            Ok(Ok((status, _))) if !status.success() => Err(log.refusal("Docker command failed")),
            Ok(Ok((_, output))) => Ok(output),
        };
    }
    let (sender, mut chunks) = tokio::sync::mpsc::channel(64);
    if let Some(reader) = stdout {
        tokio::spawn(forward_chunks(reader, 0, sender.clone()));
    }
    if let Some(reader) = stderr {
        tokio::spawn(forward_chunks(reader, 1, sender));
    } else {
        drop(sender);
    }
    let mut log = SourceLog::new(secrets);
    let result = tokio::time::timeout(limit, async {
        let mut flush = tokio::time::interval(SOURCE_LOG_FLUSH);
        loop {
            tokio::select! {
                chunk = chunks.recv() => match chunk {
                    Some((stream, bytes)) => log.push(stream, &bytes, false),
                    None => break,
                },
                _ = flush.tick() => log.flush().await,
            }
        }
        child.wait().await
    })
    .await;
    log.push(0, &[], true);
    log.push(1, &[], true);
    log.flush().await;
    match result {
        Err(_) => Err(log.refusal(&exceeded(limit))),
        Ok(Err(_)) => Err(source_refusal("Docker did not finish")),
        Ok(Ok(status)) if !status.success() => Err(log.refusal("Docker command failed")),
        Ok(Ok(_)) => Ok(Vec::new()),
    }
}

fn exceeded(limit: std::time::Duration) -> String {
    format!(
        "Docker source build exceeded its {} limit",
        crate::settings::format_duration(limit)
    )
}

async fn drain_tail(reader: Option<impl tokio::io::AsyncRead + Unpin>, kept: &mut Vec<u8>) {
    use tokio::io::AsyncReadExt;
    let Some(mut reader) = reader else { return };
    let mut buffer = [0; 8192];
    while let Ok(read @ 1..) = reader.read(&mut buffer).await {
        kept.extend_from_slice(&buffer[..read]);
        if kept.len() > 2 * SOURCE_METADATA_BYTES {
            kept.drain(..kept.len() - SOURCE_METADATA_BYTES);
        }
    }
}

async fn forward_chunks(
    mut reader: impl tokio::io::AsyncRead + Unpin,
    stream: usize,
    chunks: tokio::sync::mpsc::Sender<(usize, Vec<u8>)>,
) {
    use tokio::io::AsyncReadExt;
    let mut buffer = vec![0; 8192];
    while let Ok(read @ 1..) = reader.read(&mut buffer).await {
        if chunks
            .send((stream, buffer[..read].to_vec()))
            .await
            .is_err()
        {
            break;
        }
    }
}

struct SourceLog {
    streams: [crate::redaction::LogLines; 2],
    tail: std::collections::VecDeque<String>,
    pending: std::collections::VecDeque<String>,
    omitted: usize,
}

impl SourceLog {
    fn new(secrets: &crate::redaction::Secrets) -> Self {
        Self {
            streams: [secrets.lines(), secrets.lines()],
            tail: Default::default(),
            pending: Default::default(),
            omitted: 0,
        }
    }

    fn push(&mut self, stream: usize, bytes: &[u8], end: bool) {
        for line in self.streams[stream].push(bytes, end) {
            if line.trim().is_empty() {
                continue;
            }
            self.tail.push_back(line.clone());
            if self.tail.len() > SOURCE_LOG_LINES {
                self.tail.pop_front();
            }
            self.pending.push_back(line);
            if self.pending.len() > SOURCE_LOG_LINES {
                self.pending.pop_front();
                self.omitted += 1;
            }
        }
    }

    async fn flush(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let mut text = String::new();
        if self.omitted > 0 {
            text = format!("… {} earlier lines omitted\n", self.omitted);
        }
        text.push_str(&Vec::from(std::mem::take(&mut self.pending)).join("\n"));
        self.omitted = 0;
        crate::audit::stage_output(&text).await;
    }

    fn refusal(&self, step: &str) -> DockerError {
        let cause = self
            .tail
            .iter()
            .rev()
            .find(|line| line.contains("ERROR") || line.trim_start().starts_with("error"))
            .or_else(|| self.tail.back());
        match cause {
            Some(cause) => source_refusal(format!("{step}: {}", cause.trim())),
            None => source_refusal(step),
        }
    }
}

async fn source_image_info(
    registry_config: Option<&Path>,
    image: &str,
    secrets: &crate::redaction::Secrets,
    limit: std::time::Duration,
) -> Result<serde_json::Value, DockerError> {
    let output = source_docker(registry_config, &["image", "inspect", "--format", "{\"onbuild\":{{json (index .Config \"OnBuild\")}},\"digests\":{{json .RepoDigests}},\"id\":{{json .Id}},\"user\":{{json (index .Config \"User\")}},\"shell\":{{json (index .Config \"Shell\")}}}", image], true, secrets, limit).await?;
    serde_json::from_slice(&output).map_err(|_| source_refusal("Docker image metadata is invalid"))
}

fn source_image_id(info: &serde_json::Value) -> Result<String, DockerError> {
    info.get("id")
        .and_then(serde_json::Value::as_str)
        .filter(|id| {
            id.len() == 71
                && id.starts_with("sha256:")
                && id[7..].bytes().all(|c| c.is_ascii_hexdigit())
        })
        .map(str::to_owned)
        .ok_or_else(|| source_refusal("Docker did not report an immutable image id"))
}

/// Runs a blocking call without holding up the async runtime. A `docker
/// compose up` can wait minutes for health checks, and those containers may
/// resolve names through the Platform's DNS, which runs on the same runtime:
/// on a one-CPU Host a blocked worker would stop the DNS they wait on.
fn off_the_executor<T>(call: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(call)
        }
        _ => call(),
    }
}

/// Runs `docker` with `args`, keeping the command and its output for the
/// stage that ran it (see `command_log`).
fn docker_output<I, S>(args: I) -> std::io::Result<std::process::Output>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    docker_command_output(std::process::Command::new("docker").args(args))
}

fn docker_command_output(
    command: &mut std::process::Command,
) -> std::io::Result<std::process::Output> {
    let output = off_the_executor(|| command.output())?;
    crate::command_log::record(
        &command
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>(),
        &output,
    );
    Ok(output)
}

async fn docker_output_async<I, S>(args: I) -> std::io::Result<std::process::Output>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let args: Vec<std::ffi::OsString> = args.into_iter().map(|a| a.as_ref().to_owned()).collect();
    let output = tokio::process::Command::new("docker")
        .args(&args)
        .output()
        .await?;
    crate::command_log::record(
        &args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>(),
        &output,
    );
    Ok(output)
}

fn docker(args: &[&str], step: String) -> Result<(), DockerError> {
    let output = docker_output(args).map_err(|e| DockerError::spawn(step.clone(), e))?;
    if !output.status.success() {
        return Err(DockerError::refused(step, &output));
    }
    Ok(())
}

/// One line of `docker stats --format '{{json .}}'`, taken apart. The values
/// arrive as strings with units, the way Docker prints them for people.
struct RawStats {
    name: String,
    cpu_percent: f64,
    memory_bytes: u64,
    memory_limit_bytes: u64,
    rx_bytes: u64,
    tx_bytes: u64,
}

fn parse_stats_line(line: &str) -> Option<RawStats> {
    #[derive(serde::Deserialize)]
    struct StatsLine {
        #[serde(rename = "Name", default)]
        name: String,
        #[serde(rename = "CPUPerc", default)]
        cpu_percent: String,
        #[serde(rename = "MemUsage", default)]
        mem_usage: String,
        #[serde(rename = "NetIO", default)]
        net_io: String,
    }
    let parsed: StatsLine = serde_json::from_str(line).ok()?;
    if parsed.name.is_empty() {
        return None;
    }
    let (memory, limit) = parsed.mem_usage.split_once(" / ")?;
    let (rx, tx) = parsed.net_io.split_once(" / ")?;
    Some(RawStats {
        name: parsed.name,
        cpu_percent: parsed
            .cpu_percent
            .trim_end_matches('%')
            .trim()
            .parse()
            .ok()?,
        memory_bytes: parse_size(memory)?,
        memory_limit_bytes: parse_size(limit)?,
        rx_bytes: parse_size(rx)?,
        tx_bytes: parse_size(tx)?,
    })
}

/// A size as `docker stats` prints it: `58.3MiB`, `1.2kB`, `648B`. The units
/// with an `i` are 1024-based (memory); the others are 1000-based (network).
/// A value that does not read is absent, not zero: zero is an answer about a
/// container, and unreadable is an answer about the output.
fn parse_size(text: &str) -> Option<u64> {
    let text = text.trim();
    let split = text.find(|c: char| !(c.is_ascii_digit() || c == '.'))?;
    let (number, unit) = text.split_at(split);
    let value: f64 = number.parse().ok()?;
    let base: f64 = if unit.contains('i') { 1024.0 } else { 1000.0 };
    let multiplier = match unit.trim_end_matches("iB").trim_end_matches('B') {
        "" => 1.0,
        "K" | "k" => base,
        "M" => base.powi(2),
        "G" => base.powi(3),
        "T" => base.powi(4),
        _ => return None,
    };
    Some((value * multiplier) as u64)
}

fn project_file(project: &ComposeProject) -> std::path::PathBuf {
    project.dir.join("compose.yml")
}

fn compose_args(project: &ComposeProject, file: &Path) -> Vec<String> {
    vec![
        "compose".into(),
        "--project-name".into(),
        project.name.clone(),
        "--project-directory".into(),
        project.dir.display().to_string(),
        "-f".into(),
        file.display().to_string(),
    ]
}

/// Writes the project and prepares bind sources without changing existing
/// files into directories. Docker never creates a missing source itself.
fn write_project(project: &ComposeProject) -> Result<(), DockerError> {
    let io = |what: &str, e: std::io::Error| {
        DockerError::Command(
            format!("failed to write the Application project: {what}"),
            Box::new(e),
        )
    };
    std::fs::create_dir_all(&project.dir).map_err(|e| io("create project directory", e))?;
    for mount in &project.bind_mounts {
        mount.prepare().map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => DockerError::Command(mount.missing(), Box::new(e)),
            _ => io("prepare bind source", e),
        })?;
    }
    let path = project_file(project);
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| io("open compose.yml", e))?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .map_err(|e| io("restrict compose.yml", e))?;
    file.write_all(project.yaml.as_bytes())
        .map_err(|e| io("write compose.yml", e))
}

fn compose(project: &ComposeProject, verb: &[&str], step: &str) -> Result<(), DockerError> {
    let file = project_file(project);
    let mut args = compose_args(project, &file);
    args.extend(verb.iter().map(|s| s.to_string()));

    let output = docker_output(&args).map_err(|e| DockerError::spawn(step, e))?;

    if !output.status.success() {
        return Err(DockerError::refused(step, &output));
    }
    Ok(())
}

/// Runs a command and hands its stdout and stderr back line by line, until
/// the reader goes away.
fn spawn_log_stream(program: &str, args: Vec<String>) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel::<String>(64);
    let program = program.to_string();

    tokio::task::spawn(async move {
        let mut child = match tokio::process::Command::new(&program)
            .args(&args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                let _ = tx.send(format!("failed to start log stream: {e}")).await;
                return;
            }
        };

        use tokio::io::AsyncBufReadExt;
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();

        let mut stdout_lines = tokio::io::BufReader::new(stdout).lines();
        let mut stderr_lines = tokio::io::BufReader::new(stderr).lines();
        let mut stdout_open = true;
        let mut stderr_open = true;

        while stdout_open || stderr_open {
            tokio::select! {
                _ = tx.closed() => break,
                result = stdout_lines.next_line(), if stdout_open => {
                    match result {
                        Ok(Some(line)) => {
                            if tx.send(line).await.is_err() {
                                break; // receiver dropped (client disconnected)
                            }
                        }
                        _ => stdout_open = false,
                    }
                }
                result = stderr_lines.next_line(), if stderr_open => {
                    match result {
                        Ok(Some(line)) => {
                            if tx.send(line).await.is_err() {
                                break;
                            }
                        }
                        _ => stderr_open = false,
                    }
                }
            }
        }

        let _ = child.kill().await;
    });

    rx
}

/// The stats of a running Application container, for a runtime with nothing
/// to measure: fixed values an aggregation can be asserted against.
fn fake_stats(container: &str, application: &str) -> ContainerStats {
    ContainerStats {
        container: container.into(),
        application: application.into(),
        cpu_percent: 1.25,
        memory_bytes: 32 * 1024 * 1024,
        memory_limit_bytes: 4 * 1024 * 1024 * 1024,
        rx_bytes: 1024,
        tx_bytes: 2048,
    }
}

pub type RecordedTerminal = (String, crate::terminal::Size, Option<String>);
pub type RecordedNetworkSync = (String, Vec<String>);

#[derive(Default)]
pub struct FakeImageLookupPause {
    paused: std::sync::atomic::AtomicBool,
    pub entered: tokio::sync::Notify,
    pub release: tokio::sync::Notify,
}

#[derive(Clone, Default)]
pub struct FakeDocker {
    pub instances: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, u64>>>,
    pub apps: std::sync::Arc<std::sync::Mutex<Vec<ApplicationContainer>>>,
    pub pulled: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    pub built: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
    /// When set, `pull_image` fails with this message — the everyday case of a
    /// typo in an image tag.
    pub pull_failure: Option<String>,
    /// When set, the runtime is not there to talk to: Docker is not installed
    /// on the Host, or its daemon is down.
    pub unreachable: Option<String>,
    /// Compose projects brought up, latest definition per name.
    pub projects: std::sync::Arc<std::sync::Mutex<Vec<ComposeProject>>>,
    /// Containers the Operator stopped, by name.
    pub stopped: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    /// Containers that exist but are not running, with their exit code — a
    /// service that fell over at startup.
    pub exited: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, i64>>>,
    pub restarting: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    /// When set, `compose_up` fails with this message.
    pub compose_failure: Option<String>,
    /// When set, `run_application` fails with this message — a Host that
    /// cannot start the container it was asked for.
    pub run_failure: Option<String>,
    pub terminals: std::sync::Arc<std::sync::Mutex<Vec<RecordedTerminal>>>,
    /// The id each image has on the Host, by reference.
    pub images: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, String>>>,
    pub image_lookup_pause: Option<std::sync::Arc<FakeImageLookupPause>>,
    pub compose_up_pause: Option<std::sync::Arc<FakeImageLookupPause>>,
    pub compose_restart_pause: Option<std::sync::Arc<FakeImageLookupPause>>,
    /// The id a pull would fetch, by reference: what the registry has now.
    pub registry: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, String>>>,
    /// Compose projects recreated, by name.
    pub recreated: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    pub gateways: std::collections::HashMap<String, std::net::IpAddr>,
    pub image_users: std::collections::HashMap<String, String>,
    pub network_syncs: std::sync::Arc<std::sync::Mutex<Vec<RecordedNetworkSync>>>,
    pub health: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, String>>>,
    /// The bytes each volume holds, by name.
    pub volumes: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, u64>>>,
    /// Compose projects taken down with their volumes, by name.
    pub volumes_removed: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    /// Image references removed.
    pub removed_images: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    pub source_build_args:
        std::sync::Arc<std::sync::Mutex<Vec<std::collections::BTreeMap<String, String>>>>,
    pub source_timeouts: std::sync::Arc<std::sync::Mutex<Vec<(&'static str, std::time::Duration)>>>,
}

impl FakeDocker {
    pub fn new() -> Self {
        FakeDocker {
            instances: Default::default(),
            apps: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            pulled: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            built: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            pull_failure: None,
            unreachable: None,
            projects: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            stopped: std::sync::Arc::new(std::sync::Mutex::new(Default::default())),
            restarting: std::sync::Arc::new(std::sync::Mutex::new(Default::default())),
            exited: std::sync::Arc::new(std::sync::Mutex::new(Default::default())),
            compose_failure: None,
            run_failure: None,
            terminals: Default::default(),
            images: Default::default(),
            image_lookup_pause: None,
            compose_up_pause: None,
            compose_restart_pause: None,
            registry: Default::default(),
            recreated: Default::default(),
            gateways: Default::default(),
            image_users: Default::default(),
            network_syncs: Default::default(),
            health: Default::default(),
            volumes: Default::default(),
            volumes_removed: Default::default(),
            removed_images: Default::default(),
            source_build_args: Default::default(),
            source_timeouts: Default::default(),
        }
    }

    pub fn failing_compose(message: &str) -> Self {
        FakeDocker {
            compose_failure: Some(message.to_string()),
            ..FakeDocker::new()
        }
    }

    pub fn failing_run(message: &str) -> Self {
        FakeDocker {
            run_failure: Some(message.to_string()),
            ..FakeDocker::new()
        }
    }

    pub fn project(&self, name: &str) -> Option<ComposeProject> {
        self.projects
            .lock()
            .unwrap()
            .iter()
            .find(|p| p.name == name)
            .cloned()
    }

    /// Makes a container look like it fell over, as a service with a bad
    /// command does.
    pub fn exit_container(&self, name: &str, code: i64) {
        self.exited.lock().unwrap().insert(name.to_string(), code);
    }

    fn known_container(&self, name: &str) -> bool {
        self.apps.lock().unwrap().iter().any(|a| a.name == name)
            || self
                .projects
                .lock()
                .unwrap()
                .iter()
                .any(|p| p.containers.iter().any(|(_, c)| c == name))
    }

    pub fn failing_pull(message: &str) -> Self {
        FakeDocker {
            pull_failure: Some(message.to_string()),
            ..FakeDocker::new()
        }
    }

    fn record_build(&self, path: &str, tag: &str) {
        self.built
            .lock()
            .unwrap()
            .push((path.to_string(), tag.to_string()));
    }

    pub fn deployed_apps(&self) -> Vec<String> {
        self.apps
            .lock()
            .unwrap()
            .iter()
            .map(|a| a.name.clone())
            .collect()
    }
}

#[async_trait]
impl DockerRuntime for FakeDocker {
    async fn build_source(&self, build: &SourceBuild) -> Result<String, DockerError> {
        self.source_build_args
            .lock()
            .unwrap()
            .push(build.build_args.clone());
        self.source_timeouts.lock().unwrap().extend([
            ("build", build.timeouts.build),
            ("image", build.timeouts.image),
        ]);
        self.build_image(&build.context.to_string_lossy(), &build.tag)
            .await?;
        Ok(fake_source_id(&build.tag))
    }
    async fn pin_source_image(
        &self,
        image: &str,
        _registry_config: Option<&Path>,
        _secrets: &crate::redaction::Secrets,
        limit: std::time::Duration,
    ) -> Result<String, DockerError> {
        self.source_timeouts.lock().unwrap().push(("pull", limit));
        self.pull_image(image).await?;
        Ok(fake_source_id(image))
    }
    async fn open_terminal(
        &self,
        container: &str,
        size: crate::terminal::Size,
        user: Option<&str>,
    ) -> Result<crate::terminal::Session, DockerError> {
        self.ping().await?;
        self.terminals
            .lock()
            .unwrap()
            .push((container.into(), size, user.map(str::to_owned)));
        Ok(crate::terminal::Session::fake())
    }

    async fn volume_sizes(&self) -> Result<std::collections::HashMap<String, u64>, DockerError> {
        self.ping().await?;
        Ok(self.volumes.lock().unwrap().clone())
    }

    async fn container_images(&self) -> Result<Vec<String>, DockerError> {
        self.ping().await?;
        Ok(self
            .apps
            .lock()
            .unwrap()
            .iter()
            .map(|app| app.image.clone())
            .collect())
    }

    async fn remove_image_repository(&self, repository: &str) -> Result<(), DockerError> {
        self.built
            .lock()
            .unwrap()
            .retain(|(_, tag)| !tag.starts_with(&format!("{repository}:")));
        Ok(())
    }

    async fn ping(&self) -> Result<(), DockerError> {
        match &self.unreachable {
            Some(reason) => Err(DockerError::Unavailable(reason.clone())),
            None => Ok(()),
        }
    }

    async fn container_running(&self, name: &str) -> Result<bool, DockerError> {
        Ok(self.apps.lock().unwrap().iter().any(|a| a.name == name))
    }

    async fn application_containers(&self, id: &str) -> Result<Vec<String>, DockerError> {
        self.ping().await?;
        let mut names: Vec<String> = self
            .apps
            .lock()
            .unwrap()
            .iter()
            .filter(|app| {
                app.labels
                    .iter()
                    .any(|(key, value)| key == "sf.app.id" && value == id)
            })
            .map(|app| app.name.clone())
            .collect();
        if let Some(project) = self.project(&crate::apps::container_name_for(id)) {
            names.extend(project.containers.iter().map(|(_, name)| name.clone()));
        }
        names.sort();
        if names.is_empty() {
            names.push(crate::apps::container_name_for(id));
        }
        Ok(names)
    }

    async fn restart_count(&self, name: &str) -> Result<Option<u32>, DockerError> {
        let running = self.apps.lock().unwrap().iter().any(|a| a.name == name);
        Ok(running.then_some(0))
    }

    async fn network_gateway(
        &self,
        network: AppNetwork<'_>,
    ) -> Result<std::net::IpAddr, DockerError> {
        Ok(self
            .gateways
            .get(&network.name())
            .copied()
            .unwrap_or([172, 18, 0, 1].into()))
    }

    async fn image_nonroot(&self, image: &str, _pull_missing: bool) -> Result<bool, DockerError> {
        Ok(self
            .image_users
            .get(image)
            .is_some_and(|user| nonroot_user(user)))
    }

    async fn ensure_network(&self, _name: &str) -> Result<(), DockerError> {
        Ok(())
    }

    async fn ensure_private_network(&self, _name: &str) -> Result<(), DockerError> {
        Ok(())
    }

    async fn sync_private_networks(
        &self,
        container: &str,
        networks: &[String],
    ) -> Result<(), DockerError> {
        self.network_syncs
            .lock()
            .unwrap()
            .push((container.into(), networks.to_vec()));
        if let Some(application) = self
            .apps
            .lock()
            .unwrap()
            .iter_mut()
            .find(|application| application.name == container)
        {
            application.additional_networks = networks.to_vec();
        }
        Ok(())
    }

    async fn remove_network_if_exists(&self, _name: &str) -> Result<bool, DockerError> {
        Ok(false)
    }

    async fn pull_image(&self, image: &str) -> Result<(), DockerError> {
        if let Some(message) = &self.pull_failure {
            return Err(DockerError::Command(
                format!("failed to pull image '{image}'"),
                Box::new(DockerRefusal::parse(message).expect("a pull failure says something")),
            ));
        }
        self.pulled.lock().unwrap().push(image.to_string());
        let id = self
            .registry
            .lock()
            .unwrap()
            .get(image)
            .cloned()
            .unwrap_or_else(|| fake_source_id(image));
        self.images.lock().unwrap().insert(image.to_string(), id);
        Ok(())
    }

    async fn image_id(&self, image: &str) -> Result<Option<String>, DockerError> {
        if let Some(pause) = &self.image_lookup_pause
            && !pause
                .paused
                .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            pause.entered.notify_one();
            pause.release.notified().await;
        }
        Ok(self.images.lock().unwrap().get(image).cloned())
    }

    async fn build_image(&self, path: &str, tag: &str) -> Result<(), DockerError> {
        self.record_build(path, tag);
        let id = fake_source_id(tag);
        let mut images = self.images.lock().unwrap();
        images.insert(tag.to_string(), id.clone());
        images.insert(id.clone(), id);
        Ok(())
    }

    async fn build_image_with_logs(
        &self,
        path: &str,
        tag: &str,
        _logs: mpsc::Sender<String>,
    ) -> Result<(), DockerError> {
        self.record_build(path, tag);
        Ok(())
    }

    async fn run_application(&self, config: ApplicationContainer) -> Result<(), DockerError> {
        self.remove_container(&config.name).await?;
        if let Some(message) = &self.run_failure {
            return Err(DockerError::Unavailable(message.clone()));
        }
        // Mirror the production contract: an Application publishes its Web
        // Target for the proxy on the Host and nothing on the LAN.
        if let Some(port) = config
            .ports
            .iter()
            .find(|port| !port.starts_with("127.0.0.1:"))
        {
            return Err(DockerError::Unavailable(format!(
                "Application containers may only publish on loopback, not '{port}'"
            )));
        }
        *self
            .instances
            .lock()
            .unwrap()
            .entry(config.name.clone())
            .or_default() += 1;
        self.apps.lock().unwrap().push(config);
        Ok(())
    }

    async fn remove_container(&self, name: &str) -> Result<(), DockerError> {
        self.apps.lock().unwrap().retain(|a| a.name != name);
        Ok(())
    }

    async fn stream_logs(
        &self,
        container_name: &str,
    ) -> Result<mpsc::Receiver<String>, DockerError> {
        let (tx, rx) = mpsc::channel::<String>(8);
        let _ = tx.try_send(format!("[fake] log line 1 from {container_name}"));
        let _ = tx.try_send("[fake] log line 2".into());
        let _ = tx.try_send("[fake] log line 3".into());
        Ok(rx)
    }

    async fn container_state(&self, name: &str) -> Result<Option<ContainerState>, DockerError> {
        let instance = self
            .instances
            .lock()
            .unwrap()
            .get(name)
            .copied()
            .unwrap_or_default();
        let id = format!("{name}-{instance}");
        if self.restarting.lock().unwrap().contains(name) {
            return Ok(Some(ContainerState {
                id,
                started_at: instance.to_string(),
                status: "restarting".into(),
                exit_code: 1,
                restarts: 3,
                health: None,
            }));
        }
        if !self.known_container(name) {
            return Ok(None);
        }
        if let Some(code) = self.exited.lock().unwrap().get(name) {
            return Ok(Some(ContainerState {
                id,
                started_at: instance.to_string(),
                status: "exited".into(),
                exit_code: *code,
                restarts: 3,
                health: self.health.lock().unwrap().get(name).cloned(),
            }));
        }
        let stopped = self.stopped.lock().unwrap().contains(name);
        Ok(Some(ContainerState {
            id,
            started_at: instance.to_string(),
            status: if stopped {
                "exited".into()
            } else {
                "running".into()
            },
            exit_code: 0,
            restarts: 0,
            health: self.health.lock().unwrap().get(name).cloned(),
        }))
    }

    async fn container_image_id(&self, name: &str) -> Result<String, DockerError> {
        let single = self
            .apps
            .lock()
            .unwrap()
            .iter()
            .find(|app| app.name == name)
            .map(|app| app.image.clone());
        let image = single
            .or_else(|| {
                self.projects.lock().unwrap().iter().find_map(|project| {
                    let (service, _) = project
                        .containers
                        .iter()
                        .find(|(_, container)| container == name)?;
                    let yaml: serde_yaml::Value = serde_yaml::from_str(&project.yaml).ok()?;
                    yaml["services"][service]["image"]
                        .as_str()
                        .map(str::to_owned)
                })
            })
            .ok_or_else(|| DockerError::Unavailable("container image is missing".into()))?;
        let mut images = self.images.lock().unwrap();
        let id = images.get(&image).cloned().unwrap_or_else(|| {
            if crate::deployments::immutable_image(&image) {
                image.clone()
            } else {
                fake_source_id(&image)
            }
        });
        let id = if crate::deployments::immutable_image(&id) {
            id
        } else {
            fake_source_id(&id)
        };
        images.insert(id.clone(), id.clone());
        Ok(id)
    }

    async fn container_stats(&self) -> Result<Vec<ContainerStats>, DockerError> {
        let stopped = self.stopped.lock().unwrap();
        let mut stats = Vec::new();
        for container in self.apps.lock().unwrap().iter() {
            if stopped.contains(&container.name) {
                continue;
            }
            if let Some((_, application)) =
                container.labels.iter().find(|(key, _)| key == "sf.app.id")
            {
                stats.push(fake_stats(&container.name, application));
            }
        }
        for project in self.projects.lock().unwrap().iter() {
            // The project name is the container prefix: `sf-app-<id>`.
            let Some(application) = project.name.strip_prefix(crate::apps::APP_PREFIX) else {
                continue;
            };
            for (_, container) in &project.containers {
                if !stopped.contains(container) {
                    stats.push(fake_stats(container, application));
                }
            }
        }
        Ok(stats)
    }

    async fn start_container(&self, name: &str) -> Result<(), DockerError> {
        self.stopped.lock().unwrap().remove(name);
        Ok(())
    }

    async fn stop_container(&self, name: &str) -> Result<(), DockerError> {
        self.stopped.lock().unwrap().insert(name.to_string());
        Ok(())
    }

    async fn restart_container(&self, name: &str) -> Result<(), DockerError> {
        self.stopped.lock().unwrap().remove(name);
        Ok(())
    }

    async fn compose_up(&self, project: &ComposeProject) -> Result<(), DockerError> {
        if let Some(pause) = &self.compose_up_pause
            && !pause
                .paused
                .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            pause.entered.notify_one();
            pause.release.notified().await;
        }
        if let Some(message) = &self.compose_failure {
            return Err(DockerError::Command(
                "failed to bring the Application up".into(),
                Box::new(DockerRefusal::parse(message).expect("a compose failure says something")),
            ));
        }
        let mut projects = self.projects.lock().unwrap();
        let previous = projects
            .iter()
            .find(|p| p.name == project.name)
            .and_then(|p| serde_yaml::from_str::<serde_yaml::Value>(&p.yaml).ok());
        let next = serde_yaml::from_str::<serde_yaml::Value>(&project.yaml).ok();
        projects.retain(|p| p.name != project.name);
        projects.push(project.clone());
        let mut instances = self.instances.lock().unwrap();
        let mut stopped = self.stopped.lock().unwrap();
        for (service, name) in &project.containers {
            let unchanged = !stopped.contains(name)
                && matches!(
                    (&previous, &next),
                    (Some(old), Some(new))
                        if old["services"][service] == new["services"][service]
                            && !old["services"][service].is_null()
                );
            if !unchanged {
                *instances.entry(name.clone()).or_default() += 1;
            }
            stopped.remove(name);
        }
        Ok(())
    }

    async fn compose_up_pinned(&self, project: &ComposeProject) -> Result<(), DockerError> {
        self.compose_up(project).await
    }

    async fn compose_start(&self, project: &ComposeProject) -> Result<(), DockerError> {
        let mut stopped = self.stopped.lock().unwrap();
        for (_, container) in &project.containers {
            stopped.remove(container);
        }
        Ok(())
    }

    async fn compose_stop(&self, project: &ComposeProject) -> Result<(), DockerError> {
        let mut stopped = self.stopped.lock().unwrap();
        for (_, container) in &project.containers {
            stopped.insert(container.clone());
        }
        Ok(())
    }

    async fn compose_restart(&self, project: &ComposeProject) -> Result<(), DockerError> {
        if let Some(pause) = &self.compose_restart_pause
            && !pause
                .paused
                .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            pause.entered.notify_one();
            pause.release.notified().await;
        }
        self.compose_start(project).await
    }

    async fn compose_recreate(&self, project: &ComposeProject) -> Result<(), DockerError> {
        self.recreated.lock().unwrap().push(project.name.clone());
        if let Some(message) = &self.compose_failure {
            return Err(DockerError::Command(
                "failed to recreate the Application".into(),
                Box::new(DockerRefusal::parse(message).expect("a compose failure says something")),
            ));
        }
        {
            let mut projects = self.projects.lock().unwrap();
            projects.retain(|p| p.name != project.name);
            projects.push(project.clone());
            let mut instances = self.instances.lock().unwrap();
            for (_, name) in &project.containers {
                *instances.entry(name.clone()).or_default() += 1;
            }
        }
        self.compose_start(project).await
    }

    async fn compose_down(&self, project: &ComposeProject) -> Result<(), DockerError> {
        self.projects
            .lock()
            .unwrap()
            .retain(|p| p.name != project.name);
        Ok(())
    }

    async fn compose_down_with_volumes(&self, project: &ComposeProject) -> Result<(), DockerError> {
        self.volumes_removed
            .lock()
            .unwrap()
            .push(project.name.clone());
        self.compose_down(project).await
    }

    async fn remove_image(&self, reference: &str) -> Result<bool, DockerError> {
        self.removed_images
            .lock()
            .unwrap()
            .push(reference.to_string());
        Ok(self.images.lock().unwrap().remove(reference).is_some())
    }

    async fn image_references(&self) -> Result<Vec<(String, String, u64)>, DockerError> {
        let mut references: Vec<(String, String, u64)> = self
            .images
            .lock()
            .unwrap()
            .iter()
            .map(|(reference, id)| (reference.clone(), id.clone(), 1))
            .collect();
        references.sort();
        Ok(references)
    }

    async fn remove_volume(&self, name: &str) -> Result<bool, DockerError> {
        Ok(self.volumes.lock().unwrap().remove(name).is_some())
    }

    async fn container_names(&self) -> Result<Vec<String>, DockerError> {
        let mut names: Vec<String> = self
            .apps
            .lock()
            .unwrap()
            .iter()
            .map(|app| app.name.clone())
            .collect();
        for project in self.projects.lock().unwrap().iter() {
            names.extend(project.containers.iter().map(|(_, name)| name.clone()));
        }
        Ok(names)
    }

    async fn stream_compose_logs(
        &self,
        project: &ComposeProject,
    ) -> Result<mpsc::Receiver<String>, DockerError> {
        let (tx, rx) = mpsc::channel::<String>(8);
        for (service, _) in &project.containers {
            let _ = tx.try_send(format!("{service}  | [fake] log line 1"));
        }
        Ok(rx)
    }
}

#[async_trait]
impl<T> DockerRuntime for std::sync::Arc<T>
where
    T: DockerRuntime + ?Sized,
{
    async fn build_source(&self, build: &SourceBuild) -> Result<String, DockerError> {
        (**self).build_source(build).await
    }
    async fn pin_source_image(
        &self,
        image: &str,
        registry_config: Option<&Path>,
        secrets: &crate::redaction::Secrets,
        limit: std::time::Duration,
    ) -> Result<String, DockerError> {
        (**self)
            .pin_source_image(image, registry_config, secrets, limit)
            .await
    }
    async fn open_terminal(
        &self,
        container: &str,
        size: crate::terminal::Size,
        user: Option<&str>,
    ) -> Result<crate::terminal::Session, DockerError> {
        (**self).open_terminal(container, size, user).await
    }

    async fn volume_sizes(&self) -> Result<std::collections::HashMap<String, u64>, DockerError> {
        (**self).volume_sizes().await
    }

    async fn postgres(
        &self,
        request: &crate::postgres::runtime::Request,
    ) -> Result<String, DockerError> {
        (**self).postgres(request).await
    }

    async fn container_images(&self) -> Result<Vec<String>, DockerError> {
        (**self).container_images().await
    }

    async fn container_processes(
        &self,
        name: &str,
    ) -> Result<Vec<crate::processes::Process>, DockerError> {
        (**self).container_processes(name).await
    }

    async fn remove_image_repository(&self, repository: &str) -> Result<(), DockerError> {
        (**self).remove_image_repository(repository).await
    }

    async fn ping(&self) -> Result<(), DockerError> {
        (**self).ping().await
    }

    async fn container_running(&self, name: &str) -> Result<bool, DockerError> {
        (**self).container_running(name).await
    }

    async fn application_containers(&self, id: &str) -> Result<Vec<String>, DockerError> {
        (**self).application_containers(id).await
    }

    async fn restart_count(&self, name: &str) -> Result<Option<u32>, DockerError> {
        (**self).restart_count(name).await
    }

    async fn network_gateway(
        &self,
        network: AppNetwork<'_>,
    ) -> Result<std::net::IpAddr, DockerError> {
        (**self).network_gateway(network).await
    }

    async fn image_nonroot(&self, image: &str, pull_missing: bool) -> Result<bool, DockerError> {
        (**self).image_nonroot(image, pull_missing).await
    }

    async fn ensure_network(&self, name: &str) -> Result<(), DockerError> {
        (**self).ensure_network(name).await
    }

    async fn ensure_private_network(&self, name: &str) -> Result<(), DockerError> {
        (**self).ensure_private_network(name).await
    }

    async fn sync_private_networks(
        &self,
        container: &str,
        networks: &[String],
    ) -> Result<(), DockerError> {
        (**self).sync_private_networks(container, networks).await
    }

    async fn remove_network_if_exists(&self, name: &str) -> Result<bool, DockerError> {
        (**self).remove_network_if_exists(name).await
    }

    async fn pull_image(&self, image: &str) -> Result<(), DockerError> {
        (**self).pull_image(image).await
    }

    async fn image_id(&self, image: &str) -> Result<Option<String>, DockerError> {
        (**self).image_id(image).await
    }

    async fn build_image(&self, path: &str, tag: &str) -> Result<(), DockerError> {
        (**self).build_image(path, tag).await
    }

    async fn build_image_with_logs(
        &self,
        path: &str,
        tag: &str,
        logs: mpsc::Sender<String>,
    ) -> Result<(), DockerError> {
        (**self).build_image_with_logs(path, tag, logs).await
    }

    async fn run_application(&self, config: ApplicationContainer) -> Result<(), DockerError> {
        (**self).run_application(config).await
    }

    async fn remove_container(&self, name: &str) -> Result<(), DockerError> {
        (**self).remove_container(name).await
    }

    async fn stream_logs(
        &self,
        container_name: &str,
    ) -> Result<mpsc::Receiver<String>, DockerError> {
        (**self).stream_logs(container_name).await
    }

    async fn container_state(&self, name: &str) -> Result<Option<ContainerState>, DockerError> {
        (**self).container_state(name).await
    }

    async fn container_image_id(&self, name: &str) -> Result<String, DockerError> {
        (**self).container_image_id(name).await
    }

    async fn container_stats(&self) -> Result<Vec<ContainerStats>, DockerError> {
        (**self).container_stats().await
    }

    async fn start_container(&self, name: &str) -> Result<(), DockerError> {
        (**self).start_container(name).await
    }

    async fn stop_container(&self, name: &str) -> Result<(), DockerError> {
        (**self).stop_container(name).await
    }

    async fn restart_container(&self, name: &str) -> Result<(), DockerError> {
        (**self).restart_container(name).await
    }

    async fn compose_up(&self, project: &ComposeProject) -> Result<(), DockerError> {
        (**self).compose_up(project).await
    }

    async fn compose_up_pinned(&self, project: &ComposeProject) -> Result<(), DockerError> {
        (**self).compose_up_pinned(project).await
    }

    async fn compose_start(&self, project: &ComposeProject) -> Result<(), DockerError> {
        (**self).compose_start(project).await
    }

    async fn compose_stop(&self, project: &ComposeProject) -> Result<(), DockerError> {
        (**self).compose_stop(project).await
    }

    async fn compose_restart(&self, project: &ComposeProject) -> Result<(), DockerError> {
        (**self).compose_restart(project).await
    }

    async fn compose_recreate(&self, project: &ComposeProject) -> Result<(), DockerError> {
        (**self).compose_recreate(project).await
    }

    async fn compose_down(&self, project: &ComposeProject) -> Result<(), DockerError> {
        (**self).compose_down(project).await
    }
    async fn compose_down_with_volumes(&self, project: &ComposeProject) -> Result<(), DockerError> {
        (**self).compose_down_with_volumes(project).await
    }
    async fn remove_image(&self, reference: &str) -> Result<bool, DockerError> {
        (**self).remove_image(reference).await
    }
    async fn image_references(&self) -> Result<Vec<(String, String, u64)>, DockerError> {
        (**self).image_references().await
    }
    async fn remove_volume(&self, name: &str) -> Result<bool, DockerError> {
        (**self).remove_volume(name).await
    }
    async fn container_names(&self) -> Result<Vec<String>, DockerError> {
        (**self).container_names().await
    }

    async fn stream_compose_logs(
        &self,
        project: &ComposeProject,
    ) -> Result<mpsc::Receiver<String>, DockerError> {
        (**self).stream_compose_logs(project).await
    }
}

/// Reads `docker system df -v --format '{{json .Volumes}}'`. A volume whose
/// size Docker did not report, such as `N/A`, is left out.
fn parse_volume_sizes(json: &str) -> std::collections::HashMap<String, u64> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Volume {
        name: String,
        size: String,
    }
    serde_json::from_str::<Vec<Volume>>(json.trim())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|volume| Some((volume.name, decimal_size(&volume.size)?)))
        .collect()
}

/// `125.6MB` as bytes. Docker prints sizes in powers of 1000.
fn decimal_size(text: &str) -> Option<u64> {
    let text = text.trim();
    let unit_at = text.find(|c: char| c.is_ascii_alphabetic())?;
    let (number, unit) = text.split_at(unit_at);
    let number: f64 = number.trim().parse().ok()?;
    let scale = match unit {
        "B" => 1e0,
        "kB" | "KB" => 1e3,
        "MB" => 1e6,
        "GB" => 1e9,
        "TB" => 1e12,
        "PB" => 1e15,
        _ => return None,
    };
    Some((number * scale).round() as u64)
}

#[cfg(test)]
mod tests {

    #[derive(Default)]
    struct Recorded(std::sync::Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl crate::audit::Stages for Recorded {
        async fn stage(
            &self,
            _id: &str,
            _label: &str,
            _outcome: Option<Result<&str, &crate::error::ErrorReport>>,
        ) {
        }
        async fn log(&self, _id: &str, log: &str) {
            self.0.lock().unwrap().push(log.into());
        }
    }

    async fn fake_docker(
        script: &str,
        secrets: &crate::redaction::Secrets,
        limit: std::time::Duration,
    ) -> (Result<Vec<u8>, super::DockerError>, String) {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("sf-fake-docker-{}", rand::random::<u64>()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("docker");
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let recorded = std::sync::Arc::new(Recorded::default());
        let stages: std::sync::Arc<dyn crate::audit::Stages> = recorded.clone();
        let result = crate::audit::STAGES
            .scope(
                stages,
                crate::audit::staged("build", "Build image", "Image built.", async {
                    super::source_command(
                        tokio::process::Command::new(&path),
                        &["build"],
                        false,
                        secrets,
                        limit,
                    )
                    .await
                }),
            )
            .await;
        std::fs::remove_dir_all(dir).unwrap();
        let log = recorded.0.lock().unwrap().join("\n");
        (result, log)
    }

    fn cause(error: &super::DockerError) -> String {
        crate::error::ErrorReport::new(error).caused_by.join("\n")
    }

    #[tokio::test]
    async fn build_output_reaches_the_stage_without_secrets_split_across_reads() {
        let mut secrets = crate::redaction::Secrets::default();
        secrets.add_secret("hunter2-build-secret");
        secrets.add_credential("git", "ghp_repo_token");
        let (result, log) = fake_docker(
            "printf '#1 hunter2-'; sleep 0.2; printf 'build-secret ok\\n'\n\
             { printf '\\033[31m#2 ghp_repo\\033[0m'; sleep 0.2; printf '_token\\r\\n'; } >&2\n\
             printf '#3 https://u:p4ss@example.com/x\\n' >&2",
            &secrets,
            std::time::Duration::from_secs(30),
        )
        .await;
        result.unwrap();
        assert!(log.contains("#1 [redacted] ok"), "{log}");
        assert!(log.contains("#2 [redacted]"), "{log}");
        assert!(log.contains("#3 https://[redacted]@example.com/x"), "{log}");
        for secret in ["hunter2", "ghp_repo", "p4ss", "\x1b"] {
            assert!(!log.contains(secret), "{log}");
        }
    }

    #[tokio::test]
    async fn a_large_build_keeps_its_tail_and_a_failure_names_the_real_error() {
        let mut secrets = crate::redaction::Secrets::default();
        secrets.add_secret("hunter2-build-secret");
        let (result, log) = fake_docker(
            "i=0; while [ $i -lt 30000 ]; do echo \"#5 line $i of a long build output\"; i=$((i+1)); done >&2\n\
             echo '#6 [3/4] COPY .git .git' >&2\n\
             echo 'ERROR: failed to solve: \"/.git\": not found hunter2-build-secret' >&2\n\
             echo '  1 | FROM alpine' >&2\n\
             exit 1",
            &secrets,
            std::time::Duration::from_secs(60),
        )
        .await;
        let cause = cause(&result.unwrap_err());
        assert_eq!(
            cause,
            "Docker command failed: ERROR: failed to solve: \"/.git\": not found [redacted]"
        );
        assert!(log.contains("#5 line 29999 of a long build output"));
        assert!(log.contains("earlier lines omitted"));
        assert!(!log.contains("hunter2"));
        assert!(log.lines().count() < 30000);
    }

    #[tokio::test]
    async fn a_build_past_its_limit_stops_and_keeps_what_it_printed() {
        let (result, log) = fake_docker(
            "echo '#1 started' >&2; sleep 30",
            &crate::redaction::Secrets::default(),
            std::time::Duration::from_secs(1),
        )
        .await;
        assert_eq!(
            cause(&result.unwrap_err()),
            "Docker source build exceeded its 1s limit: #1 started"
        );
        assert!(log.contains("#1 started"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_blocking_docker_call_leaves_the_runtime_running() {
        // DNS answers on the same runtime a `compose up` blocks in.
        let answered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let other = answered.clone();
        let task =
            tokio::spawn(async move { other.store(true, std::sync::atomic::Ordering::SeqCst) });
        super::off_the_executor(|| std::thread::sleep(std::time::Duration::from_millis(300)));
        assert!(
            answered.load(std::sync::atomic::Ordering::SeqCst),
            "another task ran during the blocking call"
        );
        task.await.unwrap();
    }

    use super::*;
    use crate::error::ErrorReport;

    /// A missing bind source names itself, where the Platform looked and what
    /// to do (#236), unless a Variable wrote it.
    #[test]
    fn a_missing_bind_source_says_which_where_and_how_to_fix_it() {
        use crate::compose_app::{ComposeDefinition, Resolution};
        use crate::store::VariableDelivery;
        let dir = std::env::temp_dir().join(format!("sf-missing-{}", rand::random::<u64>()));
        let failure = |source: &str, variables: &[(String, String)]| {
            let yaml = format!(
                "services:\n  web:\n    image: nginx\n    environment:\n      - APP_USER\n    volumes:\n      - type: bind\n        source: {source}\n        target: /certs/ca.pem\n        bind:\n          create_host_path: false\n"
            );
            let project = ComposeDefinition::parse_with(&yaml, variables, Resolution::Run)
                .unwrap()
                .render(
                    "app",
                    &dir,
                    &[],
                    variables,
                    VariableDelivery::Referenced,
                    None,
                );
            ErrorReport::new(&write_project(&project).unwrap_err())
        };

        // A Variable that only feeds `environment` leaves the source named.
        let unrelated = [("APP_USER".to_string(), "lan".to_string())];
        let report = failure("./lan-ca.pem", &unrelated);
        let host = dir.join("data/lan-ca.pem");
        assert_eq!(
            report.error,
            format!(
                "bind source './lan-ca.pem' does not exist on the Host at '{}'. \
                 Create it at that path, then deploy again.",
                host.display()
            )
        );

        let secret = [("CERT".to_string(), "s3cr3t-name".to_string())];
        let report = failure("./${CERT}.pem", &secret);
        assert!(!report.to_string().contains("s3cr3t-name"), "{report}");
        assert!(report.error.contains("comes from a Variable"), "{report}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two deploys may create the same network at once (#217); the one that
    /// loses sees this answer and treats the network as there.
    #[test]
    fn a_taken_network_name_reads_as_already_existing() {
        use std::os::unix::process::ExitStatusExt;
        let output = |stderr: &str| std::process::Output {
            status: std::process::ExitStatus::from_raw(256),
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
        };
        assert!(already_exists(&output(
            "Error response from daemon: network with name sf-app-q2mx7sxc7d9i already exists"
        )));
        assert!(!already_exists(&output(
            "Cannot connect to the Docker daemon"
        )));
    }

    /// A Git build runs with an isolated DOCKER_CONFIG for its credentials.
    /// On a Mac buildx lives in ~/.docker/cli-plugins, so the isolated config
    /// must point there or BuildKit refuses to build (#207).
    #[test]
    fn an_isolated_config_keeps_the_operators_plugins() {
        let config = with_plugin_dirs(
            serde_json::json!({"registry.example": {"auth": "x"}}),
            vec!["/Users/op/.docker/cli-plugins".into()],
        );
        assert_eq!(config["auths"]["registry.example"]["auth"], "x");
        assert_eq!(
            config["cliPluginsExtraDirs"],
            serde_json::json!(["/Users/op/.docker/cli-plugins"])
        );
        assert!(
            with_plugin_dirs(serde_json::json!({}), Vec::new())
                .get("cliPluginsExtraDirs")
                .is_none()
        );
    }

    #[test]
    fn volume_sizes_read_dockers_decimal_units_and_skip_what_it_did_not_measure() {
        let sizes = parse_volume_sizes(
            r#"[{"Name":"sf-app-a_data","Size":"125.6MB","Links":"1"},{"Name":"empty","Size":"0B"},{"Name":"small","Size":"4.096kB"},{"Name":"unknown","Size":"N/A"}]
"#,
        );
        assert_eq!(sizes.get("sf-app-a_data"), Some(&125_600_000));
        assert_eq!(sizes.get("empty"), Some(&0));
        assert_eq!(sizes.get("small"), Some(&4_096));
        assert!(!sizes.contains_key("unknown"));
        assert!(parse_volume_sizes("not json").is_empty());
    }

    /// Builds the error a refused `docker pull` produces, from real stderr.
    fn refused_pull(stderr: &str) -> DockerError {
        DockerError::Command(
            "failed to pull image 'b'".into(),
            Box::new(DockerRefusal::parse(stderr).unwrap()),
        )
    }

    #[test]
    fn a_refused_command_keeps_our_step_apart_from_dockers_answer() {
        let err = refused_pull(
            "Error response from daemon: pull access denied for b, \
             repository does not exist or may require 'docker login': \
             denied: requested access to the resource is denied",
        );

        let report = ErrorReport::new(&err);

        assert_eq!(report.error, "failed to pull image 'b'");
        assert_eq!(
            report.caused_by,
            [
                "Error response from daemon",
                "pull access denied for b, repository does not exist or may require 'docker login'",
                "denied",
                "requested access to the resource is denied",
            ]
        );
    }

    /// The reason the separator is a colon *and a space*: an image tag is not
    /// a layer, and neither is a port.
    #[test]
    fn a_tag_survives_being_taken_apart() {
        let err = refused_pull(
            "Error response from daemon: manifest for nginx:1.2.3 not found: manifest unknown",
        );

        let report = ErrorReport::new(&err);

        assert_eq!(
            report.caused_by,
            [
                "Error response from daemon",
                "manifest for nginx:1.2.3 not found",
                "manifest unknown",
            ]
        );
    }

    /// A failed build writes its log to stderr. That is output, not a wrapped
    /// error, and chopping it on every colon would be nonsense.
    #[test]
    fn output_spanning_lines_is_left_alone() {
        let log = "Step 1/3 : FROM alpine\n ---> aded1e1a5b37\nStep 2/3 : RUN false";

        let report = ErrorReport::new(&refused_pull(log));

        assert_eq!(report.caused_by, [log]);
    }

    #[test]
    fn a_command_that_never_ran_blames_the_io_error() {
        let err = DockerError::spawn(
            "failed to pull image 'b'",
            std::io::Error::from(std::io::ErrorKind::NotFound),
        );

        let report = ErrorReport::new(&err);

        assert_eq!(report.error, "failed to pull image 'b'");
        assert_eq!(report.caused_by.len(), 1);
    }

    #[test]
    fn sizes_read_the_way_docker_prints_them() {
        // Memory is 1024-based with the `i`, network is 1000-based without.
        assert_eq!(parse_size("58.3MiB"), Some(61_131_980));
        assert_eq!(parse_size("3.842GiB"), Some(4_125_316_087));
        assert_eq!(parse_size("1.2kB"), Some(1_200));
        assert_eq!(parse_size("648B"), Some(648));
        assert_eq!(parse_size("0B"), Some(0));
        // A value that does not read is absent, not zero.
        assert_eq!(parse_size("--"), None);
        assert_eq!(parse_size(""), None);
    }

    #[test]
    fn a_stats_line_comes_apart_into_numbers() {
        let line = r#"{"BlockIO":"0B / 0B","CPUPerc":"0.07%","Container":"x","ID":"x","MemPec":"1.42%","MemUsage":"58.3MiB / 3.842GiB","Name":"sf-app-k3n8qz4v2x1p-web-1","NetIO":"1.2kB / 648B","PIDs":"5"}"#;
        let raw = parse_stats_line(line).unwrap();
        assert_eq!(raw.name, "sf-app-k3n8qz4v2x1p-web-1");
        assert_eq!(raw.cpu_percent, 0.07);
        assert_eq!(raw.memory_bytes, 61_131_980);
        assert_eq!(raw.memory_limit_bytes, 4_125_316_087);
        assert_eq!(raw.rx_bytes, 1_200);
        assert_eq!(raw.tx_bytes, 648);

        // Not JSON, or JSON without a name: nothing to read.
        assert!(parse_stats_line("not json").is_none());
        assert!(parse_stats_line(r#"{"CPUPerc":"1%"}"#).is_none());
    }

    #[tokio::test]
    async fn inspecting_missing_pinned_or_immutable_images_never_pulls() {
        use std::os::unix::process::ExitStatusExt;
        let docker = FakeDocker::new();
        let id = fake_source_id("app");
        for (image, pull_missing) in [("app:stable", false), (id.as_str(), true)] {
            let nonroot = inspect_image_user(&docker, image, pull_missing, || {
                Ok(std::process::Output {
                    status: std::process::ExitStatus::from_raw(1 << 8),
                    stdout: vec![],
                    stderr: b"No such image".to_vec(),
                })
            })
            .await
            .unwrap();
            assert!(!nonroot);
        }
        assert!(docker.pulled.lock().unwrap().is_empty());
    }

    #[test]
    fn only_explicit_nonroot_users_get_the_container_defaults() {
        for user in ["", "root", "0", "00", "root:users", "0:1000", ":1000"] {
            assert!(!nonroot_user(user), "{user}");
        }
        for user in ["65532:65532", "1000", "node", "user:group", "1000:0"] {
            assert!(nonroot_user(user), "{user}");
        }
    }

    fn command_args(command: &std::process::Command) -> Vec<&str> {
        command
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect()
    }

    #[test]
    fn docker_run_keeps_secrets_in_a_private_file_until_the_command_finishes() {
        use std::os::unix::process::ExitStatusExt;
        let mut app = ApplicationContainer {
            name: "test".into(),
            network: "sf-app-test".into(),
            additional_networks: vec![],
            ports: vec![],
            labels: vec![],
            image: "example".into(),
            env: vec!["TOKEN=synthetic value=2".into(), "EMPTY=".into()],
        };
        for (nonroot, status) in [(true, 0), (false, 1)] {
            let mut path = None;
            let result =
                app.run(nonroot, |command| {
                    let args = command_args(command);
                    assert_eq!(command.get_envs().count(), 0);
                    if args[0] == "run" {
                        assert!(!args.iter().any(|arg| *arg == "-e"
                            || *arg == "--env"
                            || arg.contains("synthetic")));
                        assert_eq!(
                            args.windows(2).any(|pair| pair == ["--cap-drop", "ALL"]),
                            nonroot
                        );
                        assert_eq!(
                            args.windows(2)
                                .any(|pair| pair == ["--security-opt", "no-new-privileges:true"]),
                            nonroot
                        );
                        let index = args.iter().position(|arg| *arg == "--env-file").unwrap();
                        let file = Path::new(args[index + 1]);
                        let parent = file.parent().unwrap();
                        assert_eq!(parent, crate::file_store::state_dir().join("env-files"));
                        assert_eq!(
                            parent.metadata().unwrap().permissions().mode() & 0o7777,
                            0o700
                        );
                        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
                        assert_eq!(
                            std::fs::read_to_string(file).unwrap(),
                            "TOKEN=synthetic value=2\nEMPTY=\n"
                        );
                        path = Some(file.to_owned());
                    }
                    Ok(std::process::Output {
                        status: std::process::ExitStatus::from_raw(status << 8),
                        stdout: vec![],
                        stderr: vec![],
                    })
                });
            assert_eq!(result.is_ok(), status == 0);
            assert!(!path.unwrap().exists());
        }
        for entry in [
            "TOKEN=bad\0value",
            "BAD\0KEY=value",
            "=value",
            "BAD KEY=x",
            "BAD#KEY=x",
            "NO_VALUE",
        ] {
            app.env = vec![entry.into()];
            assert!(
                app.run(false, |_| panic!("must not remove the old container"))
                    .is_err()
            );
        }
    }

    #[test]
    fn docker_run_rejects_reserved_multiline_names_before_removing_the_container() {
        let mut app = ApplicationContainer {
            name: "test".into(),
            network: "sf-app-test".into(),
            additional_networks: vec![],
            ports: vec![],
            labels: vec![],
            image: "example".into(),
            env: vec![],
        };
        for entry in [
            "DOCKER_HOST=tcp://attacker:2375\n",
            "docker_config=x\ny",
            "DOCKER_CUSTOM=x\ny",
            "LD_PRELOAD=x\ny",
            "Dyld_insert_libraries=x\ry",
            "PATH=x\ny",
            "HOME=x\ny",
            "USER=x\ny",
            "TMPDIR=x\ny",
            "XDG_CONFIG_HOME=x\ny",
            "XDG_RUNTIME_DIR=x\ny",
            "SSL_CERT_FILE=x\ny",
            "SSL_CERT_DIR=x\ny",
            "http_proxy=x\ny",
            "NO_PROXY=x\ny",
            "custom_proxy=x\ny",
            "cargo_manifest_dir=x\ny",
        ] {
            app.env = vec!["TOKEN=synthetic".into(), entry.into()];
            let error = app
                .run(false, |_| panic!("must not remove the old container"))
                .unwrap_err();
            let DockerError::Command(_, cause) = error else {
                panic!("expected an invalid environment entry");
            };
            let cause = cause.downcast_ref::<std::io::Error>().unwrap();
            assert_eq!(cause.kind(), std::io::ErrorKind::InvalidInput);
            let (key, value) = entry.split_once('=').unwrap();
            assert!(cause.to_string().contains(key));
            assert!(!cause.to_string().contains(value));
        }
    }

    #[test]
    fn docker_run_excludes_unrelated_host_variables_from_the_child() {
        let mut child = std::process::Command::new("sh");
        child.args([
            "-c",
            r#"test -z "${CARGO_MANIFEST_DIR+x}" && test -n "$KEY""#,
        ]);
        assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
        prepare_run_env(&["KEY=first\nOTHER=second".into()], &mut child).unwrap();
        assert!(child.status().unwrap().success());
    }

    #[test]
    fn docker_run_inherits_multiline_values_by_name_only() {
        use std::os::unix::process::ExitStatusExt;
        let app = ApplicationContainer {
            name: "test".into(),
            network: "sf-app-test".into(),
            additional_networks: vec![],
            ports: vec![],
            labels: vec![],
            image: "example".into(),
            env: vec![
                "TOKEN=synthetic".into(),
                "DOCKER_HOST=tcp://internal:2375".into(),
                "KEY=first\nOTHER=second".into(),
                "JSON=one\rtwo".into(),
            ],
        };
        let mut path = None;
        app.run(false, |command| {
            let args = command_args(command);
            if args[0] == "run" {
                assert!(args.windows(2).any(|pair| pair == ["-e", "KEY"]));
                assert!(args.windows(2).any(|pair| pair == ["-e", "JSON"]));
                assert!(!args.iter().any(|arg| arg.contains(['=', '\r', '\n'])
                    || arg.contains("synthetic")
                    || arg.contains("tcp://internal:2375")));
                let env = command
                    .get_envs()
                    .collect::<std::collections::HashMap<_, _>>();
                let mut expected = 2;
                for key in DOCKER_RUN_ENV {
                    if let Some(value) = std::env::var_os(key) {
                        assert!(
                            env[std::ffi::OsStr::new(key)] == Some(value.as_os_str()),
                            "{key}"
                        );
                        expected += 1;
                    }
                }
                assert_eq!(env.len(), expected);
                assert_eq!(
                    env[std::ffi::OsStr::new("KEY")].unwrap(),
                    "first\nOTHER=second"
                );
                assert_eq!(env[std::ffi::OsStr::new("JSON")].unwrap(), "one\rtwo");
                let index = args.iter().position(|arg| *arg == "--env-file").unwrap();
                let file = Path::new(args[index + 1]);
                assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
                assert_eq!(
                    std::fs::read_to_string(file).unwrap(),
                    "TOKEN=synthetic\nDOCKER_HOST=tcp://internal:2375\n"
                );
                path = Some(file.to_owned());
            } else {
                assert_eq!(command.get_envs().count(), 0);
            }
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(0),
                stdout: vec![],
                stderr: vec![],
            })
        })
        .unwrap();
        assert!(!path.unwrap().exists());
    }

    #[tokio::test]
    async fn case_h_compose_recreate_writes_updated_project_file() {
        let dir = std::env::temp_dir().join(format!("sf-recreate-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("compose.yml");
        std::fs::write(&file, "old: [\n").unwrap();
        let project = ComposeProject {
            name: "sf-app-test".into(),
            dir: dir.clone(),
            yaml: "new: [\n".into(),
            containers: Vec::new(),
            bind_mounts: Vec::new(),
        };
        let _ = CliDocker.compose_recreate(&project).await;
        let written = std::fs::read_to_string(&file).unwrap();
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(written, "new: [\n");
    }
}
