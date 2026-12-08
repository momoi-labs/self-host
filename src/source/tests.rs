use super::*;
use crate::docker::FakeDocker;
use std::process::Command;

fn workspace() -> Workspace {
    let workspace = Workspace(std::env::temp_dir().join(format!(
        "self-host-git-test-{:032x}",
        rand::random::<u128>()
    )));
    private_directory(&workspace.0).unwrap();
    workspace
}

fn source(repository: String) -> GitSource {
    GitSource {
        repository,
        git_ref: "main".into(),
        revision: None,
        context: ".".into(),
        dockerfile: "Dockerfile".into(),
        compose_path: None,
        build_args: BTreeMap::new(),
        build_secrets: BTreeMap::new(),
        credential_id: None,
        registry_credential_id: None,
        strict_build: false,
        build_target: None,
        build_timeout: None,
    }
}

#[test]
fn rejects_root_steps_custom_frontends_and_ambiguous_users() {
    let good = "FROM alpine:3.21 AS build\nUSER 1001:1001\nRUN echo build\nFROM alpine:3.21\nUSER 1001\nCMD [\"sleep\", \"infinity\"]\n";
    assert_eq!(
        dockerfile_policy(good, true, None).unwrap(),
        vec!["alpine:3.21"]
    );
    for bad in [
        "FROM alpine\nRUN echo root\nUSER 1001",
        "FROM alpine\nUSER app\nRUN true",
        "FROM alpine\nUSER 1000\nUSER 0",
        "FROM alpine\nUSER 1000:0",
        "FROM alpine\nUSER 1000\nONBUILD RUN true",
        "# Syntax=custom/frontend\nFROM alpine\nUSER 1000",
        "# syntax = custom/frontend\nFROM alpine\nUSER 1000",
        "# syntax\t=custom/frontend\nFROM alpine\nUSER 1000",
        "# Escape = `\nFROM alpine\nUSER 1000",
        "# Escape=`\nFROM alpine\nUSER 1000",
        "FROM alpine\nUSER 1000\nFROM alpine\nRUN true\nUSER 1000",
        "FROM $BASE\nUSER 1000",
        "FROM alpine\nUSER 1000\nRUN --security=insecure true",
    ] {
        assert!(dockerfile_policy(bad, true, None).is_err(), "{bad}");
    }
    assert!(!nonroot_user("root"));
    assert!(!nonroot_user("0000"));
    assert!(nonroot_user("1001:1002"));
}

#[test]
fn a_build_target_judges_only_the_stage_it_builds() {
    let text = "FROM alpine:3.21 AS web\nUSER 1001\nFROM debian:12 AS central\nUSER 1002\nFROM busybox AS cell\nRUN true\n";
    assert_eq!(
        dockerfile_policy(text, false, Some("web")).unwrap(),
        vec!["alpine:3.21"]
    );
    assert_eq!(
        dockerfile_policy(text, false, Some("CENTRAL")).unwrap(),
        vec!["debian:12"]
    );
    assert!(dockerfile_policy(text, false, None).is_err());
    let guarded = "FROM alpine AS web\nUSER 1001\nRUN true\nFROM alpine\nRUN --network=none true\nUSER 1002\n";
    assert!(dockerfile_policy(guarded, true, Some("web")).is_ok());
    assert!(dockerfile_policy(text, false, Some("cell")).is_err());
    assert!(dockerfile_policy(text, false, Some("missing")).is_err());
    let graph = "FROM alpine:3.21 AS unused\nFROM node:24 AS web\nFROM rust:1 AS build\nCOPY --from=web /a /a\nFROM debian:12 AS app\nCOPY --from=build /b /b\nUSER 1001\nFROM busybox AS later\nRUN true\n";
    assert_eq!(
        dockerfile_policy(graph, false, Some("app")).unwrap(),
        vec!["debian:12", "node:24", "rust:1"]
    );
    let forward = "FROM alpine AS one\nCOPY --from=two /a /a\nUSER 1001\nFROM alpine AS two\n";
    assert!(dockerfile_policy(forward, false, Some("one")).is_err());
    let numbered = "FROM alpine AS unused\nFROM alpine AS build\nFROM alpine AS app\nCOPY --from=1 /a /a\nUSER 1001\n";
    assert!(dockerfile_policy(numbered, false, Some("app")).is_err());
    let same_name = "FROM alpine AS alpine\nUSER 1001\n";
    assert_eq!(
        dockerfile_policy(same_name, false, Some("alpine")).unwrap(),
        vec!["alpine"]
    );
}

#[test]
fn a_build_target_needs_a_stage_name_and_a_dockerfile() {
    let mut source = source("https://example.invalid/repo.git".into());
    source.build_target = Some("cell".into());
    assert!(validate(&source).is_ok());
    source.build_target = Some("bad name".into());
    assert!(validate(&source).is_err());
    source.build_target = Some("cell".into());
    source.compose_path = Some("compose.yaml".into());
    assert!(validate(&source).is_err());
}

