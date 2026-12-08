//! Git inputs are copied into a private checkout before Docker sees them.

pub mod connections;
pub mod guard;
pub mod inspection;
mod materialize;
#[cfg(test)]
mod tests;

use crate::docker::{DockerError, DockerRuntime, SourceBuild};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

fn default_ref() -> String {
    "HEAD".into()
}
fn default_context() -> String {
    ".".into()
}
fn default_dockerfile() -> String {
    "Dockerfile".into()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitSource {
    pub repository: String,
    #[serde(default = "default_ref")]
    pub git_ref: String,
    #[serde(default)]
    pub revision: Option<String>,
    #[serde(default = "default_context")]
    pub context: String,
    #[serde(default = "default_dockerfile")]
    pub dockerfile: String,
    #[serde(default)]
    pub compose_path: Option<String>,
    #[serde(default)]
    pub build_args: BTreeMap<String, String>,
    /// BuildKit mount names mapped to private credential ids.
    #[serde(default)]
    pub build_secrets: BTreeMap<String, String>,
    #[serde(default)]
    pub credential_id: Option<String>,
    #[serde(default)]
    pub registry_credential_id: Option<String>,
    /// Route every `RUN` through the build guard and refuse root build steps.
    /// Off, the build is a plain `docker build` (ADR-0034).
    #[serde(default)]
    pub strict_build: bool,
    /// Dockerfile stage to build instead of the last one.
    #[serde(default)]
    pub build_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_timeout: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitBuild {
    pub revision: String,
    pub images: BTreeMap<String, String>,
    pub status: String,
    /// Relative native release identity, never a Host path or a credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_release: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GitMetadata {
    pub(crate) commit: String,
    pub(crate) branch: Option<String>,
    pub(crate) tag: Option<String>,
}

impl GitMetadata {
    pub(super) fn build_args(&self) -> BTreeMap<String, String> {
        let mut args = BTreeMap::new();
        args.insert("SELF_HOST_GIT_COMMIT".into(), self.commit.clone());
        if let Some(branch) = &self.branch {
            args.insert("SELF_HOST_GIT_BRANCH".into(), branch.clone());
        }
        if let Some(tag) = &self.tag {
            args.insert("SELF_HOST_GIT_TAG".into(), tag.clone());
        }
        args
    }
}

#[derive(Clone, Debug)]
pub struct BuiltGitRelease {
    pub build: GitBuild,
    pub image: String,
    pub compose: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CredentialKind {
    Git,
    Registry,
    BuildSecret,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialRequest {
    pub kind: CredentialKind,
    #[serde(default)]
    pub username: Option<String>,
    pub value: String,
    #[serde(default)]
    pub server: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CredentialMetadata {
    pub id: String,
    pub kind: CredentialKind,
}

#[derive(Serialize, Deserialize)]
struct Credential {
    metadata: CredentialMetadata,
    username: Option<String>,
    value: String,
    server: Option<String>,
}

#[derive(Debug)]
pub enum SourceError {
    Invalid(String),
    Io(std::io::Error),
    Checkout,
    Build(DockerError),
}
impl std::fmt::Display for SourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) => write!(f, "invalid Git source: {message}"),
            Self::Io(_) => f.write_str("could not access private source storage"),
            Self::Checkout => {
                f.write_str("Git checkout failed; check the repository, ref and credential")
            }
            Self::Build(_) => f.write_str("Git image build failed"),
        }
    }
}
impl std::error::Error for SourceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        // Host paths and repository output can contain credentials.
        match self {
            Self::Build(error) => Some(error),
            _ => None,
        }
    }
}
impl From<std::io::Error> for SourceError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}
impl From<DockerError> for SourceError {
    fn from(error: DockerError) -> Self {
        Self::Build(error)
    }
}
fn invalid(message: impl Into<String>) -> SourceError {
    SourceError::Invalid(message.into())
}

/// The repository every image built from an Application's source is tagged
/// in, so removing the Application can find all of its builds.
pub fn image_repository(app_id: &str) -> String {
    format!("sf-source-{app_id}")
}

pub fn private_root() -> PathBuf {
    crate::file_store::state_dir().join("source")
}

fn private_directory(path: &Path) -> Result<(), SourceError> {
    std::fs::create_dir_all(path)?;
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(invalid("private storage must be a directory"));
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn private_file(path: &Path, contents: &[u8]) -> Result<(), SourceError> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(contents)?;
    file.sync_all()?;
    Ok(())
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}
fn valid_input_name(id: &str) -> bool {
    valid_id(id) && !id.starts_with('-')
}

