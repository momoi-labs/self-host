use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "self-host-logging-{label}-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn first_stdout_line(args: &[&str], extra_env: &[(&str, &str)]) -> String {
    let dir = TempDir::new("serve");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_self-host"));
    cmd.arg("-D")
        .arg(&dir.0)
        .args(args)
        .env_remove("RUST_LOG")
        .env_remove("SELF_HOST_LOG_FORMAT")
        .env("SELF_HOST_LISTEN", "127.0.0.1:0")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in extra_env {
        cmd.env(k, v);
    }

    let mut child = cmd.spawn().expect("spawn self-host serve");
    let stdout = child.stdout.take().expect("piped stdout");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        if reader.read_line(&mut line).is_ok() && !line.is_empty() {
            let _ = tx.send(line);
        }
    });

    let line = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("timed out waiting for daemon log line on stdout");

    let _ = child.kill();
    let _ = child.wait();
    line
}

#[test]
fn daemon_defaults_to_flat_json_on_stdout() {
    let line = first_stdout_line(&["serve", "--no-dns"], &[]);
    let parsed: serde_json::Value =
        serde_json::from_str(line.trim()).expect("default daemon log must be valid JSON");
    assert!(parsed.get("timestamp").and_then(|v| v.as_str()).is_some());
    assert!(parsed.get("level").and_then(|v| v.as_str()).is_some());
    assert!(parsed.get("target").and_then(|v| v.as_str()).is_some());
    assert!(parsed.get("message").and_then(|v| v.as_str()).is_some());
    assert!(
        parsed.get("fields").is_none(),
        "JSON log must be flat, not nested under `fields`: {parsed}"
    );
}

#[test]
fn daemon_switches_to_pretty_with_flag_and_env() {
    let flag_line = first_stdout_line(&["serve", "--no-dns", "--log-format=pretty"], &[]);
    assert!(
        serde_json::from_str::<serde_json::Value>(flag_line.trim()).is_err(),
        "expected non-JSON output with --log-format=pretty, got: {flag_line}"
    );
    assert!(
        flag_line.contains("INFO") || flag_line.contains("WARN"),
        "expected compact terminal level in pretty output: {flag_line}"
    );

    let env_line = first_stdout_line(
        &["serve", "--no-dns"],
        &[("SELF_HOST_LOG_FORMAT", "pretty")],
    );
    assert!(
        serde_json::from_str::<serde_json::Value>(env_line.trim()).is_err(),
        "expected non-JSON output with SELF_HOST_LOG_FORMAT=pretty, got: {env_line}"
    );
    assert!(
        env_line.contains("INFO") || env_line.contains("WARN"),
        "expected compact terminal level in pretty output: {env_line}"
    );
}

#[test]
fn cli_subcommand_keeps_stdout_clean_of_tracing_logs() {
    let dir = TempDir::new("cli-stdout");
    let state_dir = dir.0.join("state");
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        use self_host::store::StateStore;
        let store = self_host::file_store::FileStateStore::open(&state_dir).unwrap();
        store
            .store_state("api_key", "clean-stdout-key")
            .await
            .unwrap();
    });

    let started = Instant::now();
    let output = Command::new(env!("CARGO_BIN_EXE_self-host"))
        .arg("-D")
        .arg(&dir.0)
        .args(["init", "--show-key"])
        .env("RUST_LOG", "debug")
        .env_remove("SELF_HOST_LOG_FORMAT")
        .output()
        .expect("run self-host init --show-key");

    assert!(
        output.status.success(),
        "init --show-key failed after {:?}: {}",
        started.elapsed(),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "clean-stdout-key"
    );
}