#[test]
fn a_plain_build_runs_steps_as_any_user_and_ends_on_a_nonroot_one() {
    let rails = "FROM ruby:3.3 AS build\nRUN apt-get update && apt-get install -y build-essential\nUSER app\nRUN bundle install\nFROM ruby:3.3\nUSER root\nRUN useradd -u 1000 rails\nUSER 1000:1000\nCMD [\"rails\", \"server\"]\n";
    assert_eq!(
        dockerfile_policy(rails, false, None).unwrap(),
        vec!["ruby:3.3"]
    );
    assert!(
        dockerfile_policy(rails, true, None).is_err(),
        "the guard still refuses root steps"
    );
    for bad in [
        // The running container's identity is not the build's: still non-root.
        "FROM alpine\nRUN true",
        "FROM alpine\nUSER 1000\nUSER root",
        "FROM alpine\nUSER app",
        "FROM alpine\nUSER 1000\nFROM alpine\nRUN true",
        "FROM alpine\nRUN --security=insecure true\nUSER 1000",
        "FROM alpine\nRUN <<EOF\ntrue\nEOF\nUSER 1000",
        "FROM alpine\nUSER 1000\nONBUILD RUN true",
        "# syntax=custom/frontend\nFROM alpine\nUSER 1000",
    ] {
        assert!(dockerfile_policy(bad, false, None).is_err(), "{bad}");
    }
}

#[test]
fn credentials_remain_private_and_metadata_has_no_values() {
    let workspace = workspace();
    let metadata = save_credential(
        &workspace.0,
        CredentialRequest {
            kind: CredentialKind::Git,
            username: Some("fixture".into()),
            value: "synthetic-token".into(),
            server: None,
        },
    )
    .unwrap();
    assert_eq!(
        std::fs::metadata(workspace.0.join("credentials"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    let path = workspace.0.join("credentials").join(&metadata.id);
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let response = serde_json::to_string(&list_credentials(&workspace.0).unwrap()).unwrap();
    assert!(!response.contains("synthetic-token"));
    assert!(!response.contains("fixture"));
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(load_credential(&workspace.0, &metadata.id).is_err());
    assert!(load_credential(&workspace.0, "../outside").is_err());
}

#[test]
fn checkout_paths_reject_escapes_and_symlinks() {
    let workspace = workspace();
    std::fs::create_dir(workspace.0.join("inside")).unwrap();
    std::fs::write(
        workspace.0.join("inside/Dockerfile"),
        "FROM scratch\nUSER 1000\n",
    )
    .unwrap();
    assert!(contained_path(&workspace.0, "inside/Dockerfile").is_ok());
    assert!(contained_path(&workspace.0, "../outside").is_err());
    assert!(contained_path(&workspace.0, "/etc/passwd").is_err());
    std::os::unix::fs::symlink("inside", workspace.0.join("alias")).unwrap();
    assert!(contained_path(&workspace.0, "alias/Dockerfile").is_err());
    assert!(check_tree(&workspace.0).is_err());
    let mut input = source("https://example.invalid/repo.git".into());
    assert!(validate(&input).is_ok());
    input
        .build_args
        .insert("BUILDKIT_SYNTAX".into(), "custom/frontend".into());
    assert!(validate(&input).is_err());
    input.build_args.clear();
    for repository in [
        "file:///tmp/repo",
        "https://user:token@example.invalid/repo",
        "https://example.invalid/repo?token=synthetic",
        "ssh://example.invalid/repo",
        "http://example.invalid/repo#token",
    ] {
        input.repository = repository.into();
        assert!(validate(&input).is_err());
    }
}

fn git(path: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(path)
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// The same HTTP Git transport the API accepts, backed by Git's smart
/// protocol. The fixture has no Host paths in its Application request.
async fn fixture_server(root: PathBuf) -> (String, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let root = root.clone();
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buffer = [0u8; 4096];
                let header_end = loop {
                    let count = socket.read(&mut buffer).await.unwrap();
                    if count == 0 {
                        return;
                    }
                    request.extend_from_slice(&buffer[..count]);
                    if let Some(index) = request.windows(4).position(|window| window == b"\r\n\r\n")
                    {
                        break index + 4;
                    }
                };
                let header = String::from_utf8_lossy(&request[..header_end]).into_owned();
                let first: Vec<_> = header.lines().next().unwrap().split_whitespace().collect();
                let (path, query) = first[1].split_once('?').unwrap_or((first[1], ""));
                let field = |name: &str| {
                    header
                        .lines()
                        .filter_map(|line| line.split_once(':'))
                        .find(|(key, _)| key.eq_ignore_ascii_case(name))
                        .map(|(_, value)| value.trim())
                        .unwrap_or("")
                        .to_owned()
                };
                let length: usize = field("content-length").parse().unwrap_or_default();
                while request.len() - header_end < length {
                    let count = socket.read(&mut buffer).await.unwrap();
                    if count == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..count]);
                }
                let mut command = Command::new("git");
                command
                    .arg("http-backend")
                    .env("GIT_PROJECT_ROOT", root)
                    .env("GIT_HTTP_EXPORT_ALL", "1")
                    .env("PATH_INFO", path)
                    .env("QUERY_STRING", query)
                    .env("REQUEST_METHOD", first[0])
                    .env("CONTENT_TYPE", field("content-type"))
                    .env("CONTENT_LENGTH", length.to_string())
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::null());
                let mut child = command.spawn().unwrap();
                use std::io::Write;
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(&request[header_end..])
                    .unwrap();
                let output = child.wait_with_output().unwrap();
                let split = output
                    .stdout
                    .windows(4)
                    .position(|window| window == b"\r\n\r\n")
                    .unwrap();
                let headers = String::from_utf8_lossy(&output.stdout[..split]);
                let status = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("Status: "))
                    .unwrap_or("200 OK");
                let headers = headers
                    .lines()
                    .filter(|line| !line.starts_with("Status:"))
                    .collect::<Vec<_>>()
                    .join("\r\n");
                let response = format!(
                    "HTTP/1.1 {status}\r\n{headers}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                    output.stdout.len() - split - 4
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                socket.write_all(&output.stdout[split + 4..]).await.unwrap();
            });
        }
    });
    (format!("http://{address}/repo/.git"), server)
}