pub fn save_credential(
    root: &Path,
    request: CredentialRequest,
) -> Result<CredentialMetadata, SourceError> {
    if request.value.is_empty() || request.value.len() > 65536 || request.value.contains('\0') {
        return Err(invalid("credential value is empty or invalid"));
    }
    match request.kind {
        CredentialKind::Git => {
            if request
                .username
                .as_deref()
                .is_none_or(|name| name.is_empty() || name.contains(['\n', '\r', '\0']))
                || request.server.is_some()
                || request.value.contains(['\n', '\r'])
            {
                return Err(invalid(
                    "Git credentials need a username and a single-line token",
                ));
            }
        }
        CredentialKind::Registry => {
            if request
                .username
                .as_deref()
                .is_none_or(|name| name.is_empty() || name.contains([':', '\n', '\r', '\0']))
                || request.server.as_deref().is_none_or(|server| {
                    server.is_empty() || server.contains(['/', '\n', '\r', '\0'])
                })
            {
                return Err(invalid(
                    "registry credentials need a username and registry host",
                ));
            }
        }
        CredentialKind::BuildSecret => {
            if request.username.is_some() || request.server.is_some() {
                return Err(invalid("build secrets accept only their value"));
            }
        }
    }
    private_directory(root)?;
    let directory = root.join("credentials");
    private_directory(&directory)?;
    let metadata = CredentialMetadata {
        id: format!("cred-{:032x}", rand::random::<u128>()),
        kind: request.kind,
    };
    let credential = Credential {
        metadata: metadata.clone(),
        username: request.username,
        value: request.value,
        server: request.server,
    };
    private_file(
        &directory.join(&metadata.id),
        &serde_json::to_vec(&credential).map_err(|_| invalid("credential cannot be recorded"))?,
    )?;
    Ok(metadata)
}

fn load_credential(root: &Path, id: &str) -> Result<Credential, SourceError> {
    if !valid_id(id) {
        return Err(invalid("credential id is invalid"));
    }
    let path = root.join("credentials").join(id);
    let metadata = std::fs::symlink_metadata(&path)?;
    if !metadata.is_file()
        || metadata.file_type().is_symlink()
        || metadata.permissions().mode() & 0o077 != 0
    {
        return Err(invalid("credential storage permissions are unsafe"));
    }
    serde_json::from_slice(&std::fs::read(path)?).map_err(|_| invalid("credential cannot be read"))
}

pub fn list_credentials(root: &Path) -> Result<Vec<CredentialMetadata>, SourceError> {
    let directory = root.join("credentials");
    if !directory.exists() {
        return Ok(Vec::new());
    }
    let mut result = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let id = entry.file_name().to_string_lossy().into_owned();
        result.push(load_credential(root, &id)?.metadata);
    }
    result.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(result)
}

pub fn validate(source: &GitSource) -> Result<(), SourceError> {
    let url = reqwest::Url::parse(&source.repository)
        .map_err(|_| invalid("repository must be an HTTP or HTTPS URL"))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid(
            "repository must be HTTP(S), without embedded credentials, query or fragment",
        ));
    }
    if source.credential_id.is_some() && url.scheme() != "https" {
        return Err(invalid("private Git credentials require HTTPS"));
    }
    if source.git_ref.is_empty()
        || source.git_ref.starts_with('-')
        || source
            .git_ref
            .bytes()
            .any(|c| c.is_ascii_control() || c.is_ascii_whitespace() || b"~^:?*[\\".contains(&c))
        || source.git_ref.contains("..")
        || source.git_ref.contains("@{")
    {
        return Err(invalid("Git ref is invalid"));
    }
    if source
        .revision
        .as_deref()
        .is_some_and(|revision| !valid_revision(revision))
    {
        return Err(invalid("revision must be a full Git commit id"));
    }
    for path in [&source.context, &source.dockerfile]
        .into_iter()
        .chain(source.compose_path.iter())
    {
        relative_path(path)?;
    }
    if let Some(target) = &source.build_target {
        if source.compose_path.is_some() {
            return Err(invalid(
                "a build target applies to a Dockerfile, not Compose",
            ));
        }
        if !valid_stage_name(target) {
            return Err(invalid("build target is not a valid stage name"));
        }
    }
    if let Some(timeout) = &source.build_timeout {
        crate::settings::validate_timeout("build_timeout", timeout).map_err(invalid)?;
    }
    for name in source.build_args.keys().chain(source.build_secrets.keys()) {
        if !valid_input_name(name) {
            return Err(invalid("build input name is invalid"));
        }
    }
    if source.build_args.contains_key("BUILDKIT_SYNTAX") {
        return Err(invalid(
            "BUILDKIT_SYNTAX cannot replace the checked Dockerfile frontend",
        ));
    }
    if source.build_args.len() > 128
        || source.build_secrets.len() > 32
        || source
            .build_args
            .values()
            .any(|value| value.len() > 16384 || value.contains('\0'))
    {
        return Err(invalid("build inputs exceed the supported size"));
    }
    for id in source
        .build_secrets
        .values()
        .chain(source.credential_id.iter())
        .chain(source.registry_credential_id.iter())
    {
        if !valid_id(id) {
            return Err(invalid("credential id is invalid"));
        }
    }
    Ok(())
}
fn valid_revision(revision: &str) -> bool {
    matches!(revision.len(), 40 | 64) && revision.bytes().all(|c| c.is_ascii_hexdigit())
}
fn relative_path(path: &str) -> Result<(), SourceError> {
    if path.is_empty()
        || path.contains(['\0', '\\'])
        || Path::new(path).components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(invalid("paths must stay inside the checkout"));
    }
    Ok(())
}

