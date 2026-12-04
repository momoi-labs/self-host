use std::path::Path;

use anyhow::Context as _;
use clap::Subcommand;
use reqwest::Method;
use self_host::file_store::FileStateStore;
use self_host::store::StateStore;
use self_host::tls;
use serde_json::{Value, json};

use super::Api;

#[derive(Subcommand)]
pub enum CertificatesCommand {
    /// Issue a new P-384 LAN certificate under the same CA while the Platform
    /// is stopped. The previous files are copied aside first.
    RotateLan {
        /// Also replace the LAN CA. Every device that trusts the old CA must
        /// run 'self-host trust-ca' again.
        #[arg(long)]
        include_ca: bool,
        /// Print what would change and write nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Renew public certificates on the daemon's next reconcile, within a
    /// minute. The current certificates keep serving until then.
    Renew {
        /// Only this Hostname (default: every managed public Hostname)
        #[arg(long)]
        hostname: Option<String>,
    },
}

pub async fn run(command: CertificatesCommand) -> anyhow::Result<()> {
    match command {
        CertificatesCommand::RotateLan {
            include_ca,
            dry_run,
        } => {
            rotate_lan(
                &self_host::file_store::state_dir(),
                &tls::certs_dir(),
                include_ca,
                dry_run,
            )
            .await
        }
        CertificatesCommand::Renew { hostname } => renew(hostname).await,
    }
}

async fn rotate_lan(
    state: &Path,
    certs: &Path,
    include_ca: bool,
    dry_run: bool,
) -> anyhow::Result<()> {
    if !state.join(self_host::file_store::DB_FILE).exists() {
        anyhow::bail!("the Platform is not initialized; run 'self-host init'");
    }
    let store = if dry_run {
        FileStateStore::read_only(state)?
    } else {
        FileStateStore::open(state)
            .context("stop the Platform before rotating the LAN certificates")?
    };
    let suffix = store
        .get_state("dns_suffix")
        .await?
        .context("the Platform is not initialized; run 'self-host init'")?;
    tls::check_certificates_for_serve_in(certs, &suffix)?;
    let current = tls::ca_sha256_fingerprint_in(certs)?;
    println!("Rotate the LAN certificates in {}:", certs.display());
    println!("  cert.pem, key.pem: new P-384 certificate for *.{suffix} and {suffix}");
    if include_ca {
        println!("  ca.pem, ca-key.pem: new P-384 LAN CA");
    } else {
        println!("  ca.pem, ca-key.pem: unchanged");
    }
    println!("  CA SHA-256: {current}");
    if dry_run {
        println!("Dry run: nothing was written.");
        return Ok(());
    }
    let rotation = tls::rotate_lan_in(certs, &suffix, include_ca)?;
    println!(
        "Copied the previous certificates to {}",
        rotation.backup.display()
    );
    println!("Old CA SHA-256: {}", rotation.old_ca_fingerprint);
    println!("New CA SHA-256: {}", rotation.new_ca_fingerprint);
    println!(
        "To roll back, stop the Platform and copy the four files from {} into {}.",
        rotation.backup.display(),
        certs.display()
    );
    if include_ca {
        println!("Run 'self-host trust-ca' again on every device that trusts the LAN CA.");
    }
    println!("Start the Platform to serve the new certificates.");
    println!(
        "{} holds the previous private keys, including ca-key.pem. Remove it once the new certificates work.",
        rotation.backup.display()
    );
    drop(store);
    Ok(())
}

async fn renew(hostname: Option<String>) -> anyhow::Result<()> {
    let api = Api::connect()?;
    let body = match hostname {
        Some(hostname) => json!({ "hostname": hostname }),
        None => json!({}),
    };
    let queued = api
        .send(
            Method::POST,
            "/certificates/renew",
            Some(body),
            "Renewal request failed",
        )
        .await?;
    let hostnames: Vec<&str> = queued["hostnames"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if hostnames.is_empty() {
        println!("No public certificates to renew.");
        return Ok(());
    }
    println!("Queued for renewal on the next reconcile, within a minute:");
    for hostname in hostnames {
        println!("  {hostname}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    struct Host {
        root: PathBuf,
        state: PathBuf,
        certs: PathBuf,
    }

    impl Host {
        async fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "self-host-rotate-{name}-{}-{}",
                std::process::id(),
                rand::random::<u64>()
            ));
            std::fs::create_dir_all(&root).unwrap();
            let state = root.join("state");
            let certs = root.join("certs");
            FileStateStore::open(&state)
                .unwrap()
                .store_state("dns_suffix", "home.lan")
                .await
                .unwrap();
            tls::generate_certificates_in(&certs, "home.lan").unwrap();
            Self { root, state, certs }
        }

        fn files(&self) -> Vec<Vec<u8>> {
            ["ca.pem", "ca-key.pem", "cert.pem", "key.pem"]
                .iter()
                .map(|name| std::fs::read(self.certs.join(name)).unwrap())
                .collect()
        }

        fn entries(&self) -> usize {
            std::fs::read_dir(&self.root).unwrap().count()
        }
    }