#[tokio::test]
async fn git_builds_pin_revision_and_materialize_compose_inputs() {
    let workspace = workspace();
    let repo = workspace.0.join("repo");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    std::fs::write(
        repo.join("Dockerfile"),
        "FROM alpine:3.21\nUSER 1001\nRUN echo fixture\nCMD [\"sleep\", \"infinity\"]\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("app.env"),
        "FIXTURE=from-file\nLITERAL='$HOME'\nOVERRIDE=from-file\n",
    )
    .unwrap();
    std::fs::write(repo.join("compose.yaml"), "services:\n  web:\n    build:\n      context: .\n      args:\n        ORDINARY: value\n    env_file: app.env\n    environment:\n      OVERRIDE: from-compose\n    ports:\n      - '8080'\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "fixture first"]);
    let first = git(&repo, &["rev-parse", "HEAD"]);
    let (repository, server) = fixture_server(workspace.0.clone()).await;
    let probe = tokio::process::Command::new("git")
        .args(["ls-remote", &repository])
        .output()
        .await
        .unwrap();
    assert!(
        probe.status.success(),
        "{}",
        String::from_utf8_lossy(&probe.stderr)
    );
    let source = source(repository);
    let docker = FakeDocker::new();
    let storage = workspace.0.join("private");
    let built = build(
        &storage,
        "fixture-app",
        &source,
        None,
        &docker,
        Default::default(),
    )
    .await
    .unwrap();
    assert_eq!(built.build.revision, first);
    assert!(built.image.starts_with("sha256:"));
    std::fs::write(repo.join("second"), "new revision").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "fixture second"]);
    let second = git(&repo, &["rev-parse", "HEAD"]);
    assert_ne!(first, second);
    assert_eq!(
        build(
            &storage,
            "fixture-app",
            &source,
            Some(&first),
            &docker,
            Default::default()
        )
        .await
        .unwrap()
        .build
        .revision,
        first
    );
    assert_eq!(
        build(
            &storage,
            "fixture-app",
            &source,
            None,
            &docker,
            Default::default()
        )
        .await
        .unwrap()
        .build
        .revision,
        second
    );
    let mut compose_source = source.clone();
    compose_source.compose_path = Some("compose.yaml".into());
    let built = build(
        &storage,
        "fixture-compose",
        &compose_source,
        Some(&first),
        &docker,
        Default::default(),
    )
    .await
    .unwrap();
    let compose = built.compose.unwrap();
    assert!(!compose.contains("env_file:"));
    assert!(!compose.contains("build:"));
    assert!(compose.contains("OVERRIDE: from-compose"));
    assert!(compose.contains("LITERAL: $$HOME"));
    assert!(compose.contains("sha256:"));
    assert!(std::fs::read_dir(&storage).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("work-")
    }));
    server.abort();
}