/// Reject symlinks even when they currently point inside: Docker must only see
/// regular checkout files, never a path that can redirect a Host read.
pub fn contained_path(root: &Path, path: &str) -> Result<PathBuf, SourceError> {
    relative_path(path)?;
    let root = root.canonicalize()?;
    let mut current = root.clone();
    for component in Path::new(path).components() {
        if let Component::Normal(name) = component {
            current.push(name);
            if std::fs::symlink_metadata(&current)?
                .file_type()
                .is_symlink()
            {
                return Err(invalid("checkout symlinks are not supported"));
            }
        }
    }
    let current = current.canonicalize()?;
    if !current.starts_with(root) {
        return Err(invalid("path escapes the checkout"));
    }
    Ok(current)
}

fn check_tree(root: &Path) -> Result<(), SourceError> {
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let metadata = std::fs::symlink_metadata(entry.path())?;
        if metadata.file_type().is_symlink() || (!metadata.is_file() && !metadata.is_dir()) {
            return Err(invalid(
                "checkout must contain only regular files and directories",
            ));
        }
        if metadata.is_dir() {
            check_tree(&entry.path())?;
        }
    }
    Ok(())
}

struct Workspace(PathBuf);
impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn git_command(workspace: &Path) -> tokio::process::Command {
    let mut command = tokio::process::Command::new("git");
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", workspace)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "protocol.file.allow=never",
            "-c",
            "protocol.ext.allow=never",
            "-c",
            "credential.helper=",
            "-c",
            "http.followRedirects=false",
            "-c",
            "protocol.allow=never",
            "-c",
            "protocol.http.allow=always",
            "-c",
            "protocol.https.allow=always",
        ])
        .kill_on_drop(true);
    command
}

/// How many commits an update review lists before it says there are more.
const HISTORY_LIMIT: usize = 50;
const TAG_SCAN_LIMIT: usize = 2 * 1024 * 1024;

fn valid_ref_metadata(value: &str) -> bool {
    !value.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
}

async fn run_git(
    workspace: &Path,
    auth: &[(&str, PathBuf)],
    args: &[&str],
) -> Result<Vec<u8>, SourceError> {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;
    let mut command = git_command(workspace);
    for (name, path) in auth {
        command.env(name, path);
    }
    let mut child = command
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| SourceError::Checkout)?;
    tokio::time::timeout(std::time::Duration::from_secs(180), async {
        let mut output = Vec::new();
        child
            .stdout
            .take()
            .ok_or(SourceError::Checkout)?
            .take(65537)
            .read_to_end(&mut output)
            .await
            .map_err(|_| SourceError::Checkout)?;
        if output.len() > 65536
            || !child
                .wait()
                .await
                .map_err(|_| SourceError::Checkout)?
                .success()
        {
            return Err(SourceError::Checkout);
        }
        Ok(output)
    })
    .await
    .map_err(|_| SourceError::Checkout)?
}

fn parse_ls_remote_refs(output: &[u8]) -> BTreeMap<String, String> {
    let mut refs = BTreeMap::new();
    for line in String::from_utf8_lossy(output).lines() {
        if let Some((sha, name)) = line.split_once('\t') {
            refs.insert(name.to_owned(), sha.to_owned());
        }
    }
    refs
}