    impl Drop for Host {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[tokio::test]
    async fn a_running_daemon_keeps_the_certificates() {
        let host = Host::new("locked").await;
        let before = host.files();
        let _daemon = FileStateStore::open(&host.state).unwrap();

        let error = rotate_lan(&host.state, &host.certs, true, false)
            .await
            .unwrap_err();

        assert!(
            format!("{error:#}").contains("stop the Platform"),
            "{error:#}"
        );
        assert_eq!(host.files(), before);
        assert_eq!(host.entries(), 2);
    }

    #[tokio::test]
    async fn a_dry_run_writes_nothing_even_beside_a_running_daemon() {
        let host = Host::new("dry-run").await;
        let before = host.files();
        let _daemon = FileStateStore::open(&host.state).unwrap();

        rotate_lan(&host.state, &host.certs, true, true)
            .await
            .unwrap();

        assert_eq!(host.files(), before);
        assert_eq!(host.entries(), 2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_dry_run_refuses_a_symlinked_or_inconsistent_set() {
        let host = Host::new("dry-run-broken").await;
        let outside = host.root.join("key.pem");
        std::fs::rename(host.certs.join("key.pem"), &outside).unwrap();
        std::os::unix::fs::symlink(&outside, host.certs.join("key.pem")).unwrap();

        let symlinked = rotate_lan(&host.state, &host.certs, true, true)
            .await
            .unwrap_err();
        std::fs::remove_file(host.certs.join("key.pem")).unwrap();
        let missing = rotate_lan(&host.state, &host.certs, false, true)
            .await
            .unwrap_err();

        assert!(
            format!("{symlinked:#}").contains("is a symlink"),
            "{symlinked:#}"
        );
        assert!(
            format!("{missing:#}").contains("found 3 of 4"),
            "{missing:#}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_dry_run_leaves_permissions_alone_and_refuses_an_unfinished_rotation() {
        use std::os::unix::fs::PermissionsExt;
        let host = Host::new("dry-run-modes").await;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let set = |path: &Path, mode: u32| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        set(&host.certs, 0o755);
        set(&host.certs.join("ca-key.pem"), 0o644);
        set(&host.certs.join("key.pem"), 0o644);

        rotate_lan(&host.state, &host.certs, true, true)
            .await
            .unwrap();
        let modes = (
            mode(&host.certs),
            mode(&host.certs.join("ca-key.pem")),
            mode(&host.certs.join("key.pem")),
        );
        let marker = host.root.join("certs.rotation-in-progress");
        std::fs::write(&marker, "").unwrap();
        let marked = rotate_lan(&host.state, &host.certs, true, true)
            .await
            .unwrap_err();

        assert_eq!(modes, (0o755, 0o644, 0o644));
        assert!(
            format!("{marked:#}").contains("did not finish"),
            "{marked:#}"
        );
        assert_eq!(mode(&host.certs), 0o755);
    }

    #[tokio::test]
    async fn an_uninitialized_host_is_refused_without_creating_state() {
        let host = Host::new("uninitialized").await;
        std::fs::remove_dir_all(&host.state).unwrap();
        let before = host.files();

        let error = rotate_lan(&host.state, &host.certs, false, false)
            .await
            .unwrap_err();

        assert!(
            format!("{error:#}").contains("not initialized"),
            "{error:#}"
        );
        assert!(!host.state.exists());
        assert_eq!(host.files(), before);
        assert_eq!(host.entries(), 1);
    }

    #[tokio::test]
    async fn a_stopped_platform_rotates_and_keeps_a_backup() {
        let host = Host::new("stopped").await;
        let before = host.files();

        rotate_lan(&host.state, &host.certs, false, false)
            .await
            .unwrap();

        let after = host.files();
        assert_eq!(after[..2], before[..2]);
        assert_ne!(after[2..], before[2..]);
        assert_eq!(host.entries(), 3);
    }
}