#[tokio::test]
async fn compose_rejects_build_and_env_file_escapes_root_and_host_mounts() {
    let workspace = workspace();
    std::fs::write(workspace.0.join("Dockerfile"), "FROM scratch\nUSER 1001\n").unwrap();
    let docker = FakeDocker::new();
    for text in [
        "services:\n  web:\n    build: ../outside\n",
        "services:\n  web:\n    image: alpine\n    user: '1001'\n    env_file: /etc/passwd\n",
        "services:\n  web:\n    build: .\n    user: root\n",
        "services:\n  web:\n    build:\n      context: .\n      args:\n        BUILDKIT_SYNTAX: custom/frontend\n",
        "services:\n  web:\n    image: alpine\n",
        "services:\n  web:\n    image: alpine\n    user: '1001'\n    volumes:\n      - /etc:/fixture:ro\n",
    ] {
        std::fs::write(workspace.0.join("compose.yaml"), text).unwrap();
        let mut images = BTreeMap::new();
        let metadata = GitMetadata {
            commit: "0123456789012345678901234567890123456789".into(),
            branch: None,
            tag: None,
        };
        assert!(
            materialize::compose(
                &workspace.0,
                "compose.yaml",
                &source("https://example.invalid/repo.git".into()),
                "fixture",
                &metadata,
                &BTreeMap::new(),
                None,
                &crate::redaction::Secrets::default(),
                &docker,
                Default::default(),
                &mut images
            )
            .await
            .is_err(),
            "{text}"
        );
    }
}

#[tokio::test]
async fn inspection_reads_a_commit_without_returning_manifest_values() {
    let workspace = workspace();
    let repo = workspace.0.join("repo");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    std::fs::write(
        repo.join("Dockerfile"),
        "FROM alpine\nUSER 1001\nEXPOSE 8080 5353/udp\n",
    )
    .unwrap();
    std::fs::write(repo.join("compose.yaml"), "services:\n  web:\n    build: .\n    ports:\n      - '127.0.0.1:8081:8080'\n    environment:\n      TOKEN: synthetic-never-returned\n  worker:\n    image: alpine\n    user: '1001'\n    expose: [9000]\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "fixture inspection"]);
    let revision = git(&repo, &["rev-parse", "HEAD"]);
    let (repository, server) = fixture_server(workspace.0.clone()).await;
    let mut selected = source(repository);
    selected.git_ref = "HEAD".into();
    let storage = workspace.0.join("private");
    let inspected = inspection::inspect(&storage, &selected, None)
        .await
        .unwrap();
    assert_eq!(inspected.revision, revision);
    assert_eq!(inspected.git_ref, "HEAD");
    assert_eq!(
        inspected
            .build_files
            .iter()
            .map(|file| file.path.as_str())
            .collect::<Vec<_>>(),
        vec!["Dockerfile", "compose.yaml"]
    );
    assert_eq!(inspected.ports, vec![8080]);
    assert_eq!(
        inspected.services,
        vec![
            inspection::Service {
                name: "web".into(),
                ports: vec![8080]
            },
            inspection::Service {
                name: "worker".into(),
                ports: vec![9000]
            },
        ]
    );
    assert!(
        !serde_json::to_string(&inspected)
            .unwrap()
            .contains("synthetic-never-returned")
    );
    assert!(std::fs::read_dir(&storage).unwrap().next().is_none());

    selected.compose_path = Some("compose.yaml".into());
    let compose = inspection::inspect(&storage, &selected, None)
        .await
        .unwrap();
    assert_eq!(compose.ports, vec![8080, 9000]);

    selected.compose_path = Some("../outside".into());
    assert!(
        inspection::inspect(&storage, &selected, None)
            .await
            .is_err()
    );
    selected.compose_path = None;
    std::fs::write(
        repo.join("compose.yaml"),
        "services:\n  web:\n    build: ../outside\n",
    )
    .unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "fixture unselected compose"]);
    assert!(
        inspection::inspect(&storage, &selected, None).await.is_ok(),
        "an unselected Compose build does not change Dockerfile inspection"
    );
    selected.compose_path = Some("compose.yaml".into());
    assert!(
        inspection::inspect(&storage, &selected, None)
            .await
            .is_err()
    );
    selected.compose_path = None;
    std::os::unix::fs::symlink("Dockerfile", repo.join("alias")).unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "fixture symlink"]);
    assert!(
        inspection::inspect(&storage, &selected, None)
            .await
            .is_err()
    );
    assert!(std::fs::read_dir(&storage).unwrap().next().is_none());
    server.abort();
}