async fn find_tag_for_commit(
    workspace: &Path,
    auth: &[(&str, PathBuf)],
    repo_path: &str,
    pinned: &str,
) -> Option<String> {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

    let mut command = git_command(workspace);
    for (name, path) in auth {
        command.env(name, path);
    }
    let mut child = command
        .args(["-C", repo_path, "ls-remote", "--tags", "origin"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let scan = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        let mut reader = BufReader::new(stdout.take((TAG_SCAN_LIMIT + 1) as u64));
        let mut line = Vec::new();
        let mut total_bytes = 0usize;
        let mut peeled_match = None;
        let mut lightweight_match = None;
        loop {
            line.clear();
            let read = reader.read_until(b'\n', &mut line).await.ok()?;
            if read == 0 {
                break;
            }
            total_bytes = total_bytes.saturating_add(read);
            if total_bytes > TAG_SCAN_LIMIT {
                let _ = child.kill().await;
                return None;
            }
            let text = String::from_utf8_lossy(&line);
            let text = text.trim_end_matches(['\r', '\n']);
            let Some((sha, refname)) = text.split_once('\t') else {
                continue;
            };
            if sha != pinned {
                continue;
            }
            let Some(rest) = refname.strip_prefix("refs/tags/") else {
                continue;
            };
            if let Some(name) = rest.strip_suffix("^{}") {
                if peeled_match.is_none() && valid_ref_metadata(name) {
                    peeled_match = Some(name.to_owned());
                }
            } else if lightweight_match.is_none() && valid_ref_metadata(rest) {
                lightweight_match = Some(rest.to_owned());
            }
        }
        let status = child.wait().await.ok()?;
        if !status.success() {
            return None;
        }
        peeled_match.or(lightweight_match)
    })
    .await;
    scan.ok().flatten()
}

async fn resolve_git_metadata(
    workspace: &Path,
    auth: &[(&str, PathBuf)],
    repo_path: &str,
    git_ref: &str,
    pinned: String,
) -> GitMetadata {
    let (mut branch, mut tag) = if git_ref == "HEAD" {
        let branch = run_git(
            workspace,
            auth,
            &["-C", repo_path, "ls-remote", "--symref", "origin", "HEAD"],
        )
        .await
        .ok()
        .and_then(|output| {
            String::from_utf8_lossy(&output).lines().find_map(|line| {
                let (target, sym) = line.split_once('\t')?;
                (sym == "HEAD")
                    .then(|| target.strip_prefix("ref: refs/heads/"))
                    .flatten()
                    .map(str::to_owned)
            })
        });
        (branch, None)
    } else if let Some(name) = git_ref.strip_prefix("refs/heads/") {
        (Some(name.to_owned()), None)
    } else if let Some(name) = git_ref.strip_prefix("refs/tags/") {
        let tag_ref = format!("refs/tags/{name}");
        let peeled_ref = format!("refs/tags/{name}^{{}}");
        let tag = run_git(
            workspace,
            auth,
            &[
                "-C",
                repo_path,
                "ls-remote",
                "origin",
                &tag_ref,
                &peeled_ref,
            ],
        )
        .await
        .ok()
        .and_then(|output| {
            let refs = parse_ls_remote_refs(&output);
            let target = refs.get(&peeled_ref).or_else(|| refs.get(&tag_ref))?;
            (target == &pinned).then(|| name.to_owned())
        });
        (None, tag)
    } else if valid_revision(git_ref) || git_ref.starts_with("refs/") {
        (None, None)
    } else {
        let head_ref = format!("refs/heads/{git_ref}");
        let tag_ref = format!("refs/tags/{git_ref}");
        let peeled_ref = format!("refs/tags/{git_ref}^{{}}");
        match run_git(
            workspace,
            auth,
            &[
                "-C",
                repo_path,
                "ls-remote",
                "origin",
                &head_ref,
                &tag_ref,
                &peeled_ref,
            ],
        )
        .await
        {
            Ok(output) => {
                let refs = parse_ls_remote_refs(&output);
                let branch_sha = refs.get(&head_ref);
                let tag_sha = refs.get(&peeled_ref).or_else(|| refs.get(&tag_ref));
                match (branch_sha, tag_sha) {
                    (Some(_), None) => (Some(git_ref.to_owned()), None),
                    (None, Some(t_sha)) => {
                        let tag = (t_sha == &pinned).then(|| git_ref.to_owned());
                        (None, tag)
                    }
                    (Some(b_sha), Some(t_sha)) => {
                        let branch = (b_sha == &pinned).then(|| git_ref.to_owned());
                        let tag = (t_sha == &pinned).then(|| git_ref.to_owned());
                        (branch, tag)
                    }
                    (None, None) => (None, None),
                }
            }
            Err(_) => (None, None),
        }
    };

    branch = branch.filter(|value| valid_ref_metadata(value));
    tag = tag.filter(|value| valid_ref_metadata(value));

    if tag.is_none() {
        tag = find_tag_for_commit(workspace, auth, repo_path, &pinned).await;
    }

    GitMetadata {
        commit: pinned,
        branch,
        tag,
    }
}

async fn checkout(
    workspace: &Path,
    source: &GitSource,
    revision: Option<&str>,
    root: &Path,
    history_since: Option<&str>,
    resolve_metadata: bool,
) -> Result<(PathBuf, GitMetadata, Option<inspection::History>), SourceError> {
    let directory = workspace.join("checkout");
    let mut authentication = Vec::new();
    if let Some(id) = &source.credential_id {
        let credential = connections::auth::resolve_credential(root, id).await?;
        if !matches!(credential.metadata.kind, CredentialKind::Git) {
            return Err(invalid("checkout credential has the wrong kind"));
        }
        connections::validate_bound_repository(credential.server.as_deref(), &source.repository)?;
        private_file(
            &workspace.join("username"),
            credential.username.unwrap_or_default().as_bytes(),
        )?;
        private_file(&workspace.join("password"), credential.value.as_bytes())?;
        let helper = workspace.join("askpass");
        private_file(&helper, b"#!/bin/sh\ncase \"$1\" in *Username*) cat \"$SOURCE_AUTH_DIR/username\";; *) cat \"$SOURCE_AUTH_DIR/password\";; esac\n")?;
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700))?;
        authentication.push(("GIT_ASKPASS", helper));
        authentication.push(("SOURCE_AUTH_DIR", workspace.to_path_buf()));
    }
    let path = directory
        .to_str()
        .ok_or_else(|| invalid("checkout path is invalid"))?;
    run_git(
        workspace,
        &authentication,
        &["init", "--template=/dev/null", path],
    )
    .await?;
    run_git(
        workspace,
        &authentication,
        &["-C", path, "remote", "add", "origin", &source.repository],
    )
    .await?;
    let selected = source
        .revision
        .as_deref()
        .or(revision)
        .unwrap_or(&source.git_ref);
    // A review fetches enough history to list what changed since the deployed commit.
    let depth = format!(
        "--depth={}",
        if history_since.is_some() {
            HISTORY_LIMIT + 1
        } else {
            1
        }
    );
    let fetch = run_git(
        workspace,
        &authentication,
        &["-C", path, "fetch", "--no-tags", &depth, "origin", selected],
    )
    .await;
    if fetch.is_err() {
        if !valid_revision(selected) {
            return Err(SourceError::Checkout);
        }
        run_git(
            workspace,
            &authentication,
            &["-C", path, "fetch", "--no-tags", "origin", &source.git_ref],
        )
        .await?;
    }
    let selector = if valid_revision(selected) {
        format!("{selected}^{{commit}}")
    } else {
        "FETCH_HEAD^{commit}".into()
    };
    let pinned = String::from_utf8(
        run_git(
            workspace,
            &authentication,
            &["-C", path, "rev-parse", &selector],
        )
        .await?,
    )
    .map_err(|_| SourceError::Checkout)?
    .trim()
    .to_owned();
    if !valid_revision(&pinned) {
        return Err(SourceError::Checkout);
    }
    let history = match history_since.filter(|since| valid_revision(since)) {
        Some(since) => {
            let log = run_git(
                workspace,
                &authentication,
                &[
                    "-C",
                    path,
                    "log",
                    "--format=%H%x1f%an%x1f%aI%x1f%s",
                    &format!("--max-count={}", HISTORY_LIMIT + 1),
                    &pinned,
                ],
            )
            .await?;
            Some(inspection::History::from_log(
                &String::from_utf8_lossy(&log),
                since,
                HISTORY_LIMIT,
            ))
        }
        None => None,
    };
    run_git(
        workspace,
        &authentication,
        &["-C", path, "checkout", "--detach", "--force", &pinned],
    )
    .await?;
    let metadata = if resolve_metadata {
        resolve_git_metadata(workspace, &authentication, path, &source.git_ref, pinned).await
    } else {
        GitMetadata {
            commit: pinned,
            branch: None,
            tag: None,
        }
    };
    std::fs::remove_dir_all(directory.join(".git"))?;
    check_tree(&directory)?;
    Ok((directory, metadata, history))
}

/// The same credential-bound, pinned checkout used by container builds. Only
/// checked source files cross the native launcher boundary, never Git metadata
/// or the workspace's authentication files.
pub async fn native_checkout(
    root: &Path,
    source: &GitSource,
    pinned_revision: Option<&str>,
) -> Result<crate::native::git::NativeSource, SourceError> {
    crate::native::git::validate_source(source)?;
    if pinned_revision.is_some_and(|revision| !valid_revision(revision)) {
        return Err(invalid("pinned revision is invalid"));
    }
    private_directory(root)?;
    let workspace = Workspace(root.join(format!("work-{:032x}", rand::random::<u128>())));
    private_directory(&workspace.0)?;
    let (checkout, metadata, _) =
        checkout(&workspace.0, source, pinned_revision, root, None, true).await?;
    let context = contained_path(&checkout, &source.context)?;
    let files =
        crate::native::git::source_files(&context).map_err(|error| invalid(error.to_string()))?;
    Ok(crate::native::git::NativeSource {
        revision: metadata.commit,
        branch: metadata.branch,
        tag: metadata.tag,
        files,
    })
}