#[tokio::test]
async fn inspection_lists_the_commits_since_a_deployed_one() {
    let workspace = workspace();
    let repo = workspace.0.join("repo");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    std::fs::write(repo.join("Dockerfile"), "FROM alpine\nUSER 1001\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "deployed"]);
    let deployed = git(&repo, &["rev-parse", "HEAD"]);
    for subject in ["first change", "second change"] {
        std::fs::write(repo.join("notes"), subject).unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-m", subject]);
    }
    let (repository, server) = fixture_server(workspace.0.clone()).await;
    let mut selected = source(repository);
    selected.git_ref = "HEAD".into();
    let storage = workspace.0.join("private");

    let inspected = inspection::inspect(&storage, &selected, Some(&deployed))
        .await
        .unwrap();
    let history = inspected.history.unwrap();
    assert!(history.complete);
    assert_eq!(
        history
            .commits
            .iter()
            .map(|commit| commit.subject.as_str())
            .collect::<Vec<_>>(),
        ["second change", "first change"]
    );
    assert_eq!(history.commits[0].revision, inspected.revision);

    // Nothing asked, nothing listed; a deployed commit not in reach is not complete.
    assert!(
        inspection::inspect(&storage, &selected, None)
            .await
            .unwrap()
            .history
            .is_none()
    );
    let unknown = inspection::inspect(&storage, &selected, Some(&"0".repeat(40)))
        .await
        .unwrap()
        .history
        .unwrap();
    assert!(!unknown.complete);
    assert_eq!(unknown.commits.len(), 3);
    assert!(std::fs::read_dir(&storage).unwrap().next().is_none());
    server.abort();
}

#[tokio::test]
async fn git_metadata_resolves_head_branches_tags_shas_and_ambiguities() {
    let workspace = workspace();
    let bare = workspace.0.join("repo.git");
    std::fs::create_dir(&bare).unwrap();
    git(&bare, &["init", "--bare", "-b", "main"]);
    let work = workspace.0.join("work");
    std::fs::create_dir(&work).unwrap();
    git(&work, &["init", "-b", "main"]);
    std::fs::write(work.join("Dockerfile"), "FROM alpine:3.21\nUSER 1001\n").unwrap();
    git(&work, &["add", "."]);
    git(&work, &["commit", "-m", "c1"]);
    let c1 = git(&work, &["rev-parse", "HEAD"]);
    git(&work, &["tag", "v1.0.0"]);
    git(&work, &["tag", "-a", "v1.1.0", "-m", "annotated v1.1.0"]);
    git(&work, &["branch", "rel-both"]);

    std::fs::write(work.join("file"), "c2").unwrap();
    git(&work, &["add", "."]);
    git(&work, &["commit", "-m", "c2"]);
    let c2 = git(&work, &["rev-parse", "HEAD"]);
    git(&work, &["tag", "same"]);

    std::fs::write(work.join("file"), "c3").unwrap();
    git(&work, &["add", "."]);
    git(&work, &["commit", "-m", "c3"]);
    let c3 = git(&work, &["rev-parse", "HEAD"]);
    git(&work, &["tag", "v2.0.0"]);
    git(&work, &["branch", "rel-light"]);
    git(&work, &["branch", "same"]);

    std::fs::write(work.join("file"), "c4").unwrap();
    git(&work, &["add", "."]);
    git(&work, &["commit", "-m", "c4"]);
    let c4 = git(&work, &["rev-parse", "HEAD"]);
    git(&work, &["tag", "-a", "v2.1.0", "-m", "annotated v2.1.0"]);
    git(&work, &["branch", "rel-ann"]);

    std::fs::write(work.join("file"), "c5").unwrap();
    git(&work, &["add", "."]);
    git(&work, &["commit", "-m", "c5"]);
    let c5 = git(&work, &["rev-parse", "HEAD"]);

    git(&work, &["checkout", "-b", "both"]);
    std::fs::write(work.join("file"), "c6").unwrap();
    git(&work, &["add", "."]);
    git(&work, &["commit", "-m", "c6"]);
    let c6 = git(&work, &["rev-parse", "HEAD"]);
    git(&work, &["tag", "both"]);

    git(&work, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&work, &["push", "origin", "--all"]);
    git(&work, &["push", "origin", "--tags"]);

    let (base_url, server) = fixture_server(workspace.0.clone()).await;
    let repository = base_url.replace("/repo/.git", "/repo.git");
    let storage = workspace.0.join("private");

    let run_build = |git_ref: &str, pinned: Option<&str>| {
        let repository = repository.clone();
        let storage = storage.clone();
        let git_ref = git_ref.to_owned();
        let pinned = pinned.map(str::to_owned);
        async move {
            let docker = FakeDocker::new();
            let mut input = source(repository);
            input.git_ref = git_ref;
            build(
                &storage,
                "meta-app",
                &input,
                pinned.as_deref(),
                &docker,
                Default::default(),
            )
            .await
            .unwrap();
            let args = docker.source_build_args.lock().unwrap().pop().unwrap();
            assert!(!args.contains_key("SOURCE_COMMIT"));
            args
        }
    };

    let head = run_build("HEAD", None).await;
    assert_eq!(
        head.get("SELF_HOST_GIT_COMMIT").map(String::as_str),
        Some(c5.as_str())
    );
    assert_eq!(
        head.get("SELF_HOST_GIT_BRANCH").map(String::as_str),
        Some("main")
    );
    assert!(!head.contains_key("SELF_HOST_GIT_TAG"));

    for branch_ref in ["main", "refs/heads/main"] {
        let args = run_build(branch_ref, None).await;
        assert_eq!(
            args.get("SELF_HOST_GIT_COMMIT").map(String::as_str),
            Some(c5.as_str())
        );
        assert_eq!(
            args.get("SELF_HOST_GIT_BRANCH").map(String::as_str),
            Some("main")
        );
        assert!(!args.contains_key("SELF_HOST_GIT_TAG"));
    }

    for tag_ref in ["v1.0.0", "refs/tags/v1.0.0"] {
        let args = run_build(tag_ref, None).await;
        assert_eq!(
            args.get("SELF_HOST_GIT_COMMIT").map(String::as_str),
            Some(c1.as_str())
        );
        assert!(!args.contains_key("SELF_HOST_GIT_BRANCH"));
        assert_eq!(
            args.get("SELF_HOST_GIT_TAG").map(String::as_str),
            Some("v1.0.0")
        );
    }

    for tag_ref in ["v2.1.0", "refs/tags/v2.1.0"] {
        let args = run_build(tag_ref, None).await;
        assert_eq!(
            args.get("SELF_HOST_GIT_COMMIT").map(String::as_str),
            Some(c4.as_str())
        );
        assert!(!args.contains_key("SELF_HOST_GIT_BRANCH"));
        assert_eq!(
            args.get("SELF_HOST_GIT_TAG").map(String::as_str),
            Some("v2.1.0")
        );
    }

    let rel_light = run_build("rel-light", None).await;
    assert_eq!(
        rel_light.get("SELF_HOST_GIT_COMMIT").map(String::as_str),
        Some(c3.as_str())
    );
    assert_eq!(
        rel_light.get("SELF_HOST_GIT_BRANCH").map(String::as_str),
        Some("rel-light")
    );
    assert_eq!(
        rel_light.get("SELF_HOST_GIT_TAG").map(String::as_str),
        Some("v2.0.0")
    );

    let rel_ann = run_build("rel-ann", None).await;
    assert_eq!(
        rel_ann.get("SELF_HOST_GIT_COMMIT").map(String::as_str),
        Some(c4.as_str())
    );
    assert_eq!(
        rel_ann.get("SELF_HOST_GIT_BRANCH").map(String::as_str),
        Some("rel-ann")
    );
    assert_eq!(
        rel_ann.get("SELF_HOST_GIT_TAG").map(String::as_str),
        Some("v2.1.0")
    );

    let rel_both = run_build("rel-both", None).await;
    assert_eq!(
        rel_both.get("SELF_HOST_GIT_COMMIT").map(String::as_str),
        Some(c1.as_str())
    );
    assert_eq!(
        rel_both.get("SELF_HOST_GIT_BRANCH").map(String::as_str),
        Some("rel-both")
    );
    assert_eq!(
        rel_both.get("SELF_HOST_GIT_TAG").map(String::as_str),
        Some("v1.1.0")
    );

    let raw_sha = run_build(&c5, None).await;
    assert_eq!(
        raw_sha.get("SELF_HOST_GIT_COMMIT").map(String::as_str),
        Some(c5.as_str())
    );
    assert!(!raw_sha.contains_key("SELF_HOST_GIT_BRANCH"));
    assert!(!raw_sha.contains_key("SELF_HOST_GIT_TAG"));

    let same_unqualified = run_build("same", None).await;
    assert_eq!(
        same_unqualified
            .get("SELF_HOST_GIT_COMMIT")
            .map(String::as_str),
        Some(c2.as_str())
    );
    assert!(!same_unqualified.contains_key("SELF_HOST_GIT_BRANCH"));
    assert_eq!(
        same_unqualified
            .get("SELF_HOST_GIT_TAG")
            .map(String::as_str),
        Some("same")
    );

    let same_branch = run_build("refs/heads/same", None).await;
    assert_eq!(
        same_branch.get("SELF_HOST_GIT_COMMIT").map(String::as_str),
        Some(c3.as_str())
    );
    assert_eq!(
        same_branch.get("SELF_HOST_GIT_BRANCH").map(String::as_str),
        Some("same")
    );
    assert_eq!(
        same_branch.get("SELF_HOST_GIT_TAG").map(String::as_str),
        Some("v2.0.0")
    );

    let both_same_commit = run_build("both", None).await;
    assert_eq!(
        both_same_commit
            .get("SELF_HOST_GIT_COMMIT")
            .map(String::as_str),
        Some(c6.as_str())
    );
    assert_eq!(
        both_same_commit
            .get("SELF_HOST_GIT_BRANCH")
            .map(String::as_str),
        Some("both")
    );
    assert_eq!(
        both_same_commit
            .get("SELF_HOST_GIT_TAG")
            .map(String::as_str),
        Some("both")
    );

    for tag_ref in ["v2.1.0", "refs/tags/v2.1.0"] {
        let mismatched = run_build(tag_ref, Some(&c5)).await;
        assert_eq!(
            mismatched.get("SELF_HOST_GIT_COMMIT").map(String::as_str),
            Some(c5.as_str())
        );
        assert!(!mismatched.contains_key("SELF_HOST_GIT_BRANCH"));
        assert!(!mismatched.contains_key("SELF_HOST_GIT_TAG"));
    }

    let mut native_input = source(repository);
    native_input.git_ref = "rel-ann".into();
    let native = native_checkout(&storage, &native_input, None)
        .await
        .unwrap();
    assert_eq!(native.revision, c4);
    assert_eq!(native.branch.as_deref(), Some("rel-ann"));
    assert_eq!(native.tag.as_deref(), Some("v2.1.0"));
    assert!(native.files.iter().all(|f| !f.path.starts_with(".git")));

    server.abort();
}

#[tokio::test]
async fn git_metadata_build_arg_precedence_and_limit_in_dockerfile_and_compose() {
    let workspace = workspace();
    let repo = workspace.0.join("repo");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    std::fs::write(repo.join("Dockerfile"), "FROM alpine:3.21\nUSER 1001\n").unwrap();
    std::fs::write(
        repo.join("compose.yaml"),
        "services:\n  web:\n    build:\n      context: .\n      args:\n        SELF_HOST_GIT_COMMIT: from-compose\n        SELF_HOST_GIT_BRANCH: from-compose\n",
    )
    .unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "initial"]);
    let commit = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["tag", "-a", "v1.2.3", "-m", "release"]);

    let (repository, server) = fixture_server(workspace.0.clone()).await;
    let storage = workspace.0.join("private");

    let mut dockerfile_source = source(repository.clone());
    for index in 0..128 {
        dockerfile_source
            .build_args
            .insert(format!("USER_ARG_{index}"), format!("val-{index}"));
    }
    let docker = FakeDocker::new();
    build(
        &storage,
        "limit-app",
        &dockerfile_source,
        None,
        &docker,
        Default::default(),
    )
    .await
    .unwrap();
    let args = docker.source_build_args.lock().unwrap().pop().unwrap();
    assert_eq!(args.len(), 131);
    assert_eq!(
        args.get("SELF_HOST_GIT_COMMIT").map(String::as_str),
        Some(commit.as_str())
    );
    assert_eq!(
        args.get("SELF_HOST_GIT_BRANCH").map(String::as_str),
        Some("main")
    );
    assert_eq!(
        args.get("SELF_HOST_GIT_TAG").map(String::as_str),
        Some("v1.2.3")
    );

    let mut override_source = source(repository.clone());
    override_source
        .build_args
        .insert("SELF_HOST_GIT_COMMIT".into(), "from-user".into());
    override_source
        .build_args
        .insert("SELF_HOST_GIT_TAG".into(), "custom-tag".into());
    let docker = FakeDocker::new();
    build(
        &storage,
        "override-app",
        &override_source,
        None,
        &docker,
        Default::default(),
    )
    .await
    .unwrap();
    let args = docker.source_build_args.lock().unwrap().pop().unwrap();
    assert_eq!(
        args.get("SELF_HOST_GIT_COMMIT").map(String::as_str),
        Some("from-user")
    );
    assert_eq!(
        args.get("SELF_HOST_GIT_BRANCH").map(String::as_str),
        Some("main")
    );
    assert_eq!(
        args.get("SELF_HOST_GIT_TAG").map(String::as_str),
        Some("custom-tag")
    );

    let mut compose_source = source(repository);
    compose_source.compose_path = Some("compose.yaml".into());
    compose_source
        .build_args
        .insert("SELF_HOST_GIT_COMMIT".into(), "from-user".into());
    let docker = FakeDocker::new();
    build(
        &storage,
        "compose-app",
        &compose_source,
        None,
        &docker,
        Default::default(),
    )
    .await
    .unwrap();
    let args = docker.source_build_args.lock().unwrap().pop().unwrap();
    assert_eq!(
        args.get("SELF_HOST_GIT_COMMIT").map(String::as_str),
        Some("from-user")
    );
    assert_eq!(
        args.get("SELF_HOST_GIT_BRANCH").map(String::as_str),
        Some("from-compose")
    );
    assert_eq!(
        args.get("SELF_HOST_GIT_TAG").map(String::as_str),
        Some("v1.2.3")
    );

    let compose_dir = workspace.0.join("compose-limit");
    std::fs::create_dir(&compose_dir).unwrap();
    std::fs::write(
        compose_dir.join("Dockerfile"),
        "FROM alpine:3.21\nUSER 1001\n",
    )
    .unwrap();
    let mut compose_yaml =
        String::from("services:\n  web:\n    build:\n      context: .\n      args:\n");
    for index in 0..64 {
        compose_yaml.push_str(&format!("        COMPOSE_ARG_{index}: v{index}\n"));
    }
    std::fs::write(compose_dir.join("compose.yaml"), &compose_yaml).unwrap();
    let mut limit_source = source("https://example.invalid/repo.git".into());
    for index in 0..64 {
        limit_source
            .build_args
            .insert(format!("USER_ARG_{index}"), format!("u{index}"));
    }
    let metadata = GitMetadata {
        commit: commit.clone(),
        branch: Some("main".into()),
        tag: Some("v1.2.3".into()),
    };
    let docker = FakeDocker::new();
    let mut images = BTreeMap::new();
    materialize::compose(
        &compose_dir,
        "compose.yaml",
        &limit_source,
        "compose-limit",
        &metadata,
        &BTreeMap::new(),
        None,
        &crate::redaction::Secrets::default(),
        &docker,
        Default::default(),
        &mut images,
    )
    .await
    .unwrap();
    let args = docker.source_build_args.lock().unwrap().pop().unwrap();
    assert_eq!(args.len(), 131);
    assert_eq!(
        args.get("SELF_HOST_GIT_COMMIT").map(String::as_str),
        Some(commit.as_str())
    );
    assert_eq!(
        args.get("SELF_HOST_GIT_BRANCH").map(String::as_str),
        Some("main")
    );
    assert_eq!(
        args.get("SELF_HOST_GIT_TAG").map(String::as_str),
        Some("v1.2.3")
    );

    limit_source
        .build_args
        .insert("EXTRA_ARG_129".into(), "overflow".into());
    let mut images = BTreeMap::new();
    assert!(
        materialize::compose(
            &compose_dir,
            "compose.yaml",
            &limit_source,
            "compose-limit",
            &metadata,
            &BTreeMap::new(),
            None,
            &crate::redaction::Secrets::default(),
            &docker,
            Default::default(),
            &mut images,
        )
        .await
        .is_err()
    );

    server.abort();
}