pub async fn build(
    root: &Path,
    app_id: &str,
    source: &GitSource,
    pinned_revision: Option<&str>,
    docker: &(impl DockerRuntime + ?Sized),
    platform: crate::settings::SourceTimeouts,
) -> Result<BuiltGitRelease, SourceError> {
    validate(source)?;
    let timeouts = crate::settings::SourceTimeouts {
        build: source
            .build_timeout
            .as_deref()
            .and_then(|text| crate::settings::validate_timeout("build_timeout", text).ok())
            .unwrap_or(platform.build),
        image: platform.image,
    };
    if !valid_id(app_id) || pinned_revision.is_some_and(|revision| !valid_revision(revision)) {
        return Err(invalid(
            "Application identity or pinned revision is invalid",
        ));
    }
    private_directory(root)?;
    let workspace = Workspace(root.join(format!("work-{:032x}", rand::random::<u128>())));
    private_directory(&workspace.0)?;
    let (checkout, metadata, _) = crate::audit::staged(
        "checkout",
        "Check out Git source",
        "Git source checked out.",
        checkout(&workspace.0, source, pinned_revision, root, None, true),
    )
    .await?;
    let mut secrets = crate::redaction::Secrets::default();
    for path in [workspace.0.clone(), root.to_path_buf(), private_root()] {
        if let Ok(canonical) = path.canonicalize() {
            secrets.add_path(&canonical);
        }
        secrets.add_path(&path);
    }
    if let Ok(password) = std::fs::read_to_string(workspace.0.join("password")) {
        let username = std::fs::read_to_string(workspace.0.join("username")).unwrap_or_default();
        secrets.add_credential(&username, &password);
    }
    secrets.add_url_userinfo(&source.repository);
    let mut secret_files = BTreeMap::new();
    for (name, id) in &source.build_secrets {
        let credential = load_credential(root, id)?;
        if !matches!(credential.metadata.kind, CredentialKind::BuildSecret) {
            return Err(invalid("build secret credential has the wrong kind"));
        }
        secrets.add_secret(&credential.value);
        let path = workspace.0.join(format!("secret-{name}"));
        private_file(&path, credential.value.as_bytes())?;
        secret_files.insert(name.clone(), path);
    }
    let registry_directory = workspace.0.join("registry");
    private_directory(&registry_directory)?;
    let registry_config = if let Some(id) = &source.registry_credential_id {
        let credential = load_credential(root, id)?;
        if !matches!(credential.metadata.kind, CredentialKind::Registry) {
            return Err(invalid("registry credential has the wrong kind"));
        }
        secrets.add_credential(
            credential.username.as_deref().unwrap_or_default(),
            &credential.value,
        );
        let auth = base64(
            format!(
                "{}:{}",
                credential.username.unwrap_or_default(),
                credential.value
            )
            .as_bytes(),
        );
        let config = crate::docker::isolated_config(
            serde_json::json!({credential.server.unwrap_or_default(): {"auth": auth}}),
        );
        private_file(
            &registry_directory.join("config.json"),
            &serde_json::to_vec(&config)
                .map_err(|_| invalid("registry credential cannot be prepared"))?,
        )?;
        Some(registry_directory)
    } else {
        let config = crate::docker::isolated_config(serde_json::json!({}));
        private_file(
            &registry_directory.join("config.json"),
            &serde_json::to_vec(&config)
                .map_err(|_| invalid("registry configuration cannot be prepared"))?,
        )?;
        Some(registry_directory)
    };
    let mut images = BTreeMap::new();
    let compose = if let Some(compose_path) = &source.compose_path {
        Some(
            materialize::compose(
                &checkout,
                compose_path,
                source,
                app_id,
                &metadata,
                &secret_files,
                registry_config.as_deref(),
                &secrets,
                docker,
                timeouts,
                &mut images,
            )
            .await?,
        )
    } else {
        let image = crate::audit::staged(
            "build",
            "Build image",
            "Image built.",
            build_dockerfile(
                &checkout,
                source,
                app_id,
                &metadata,
                secret_files,
                registry_config,
                &secrets,
                docker,
                timeouts,
            ),
        )
        .await?;
        images.insert("app".into(), image);
        None
    };
    let image = images.values().next().cloned().unwrap_or_default();
    Ok(BuiltGitRelease {
        build: GitBuild {
            revision: metadata.commit,
            images,
            status: "completed".into(),
            native_release: None,
        },
        image,
        compose,
    })
}

#[allow(clippy::too_many_arguments)]
async fn build_dockerfile(
    checkout: &Path,
    source: &GitSource,
    app_id: &str,
    metadata: &GitMetadata,
    secret_files: BTreeMap<String, PathBuf>,
    registry_config: Option<PathBuf>,
    secrets: &crate::redaction::Secrets,
    docker: &(impl DockerRuntime + ?Sized),
    timeouts: crate::settings::SourceTimeouts,
) -> Result<String, SourceError> {
    let context = contained_path(checkout, &source.context)?;
    let dockerfile = contained_path(checkout, &source.dockerfile)?;
    if !context.is_dir() || !dockerfile.is_file() || std::fs::metadata(&dockerfile)?.len() > 1048576
    {
        return Err(invalid(
            "build context must be a directory and Dockerfile a file below 1 MiB",
        ));
    }
    let text = std::fs::read_to_string(&dockerfile)?;
    let base_images =
        dockerfile_policy(&text, source.strict_build, source.build_target.as_deref())?;
    let mut build_args = metadata.build_args();
    build_args.extend(source.build_args.clone());
    let request = SourceBuild {
        context,
        dockerfile,
        tag: format!(
            "{}:{}-{:016x}",
            image_repository(app_id),
            &metadata.commit[..12],
            rand::random::<u64>()
        ),
        secrets: secrets.with_build_args(&build_args),
        build_args,
        secret_files,
        registry_config,
        base_images,
        strict: source.strict_build,
        target: source.build_target.clone(),
        timeouts,
    };
    Ok(docker.build_source(&request).await?)
}

fn base64(value: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut result = String::new();
    for chunk in value.chunks(3) {
        let bits = ((chunk[0] as u32) << 16)
            | ((chunk.get(1).copied().unwrap_or_default() as u32) << 8)
            | chunk.get(2).copied().unwrap_or_default() as u32;
        result.push(ALPHABET[((bits >> 18) & 63) as usize] as char);
        result.push(ALPHABET[((bits >> 12) & 63) as usize] as char);
        result.push(if chunk.len() > 1 {
            ALPHABET[((bits >> 6) & 63) as usize] as char
        } else {
            '='
        });
        result.push(if chunk.len() > 2 {
            ALPHABET[(bits & 63) as usize] as char
        } else {
            '='
        });
    }
    result
}

pub fn nonroot_user(value: &str) -> bool {
    let mut ids = value.split(':');
    let Some(uid) = ids.next() else {
        return false;
    };
    if uid.is_empty()
        || !uid.bytes().all(|c| c.is_ascii_digit())
        || uid.parse::<u32>().is_ok_and(|uid| uid == 0)
        || uid.parse::<u32>().is_err()
    {
        return false;
    }
    let group_valid = ids.next().is_none_or(|gid| {
        !gid.is_empty()
            && gid.bytes().all(|c| c.is_ascii_digit())
            && gid.parse::<u32>().is_ok_and(|gid| gid != 0)
    });
    group_valid && ids.next().is_none()
}

/// The supported Dockerfile subset refuses implicit root execution and any
/// frontend that could change these instructions' meaning.
pub fn dockerfile_instructions(text: &str) -> Result<Vec<String>, SourceError> {
    let mut instructions = Vec::new();
    let mut line = String::new();
    for raw in text.lines() {
        let raw = raw.trim();
        if raw
            .split_whitespace()
            .next()
            .is_some_and(|word| word.eq_ignore_ascii_case("FROM"))
            && raw.ends_with('\\')
        {
            return Err(invalid("multiline FROM instructions are not supported"));
        }
        if let Some(comment) = raw.strip_prefix('#') {
            let comment = comment.trim_start().to_ascii_lowercase();
            if comment
                .split_once('=')
                .is_some_and(|(key, _)| matches!(key.trim(), "syntax" | "escape"))
            {
                return Err(invalid("Dockerfile parser directives are not supported"));
            }
            continue;
        }
        if raw.ends_with('\\') {
            line.push_str(raw.trim_end_matches('\\'));
            line.push(' ');
            continue;
        }
        line.push_str(raw);
        if !line.trim().is_empty() {
            instructions.push(line.trim().to_owned());
        }
        line.clear();
    }
    if !line.is_empty() {
        return Err(invalid("Dockerfile has an unfinished continuation"));
    }
    Ok(instructions)
}

fn valid_stage_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
}