#[test]
fn a_build_timeout_must_be_between_a_minute_and_six_hours() {
    let mut source = source("https://example.invalid/repo.git".into());
    source.build_timeout = Some("45m".into());
    assert!(validate(&source).is_ok());
    for text in ["0", "0m", "30s", "7h", "soon"] {
        source.build_timeout = Some(text.into());
        assert!(validate(&source).is_err(), "{text}");
    }
}

#[tokio::test]
async fn the_application_build_timeout_wins_and_images_keep_the_platform_limit() {
    let workspace = workspace();
    let repo = workspace.0.join("repo");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    std::fs::write(repo.join("Dockerfile"), "FROM alpine:3.21\nUSER 1001\n").unwrap();
    std::fs::write(
        repo.join("compose.yaml"),
        "services:\n  web:\n    build: .\n  cache:\n    image: redis:7\n    user: \"1001\"\n",
    )
    .unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "initial"]);
    let (repository, server) = fixture_server(workspace.0.clone()).await;
    let storage = workspace.0.join("private");
    let minutes = |value: u64| std::time::Duration::from_secs(value * 60);
    let platform = crate::settings::SourceTimeouts {
        build: minutes(20),
        image: minutes(3),
    };

    let mut input = source(repository);
    let docker = FakeDocker::new();
    build(&storage, "platform-app", &input, None, &docker, platform)
        .await
        .unwrap();
    assert_eq!(
        *docker.source_timeouts.lock().unwrap(),
        [("build", minutes(20)), ("image", minutes(3))]
    );

    input.build_timeout = Some("45m".into());
    let docker = FakeDocker::new();
    build(&storage, "override-app", &input, None, &docker, platform)
        .await
        .unwrap();
    assert_eq!(
        *docker.source_timeouts.lock().unwrap(),
        [("build", minutes(45)), ("image", minutes(3))]
    );

    input.compose_path = Some("compose.yaml".into());
    let docker = FakeDocker::new();
    build(&storage, "compose-app", &input, None, &docker, platform)
        .await
        .unwrap();
    let mut limits = docker.source_timeouts.lock().unwrap().clone();
    limits.sort();
    assert_eq!(
        limits,
        [
            ("build", minutes(45)),
            ("image", minutes(3)),
            ("pull", minutes(3))
        ]
    );
    server.abort();
}