/// Keeps the named stage and the earlier stages it needs through `FROM` and
/// `COPY --from`, so policy, pinning and the guard see what the build uses.
pub(crate) fn stages_for(
    instructions: Vec<String>,
    target: &str,
) -> Result<Vec<String>, SourceError> {
    let mut preamble = Vec::new();
    let mut stages: Vec<(Option<String>, Vec<String>)> = Vec::new();
    for line in instructions {
        let (instruction, body) = line.split_once(char::is_whitespace).unwrap_or((&line, ""));
        if instruction.eq_ignore_ascii_case("FROM") {
            let words: Vec<_> = body.split_whitespace().collect();
            let alias = (words.len() == 3).then(|| words[2].to_ascii_lowercase());
            stages.push((alias, vec![line]));
        } else if let Some((_, lines)) = stages.last_mut() {
            lines.push(line);
        } else {
            preamble.push(line);
        }
    }
    let target = target.to_ascii_lowercase();
    let last = stages
        .iter()
        .position(|(alias, _)| alias.as_deref() == Some(target.as_str()))
        .ok_or_else(|| invalid("build target names no stage in the Dockerfile"))?;
    let stage_of = |name: &str, before: usize, copy: bool| -> Result<Option<usize>, SourceError> {
        let name = name.to_ascii_lowercase();
        if copy && name.bytes().all(|c| c.is_ascii_digit()) {
            return Err(invalid(
                "COPY --from must name its stage when a build target is set",
            ));
        }
        let search = if copy { stages.len() } else { before };
        match stages[..search]
            .iter()
            .position(|(alias, _)| alias.as_deref() == Some(name.as_str()))
        {
            Some(index) if index >= before => {
                Err(invalid("a stage may only use stages that come before it"))
            }
            found => Ok(found),
        }
    };
    let mut needed = vec![false; stages.len()];
    needed[last] = true;
    for index in (0..=last).rev() {
        if !needed[index] {
            continue;
        }
        for line in &stages[index].1 {
            let (instruction, body) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
            let copy = instruction.eq_ignore_ascii_case("COPY");
            let reference = if instruction.eq_ignore_ascii_case("FROM") {
                body.split_whitespace().next()
            } else if copy {
                body.split_whitespace()
                    .find_map(|word| word.strip_prefix("--from="))
            } else {
                None
            };
            if let Some(found) = reference
                .map(|name| stage_of(name, index, copy))
                .transpose()?
                .flatten()
            {
                needed[found] = true;
            }
        }
    }
    let mut kept = preamble;
    for (index, (_, lines)) in stages.into_iter().enumerate() {
        if needed[index] {
            kept.extend(lines);
        }
    }
    Ok(kept)
}

/// `strict` is the build guard's policy: every `USER` numeric and nonzero,
/// and one before every `RUN`. Without it a build stage may run as any user;
/// both modes need the final stage to end on a numeric nonzero `USER`.
pub fn dockerfile_policy(
    text: &str,
    strict: bool,
    target: Option<&str>,
) -> Result<Vec<String>, SourceError> {
    let mut instructions = dockerfile_instructions(text)?;
    if let Some(target) = target {
        instructions = stages_for(instructions, target)?;
    }
    let guarded = instructions.join("\n");
    let mut stage = false;
    let mut user = false;
    let mut aliases = Vec::new();
    let mut images = Vec::new();
    for line in instructions {
        let (instruction, body) = line.split_once(char::is_whitespace).unwrap_or((&line, ""));
        match instruction.to_ascii_uppercase().as_str() {
            "FROM" => {
                let words: Vec<_> = body.split_whitespace().collect();
                if words.is_empty()
                    || words[0].starts_with('-')
                    || words[0].contains('$')
                    || !(words.len() == 1
                        || words.len() == 3 && words[1].eq_ignore_ascii_case("as"))
                {
                    return Err(invalid(
                        "FROM must name a literal image, optionally AS a stage",
                    ));
                }
                if words[0] != "scratch" && !aliases.contains(&words[0].to_ascii_lowercase()) {
                    images.push(words[0].into());
                }
                if words.len() == 3 {
                    aliases.push(words[2].to_ascii_lowercase());
                }
                stage = true;
                user = false;
            }
            "USER" => {
                if !stage || strict && !nonroot_user(body.trim()) {
                    return Err(invalid(
                        "every USER must be a numeric nonzero uid and optional nonzero gid",
                    ));
                }
                user = nonroot_user(body.trim());
            }
            "RUN" if strict => {
                if !stage || !user || body.contains("--security=insecure") || body.contains("<<") {
                    return Err(invalid(
                        "every RUN needs an explicit nonzero numeric USER in its stage; insecure runs and heredocs are refused",
                    ));
                }
            }
            "RUN" => {
                if !stage || body.contains("--security=insecure") || body.contains("<<") {
                    return Err(invalid("insecure runs and heredocs are refused"));
                }
            }
            "ONBUILD" => return Err(invalid("ONBUILD is not supported")),
            "ARG" => {}
            "COPY" | "ADD" | "WORKDIR" | "ENV" | "LABEL" | "EXPOSE" | "ENTRYPOINT" | "CMD"
            | "HEALTHCHECK" | "VOLUME" | "STOPSIGNAL" | "SHELL"
                if stage => {}
            _ => return Err(invalid("Dockerfile instruction is not supported")),
        }
    }
    if !stage || !user {
        return Err(invalid(
            "the final Dockerfile stage needs an explicit numeric nonzero USER",
        ));
    }
    images.sort();
    images.dedup();
    if strict {
        guard::dockerfile(&guarded, "sf_guard_policy", &BTreeMap::new())?;
    }
    Ok(images)
}
