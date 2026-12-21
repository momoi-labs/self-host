use std::env;
use std::sync::Arc;

use anyhow::Context as _;
use clap::{Parser, Subcommand};
use self_host::bootstrap::{self, BootstrapResult, OPERATOR_API_PORT};
use self_host::config::CliConfig;
use self_host::docker::{CliDocker, DockerRuntime};
use self_host::error::ErrorReport;
use self_host::file_store::{self, FileStateStore};
use self_host::logging::{LOG_FORMAT_ENV, LogFormat, LogOutput};
use self_host::store::StateStore;
use tracing::info;

mod cli;
#[cfg(not(debug_assertions))]
#[path = "../crates/console-assets/embedded.rs"]
mod embedded;

#[derive(Parser)]
#[command(name = "self-host", version, about = "LAN self-host PaaS platform")]
struct Cli {
    /// Keep everything the Platform stores here instead of the default
    /// places, like `postgres -D`. Give it to every command that should act
    /// on this Platform, or set SELF_HOST_DATA_DIR
    #[arg(short = 'D', long, global = true, value_name = "DIR")]
    data_dir: Option<std::path::PathBuf>,
    /// Output format for Platform logs (`json` or `pretty`), or set SELF_HOST_LOG_FORMAT
    #[arg(
        long,
        global = true,
        value_enum,
        default_value_t = LogFormat::Json,
        env = LOG_FORMAT_ENV
    )]
    log_format: LogFormat,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Parser)]
struct ProxyTrust {
    #[arg(
        long,
        env = "SELF_HOST_TRUST_CLOUDFLARE",
        help = "Trust CF-Connecting-IP from Cloudflare networks"
    )]
    trust_cloudflare: bool,
    #[arg(
        long,
        env = "SELF_HOST_TRUSTED_PROXY_CIDRS",
        value_delimiter = ',',
        value_name = "CIDR,...",
        help = "Trust CF-Connecting-IP from these proxy networks"
    )]
    trusted_proxy_cidrs: Vec<self_host::proxy::ProxyCidr>,
}

impl ProxyTrust {
    fn ranges(mut self) -> Vec<self_host::proxy::ProxyCidr> {
        if self.trust_cloudflare {
            self.trusted_proxy_cidrs
                .extend(self_host::proxy::ProxyCidr::cloudflare());
        }
        self.trusted_proxy_cidrs
    }
}

struct ProxyOptions {
    mode: self_host::ConsoleMode,
    trust: ProxyTrust,
}

#[derive(Subcommand)]
enum Command {
    #[cfg(target_os = "macos")]
    #[command(hide = true)]
    NativeControl,
    #[cfg(target_os = "macos")]
    #[command(hide = true)]
    NativeUninstall,
    #[command(hide = true)]
    NativeRun {
        #[arg(long)]
        service: std::path::PathBuf,
    },
    #[command(hide = true)]
    NativeFinish {
        #[arg(long)]
        service: std::path::PathBuf,
        #[cfg(target_os = "macos")]
        #[arg(long)]
        process_group: i32,
    },
    #[command(hide = true)]
    NativeScan {
        #[arg(long)]
        root: std::path::PathBuf,
    },
    #[command(hide = true)]
    NativeSourceBuild,
    #[command(hide = true)]
    NativeWorkerRun {
        #[arg(long)]
        port: u16,
        #[arg(long)]
        variable: Vec<String>,
    },
    /// Bootstrap the platform on this Host
    Init {
        /// DNS suffix for Application Hostnames (default: home.lan)
        #[arg(long, default_value = bootstrap::DEFAULT_DNS_SUFFIX)]
        dns: String,
        /// A LAN address the Platform should also publish, even though it is
        /// off the default gateway's subnet; it is still served only while an
        /// interface actually has it (default: none)
        #[arg(long)]
        host_ip: Option<String>,
        /// Set the initial API key instead of generating one
        #[arg(long, value_parser = parse_init_api_key)]
        api_key: Option<String>,
        /// Print the existing initial API key without bootstrapping
        #[arg(long, conflicts_with_all = ["dns", "host_ip", "api_key"])]
        show_key: bool,
    },
    /// Configure persistent Host DNS on Linux with systemd-resolved
    SetupDns,
    #[command(hide = true)]
    PublicZone {
        #[arg(long)]
        zone: String,
        #[arg(long)]
        email: String,
    },
    /// Move an initialized Host to a new DNS Suffix while the Platform is stopped
    ChangeSuffix {
        /// The new DNS Suffix, for example int.example.com
        suffix: String,
        /// Print every change and write nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove everything the Platform created on this Host: Applications,
    /// their data and images, Virtual machines, native Applications, the data
    /// directory, the CA in the trust store and the host DNS routing
    Uninstall {
        /// Do not ask first
        #[arg(long)]
        force: bool,
    },
    /// Start the platform daemon
    Serve {
        #[command(flatten)]
        trust: ProxyTrust,
        /// How often the daemon samples Docker and folds its own counters,
        /// as `10s`, `1m` or `2h` (default: 10s)
        #[arg(long, value_parser = self_host::metrics::parse_duration, default_value = "10s")]
        monitoring_collect_interval: std::time::Duration,
        /// How much monitoring history to keep in memory, as `30s`, `5m` or
        /// `2h` (default: 5m). It is held in the daemon and never written to
        /// disk, so a longer window costs RAM and nothing else.
        #[arg(long, value_parser = self_host::metrics::parse_duration, default_value = "5m")]
        monitoring_max_age: std::time::Duration,
        /// Serve the API and the console without the DNS server. Names under
        /// the DNS Suffix stop resolving, so reach the Platform on loopback
        /// port 3721 on the Host, or on its tailnet name. For a Host that
        /// already has something on port 53.
        #[arg(long)]
        no_dns: bool,
        /// Disable the web console completely. Console pages, passkey login,
        /// `console.<dns-suffix>`, `admin.<dns-suffix>` and the HTTP `/setup`
        /// page are not served. Applications, the loopback Operator API on
        /// port 3721 and tailnet agent access keep working.
        #[arg(long, conflicts_with = "tailnet_console")]
        no_console: bool,
        /// Serve the console only on this Host's Tailscale name
        /// (`https://<host>.<tailnet>.ts.net`). Disables `console.<dns-suffix>`,
        /// `admin.<dns-suffix>` and the HTTP `/setup` page on the proxy, refuses
        /// non-tailnet peers, and binds passkeys to the tailnet origin
        /// automatically. Requires Tailscale with MagicDNS and HTTPS
        /// certificates enabled.
        #[arg(long, conflicts_with = "no_console")]
        tailnet_console: bool,
        /// How long audit history is kept, as `30d`, `36h` or `90m`. Given
        /// here it pins the value over the console's setting, the way a
        /// command-line option outranks ALTER SYSTEM in PostgreSQL. Without
        /// it the Operator's setting applies, then the default of 30d.
        #[arg(long, value_parser = parse_audit_events_max_age)]
        audit_events_max_age: Option<std::time::Duration>,
        /// The limit on `docker build` for a source Application, from 1m to
        /// 6h. Given here it pins the value over the console's setting; an
        /// Application's own build timeout still wins. Without it the
        /// Operator's setting applies, then the default of 15m.
        #[arg(long, value_parser = parse_build_timeout)]
        build_timeout: Option<std::time::Duration>,
        /// The limit on `docker pull` and `docker image inspect` in a source
        /// build, from 1m to 6h. Given here it pins the value over the
        /// console's setting. Without it the Operator's setting applies, then
        /// the default of 10m.
        #[arg(long, value_parser = parse_image_timeout)]
        image_timeout: Option<std::time::Duration>,
        /// The port the API and the console listen on, on loopback
        /// (default: 3721). SELF_HOST_LISTEN picks the address too.
        #[arg(short, long)]
        port: Option<u16>,
    },
    /// Manage the Operator account that logs in to the console with passkeys
    Account {
        #[command(subcommand)]
        command: AccountCommand,
    },
    /// Manage Applications
    Apps {
        #[command(subcommand)]
        command: AppsCommand,
    },
    /// Manage the hostnames, paths and redirects the proxy answers
    Routes {
        #[command(subcommand)]
        command: cli::routes::RoutesCommand,
    },
    /// Rotate the LAN certificates and renew public ones
    Certificates {
        #[command(subcommand)]
        command: cli::certificates::CertificatesCommand,
    },
    /// Manage Virtual machines
    Vms {
        #[command(subcommand)]
        command: cli::vms::VmsCommand,
    },
    /// Manage PostgreSQL databases and their connections
    Db {
        #[command(subcommand)]
        command: cli::databases::DbCommand,
    },
    /// Stream Application logs
    Logs {
        /// Application name
        app: String,
        /// Optional 1-based slot index for a native Application
        #[arg(long)]
        slot: Option<u32>,
    },
    /// Remove what removed Applications left behind: volumes, directories,
    /// images and deployment history no existing Application uses
    Prune {
        /// Skip confirmation prompt
        #[arg(long)]
        force: bool,
    },
    /// Reset the platform (remove all containers, volumes, and config)
    Reset {
        /// Skip confirmation prompt
        #[arg(long)]
        force: bool,
    },
    /// Install a Platform CA in this machine's trust store
    TrustCa {
        /// Remote Hostname or HTTPS base URL to download the public CA from
        #[arg(long)]
        from: Option<String>,
        /// Expected SHA-256 fingerprint, obtained from the Host by a trusted channel
        #[arg(long, requires = "from")]
        fingerprint: Option<String>,
    },
}

#[derive(Subcommand)]
enum AccountCommand {
    /// Print a one-time setup key that registers a new passkey, for when
    /// every passkey is lost or the DNS Suffix changed. Run it on the Host.
    Recover,
    /// Store the API key this CLI uses, read from standard input. After the
    /// first passkey login the Platform key is retired, so the CLI needs a
    /// Person key of its own.
    UseKey,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
enum AppsCommand {
    /// Deploy an Application from a Docker image or local build path
    Add {
        /// Human-readable Application name
        #[arg(long)]
        name: String,
        /// Docker image reference
        #[arg(long)]
        image: Option<String>,
        /// Local build path (Dockerfile/context directory)
        #[arg(long)]
        path: Option<String>,
        /// A Compose file to run as the Application
        #[arg(long)]
        compose_file: Option<String>,
        /// The Compose service the Hostname routes to (default: the first
        /// one that publishes a port)
        #[arg(long)]
        web_service: Option<String>,
        /// The container port the Hostname routes to (default: the container
        /// side of the web service's first published port)
        #[arg(long)]
        web_port: Option<u16>,
        /// Override the default Application Hostname
        #[arg(long)]
        hostname: Option<String>,
        /// Extra Hostname the Application also answers on (repeatable)
        #[arg(long = "alias")]
        aliases: Vec<String>,
        #[arg(
            long,
            help = "Proxy to a LAN service instead of running one: http:// or https:// and a private IP address"
        )]
        upstream: Option<String>,
        #[arg(
            long,
            requires = "upstream",
            help = "SHA-256 fingerprint of the https upstream's certificate, trusted instead of a CA"
        )]
        pin: Option<String>,
        /// Native process argv (repeatable, e.g. --native-command /bin/sh --native-command -c --native-command '...')
        #[arg(long = "native-command", allow_hyphen_values = true)]
        native_command: Vec<String>,
        /// Working directory relative to the native Application Account home
        #[arg(long, requires = "native_command")]
        working_dir: Option<String>,
        /// Number of parallel native slots (default 1, min 1; > 1 requires --unpublished)
        #[arg(long, requires = "native_command", default_value_t = 1)]
        replicas: u32,
        /// Loopback port on 127.0.0.1 for a published native Application
        #[arg(long, requires = "native_command")]
        native_port: Option<u16>,
        /// Deploy without a Hostname, DNS Record, or proxy route (e.g. a worker)
        #[arg(long)]
        unpublished: bool,
    },
    /// List Applications
    List,
    /// Show an Application's aggregate status and per-slot/service states
    Status {
        /// Application name
        name: String,
        /// Show only this 1-based slot of a native Application
        #[arg(long)]
        slot: Option<u32>,
    },
    /// Scale a native Application's parallel slot count
    Scale {
        /// Application name
        name: String,
        /// Desired number of parallel slots (min 1)
        replicas: u32,
    },
    /// Start a stopped Application (or one native slot)
    Start {
        /// Application name
        name: String,
        /// Optional 1-based slot index for a native Application
        #[arg(long)]
        slot: Option<u32>,
    },
    /// Stop an Application (or one native slot); it stays stopped until started again
    Stop {
        /// Application name
        name: String,
        /// Optional 1-based slot index for a native Application
        #[arg(long)]
        slot: Option<u32>,
    },
    /// Restart an Application's containers or native slots
    Restart {
        /// Application name
        name: String,
        /// Optional 1-based slot index for a native Application
        #[arg(long)]
        slot: Option<u32>,
    },
    /// Remove an Application and clean Docker resources
    Remove {
        /// Application name
        name: String,
    },
    /// Manage Application environment variables
    Env {
        #[command(subcommand)]
        command: EnvCommand,
    },
}

#[derive(Subcommand)]
enum EnvCommand {
    /// Set an environment variable
    Set {
        /// Application name
        app: String,
        /// KEY=value pair
        key_value: String,
    },
    /// Get environment variables
    Get {
        /// Application name
        app: String,
        /// Optional: specific key to get
        key: Option<String>,
    },
    /// Remove an environment variable
    Unset {
        /// Application name
        app: String,
        /// Environment variable key
        key: String,
    },
}

/// A failure the platform reported over HTTP, back as a chain.
///
/// The API answers `{"error": ..., "caused_by": [...]}`. Rebuilding the layers
/// here means a failure on the Host prints exactly like one raised in the CLI,
/// instead of arriving as one line of JSON.
fn api_error(what: &str, status: reqwest::StatusCode, body: &str) -> anyhow::Error {
    let mut report = error_report(body);
    if status == reqwest::StatusCode::UNAUTHORIZED {
        let hint = "Run 'self-host account use-key' with a current key";
        let error = report.error.trim_end_matches('.');
        report.error = if error.is_empty() {
            hint.to_owned()
        } else {
            format!("{error}. {hint}")
        };
    }
    chain_from(report).context(format!("{what} ({status})"))
}

fn error_report(body: &str) -> ErrorReport {
    serde_json::from_str::<ErrorReport>(body).unwrap_or_else(|_| ErrorReport::plain(body.trim()))
}

/// Stacks a report back into an `anyhow` chain, innermost cause first, so
/// `{:?}` renders the layers the platform kept apart.
fn chain_from(report: ErrorReport) -> anyhow::Error {
    let mut causes = report.caused_by.into_iter().rev();

    let Some(innermost) = causes.next() else {
        return anyhow::Error::msg(report.error);
    };

    let mut err = anyhow::Error::msg(innermost);
    for cause in causes {
        err = err.context(cause);
    }
    err.context(report.error)
}

#[tokio::main]
async fn main() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let cli = Cli::parse();

    // uninstall prints its own progress; the runtimes it drives would
    // otherwise interleave their daemon log lines with it. RUST_LOG still
    // wins.
    let level = default_log_level(cli.command.as_ref());
    let output = log_output_for(cli.command.as_ref());
    self_host::logging::init_logging(cli.log_format, level, output);
    if let Some(dir) = cli
        .data_dir
        .clone()
        .or_else(|| env::var_os("SELF_HOST_DATA_DIR").map(Into::into))
        .filter(|dir| !dir.as_os_str().is_empty())
    {
        // Without `..` or symlinks, as the installer resolves it: on macOS the
        // Colima guest has /private/tmp, never /tmp.
        let resolved = std::path::absolute(&dir).map(|dir| resolve_existing(&dir));
        match resolved {
            Ok(dir) => self_host::paths::set_data_dir(dir),
            Err(error) => {
                eprintln!("error: data directory {}: {error}", dir.display());
                std::process::exit(2);
            }
        }
    }

    match cli.command {
        Some(Command::NativeSourceBuild) => native_result(self_host::native::git::build()),
        Some(Command::NativeWorkerRun { port, variable }) => {
            native_result(self_host::native::git::run_worker(port, &variable))
        }
        #[cfg(target_os = "macos")]
        Some(Command::NativeControl) => native_result(self_host::native::macos::control().await),
        #[cfg(target_os = "macos")]
        Some(Command::NativeUninstall) => {
            native_result(self_host::native::macos::uninstall().await)
        }
        #[cfg(target_os = "macos")]
        Some(Command::NativeFinish {
            service,
            process_group,
        }) => native_result(self_host::native::supervision::finish_service(
            &service,
            process_group,
        )),
        Some(Command::NativeRun { service }) => {
            native_result(self_host::native::supervision::run_service(&service))
        }
        #[cfg(not(target_os = "macos"))]
        Some(Command::NativeFinish { service }) => {
            native_result(self_host::native::supervision::finish_service(&service))
        }
        Some(Command::NativeScan { root }) => {
            native_result(self_host::native::supervision::boot_scan(&root))
        }
        Some(Command::Init {
            dns,
            host_ip,
            api_key,
            show_key,
        }) => {
            let result = if show_key {
                read_initial_api_key(file_store::state_dir())
                    .await
                    .map(|key| println!("{key}"))
            } else {
                run_init_command(&dns, host_ip.as_deref(), api_key.as_deref()).await
            };
            if let Err(e) = result {
                eprintln!("Error: {e:?}");
                std::process::exit(1);
            }
        }
        Some(Command::Apps { command }) => {
            if let Err(e) = run_apps_command(command).await {
                eprintln!("Error: {e:?}");
                std::process::exit(1);
            }
        }
        Some(Command::Certificates { command }) => {
            if let Err(e) = cli::certificates::run(command).await {
                eprintln!("Error: {e:?}");
                std::process::exit(1);
            }
        }
        Some(Command::Routes { command }) => {
            if let Err(e) = cli::routes::run(command).await {
                eprintln!("Error: {e:?}");
                std::process::exit(1);
            }
        }
        Some(Command::Vms { command }) => {
            if let Err(e) = cli::vms::run(command).await {
                eprintln!("Error: {e:?}");
                std::process::exit(1);
            }
        }
        Some(Command::Db { command }) => {
            if let Err(e) = cli::databases::run(command).await {
                eprintln!("Error: {e:?}");
                std::process::exit(1);
            }
        }
        Some(Command::Logs { app, slot }) => {
            if let Err(e) = run_logs_command(&app, slot).await {
                eprintln!("Error: {e:?}");
                std::process::exit(1);
            }
        }
        Some(Command::Prune { force }) => {
            if let Err(e) = run_prune_command(force).await {
                eprintln!("Error: {e:?}");
                std::process::exit(1);
            }
        }
        Some(Command::Reset { force }) => {
            if let Err(e) = run_reset_command(force).await {
                eprintln!("Error: {e:?}");
                std::process::exit(1);
            }
        }
        Some(Command::Account { command }) => {
            let result = match command {
                AccountCommand::Recover => run_account_recover_command().await,
                AccountCommand::UseKey => run_account_use_key_command().await,
            };
            if let Err(e) = result {
                eprintln!("Error: {e:?}");
                std::process::exit(1);
            }
        }
        Some(Command::TrustCa { from, fingerprint }) => {
            if let Err(e) = run_trust_ca_command(from.as_deref(), fingerprint.as_deref()).await {
                eprintln!("Error: {e:?}");
                std::process::exit(1);
            }
        }
        Some(Command::SetupDns) => {
            if let Err(e) = run_setup_dns_command().await {
                eprintln!("Error: {e:?}");
                std::process::exit(1);
            }
        }
        Some(Command::PublicZone { zone, email }) => {
            if let Err(e) = run_public_zone_command(zone, email) {
                eprintln!("Error: {e:?}");
                std::process::exit(1);
            }
        }
        Some(Command::ChangeSuffix { suffix, dry_run }) => {
            if let Err(e) = run_change_suffix_command(&suffix, dry_run).await {
                eprintln!("Error: {e:?}");
                std::process::exit(1);
            }
        }
        Some(Command::Uninstall { force }) => {
            if let Err(e) = run_uninstall_command(force).await {
                eprintln!("Error: {e:?}");
                std::process::exit(1);
            }
        }
        Some(Command::Serve {
            trust,
            monitoring_collect_interval,
            monitoring_max_age,
            no_dns,
            no_console,
            tailnet_console,
            audit_events_max_age,
            build_timeout,
            image_timeout,
            port,
        }) => {
            let console_mode = console_mode_from_flags(no_console, tailnet_console);
            // The two flags only mean something together, so they are checked
            // against each other here rather than one value at a time.
            match self_host::metrics::Window::new(monitoring_collect_interval, monitoring_max_age) {
                Ok(window) => {
                    let timeouts = self_host::settings::SourceTimeoutFlags {
                        build: build_timeout,
                        image: image_timeout,
                    };
                    run_server(
                        window,
                        no_dns,
                        ProxyOptions {
                            mode: console_mode,
                            trust,
                        },
                        (audit_events_max_age, timeouts),
                        port,
                    )
                    .await
                }
                Err(error) => {
                    eprintln!("error: {error}");
                    std::process::exit(2);
                }
            }
        }
        None => {
            run_server(
                self_host::metrics::Window::default(),
                false,
                ProxyOptions {
                    mode: self_host::ConsoleMode::Default,
                    trust: ProxyTrust::parse_from(["self-host"]),
                },
                (None, Default::default()),
                None,
            )
            .await;
        }
    }
}

fn default_log_level(command: Option<&Command>) -> &'static str {
    if matches!(command, Some(Command::Uninstall { .. })) {
        "warn"
    } else {
        "info"
    }
}

fn log_output_for(command: Option<&Command>) -> LogOutput {
    match command {
        None | Some(Command::Serve { .. }) => LogOutput::Stdout,
        Some(_) => LogOutput::Stderr,
    }
}

fn native_result(result: anyhow::Result<()>) {
    if let Err(error) = result {
        eprintln!("Error: {error:#}");
        std::process::exit(1);
    }
}

fn run_public_zone_command(zone: String, email: String) -> anyhow::Result<()> {
    let mut token = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut token)
        .context("read the deSEC token from standard input")?;
    let settings = self_host::certificates::AcmeSettings {
        directory_url: self_host::certificates::LETS_ENCRYPT_DIRECTORY.into(),
        email,
        dns: Some(Some(self_host::certificates::DnsSettings {
            provider: self_host::certificates::DnsProvider::Desec,
            zone,
            token: Some(token),
        })),
    };
    self_host::certificates::write_acme(&file_store::state_dir().join("certificates"), &settings)?;
    println!("Saved the public DNS zone. The deSEC token is stored at mode 0600.");
    Ok(())
}

async fn run_change_suffix_command(suffix: &str, dry_run: bool) -> anyhow::Result<()> {
    let config_dir = self_host::paths::platform_config_dir();
    let state = file_store::state_dir();
    if dry_run {
        let store = FileStateStore::read_only(&state)?;
        let plan = self_host::suffix::plan(&store, &config_dir, suffix).await?;
        print_suffix_plan(&plan);
        println!("Dry run: nothing was written.");
        return Ok(());
    }
    let store =
        FileStateStore::open(&state).context("stop the Platform before changing the DNS Suffix")?;
    let plan = self_host::suffix::plan(&store, &config_dir, suffix).await?;
    print_suffix_plan(&plan);
    let backup = self_host::suffix::backup(&config_dir, &plan.old)
        .context("could not copy the state; nothing was changed")?;
    println!("Copied the state to {}", backup.display());
    self_host::suffix::apply(&store, &config_dir, &plan)
        .await
        .with_context(|| {
            format!(
                "the change stopped part way; restore from {}",
                backup.display()
            )
        })?;
    println!("The DNS Suffix is now {}.", plan.new);
    println!("Next:");
    println!(
        "  1. Run 'self-host setup-dns' so the Host resolves {}.",
        plan.new
    );
    println!(
        "  2. Start the Platform. The console answers on https://console.{}.",
        plan.new
    );
    println!(
        "  3. Point each device's DNS for {} at this Host.",
        plan.new
    );
    if !plan.warnings.is_empty() {
        println!("  4. Edit the variables and redirects named in the warnings above.");
    }
    Ok(())
}

fn print_suffix_plan(plan: &self_host::suffix::Plan) {
    println!("Change the DNS Suffix from {} to {}:", plan.old, plan.new);
    for change in &plan.changes {
        println!("  {change}");
    }
    for warning in &plan.warnings {
        println!("  warning: {warning}");
    }
}

async fn run_setup_dns_command() -> anyhow::Result<()> {
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    anyhow::bail!("setup-dns currently supports Linux with systemd-resolved and macOS only");

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        // The DNS configuration the daemon serves from, not the store: the
        // daemon holds the store as its writer while it runs, and this is the
        // one place the Host's own resolver has to agree with. The resolver
        // takes one address, so it takes the one the default route leaves
        // through.
        let config = self_host::dns::Config::load()?;
        let suffix = config.dns_suffix;
        let host_ip = self_host::host_addresses::default_source()?.to_string();
        println!("Configuring Host DNS for *.{suffix}...");
        self_host::host_dns::install(&suffix, &host_ip)?;

        // The resolver configuration is saved whether or not the Platform
        // DNS answers today. Verification, which needs the daemon, then
        // reports the state instead of failing the saved setup.
        let nameserver = self_host::host_dns::host_nameserver(&host_ip)?;
        if tokio::net::TcpStream::connect(nameserver).await.is_ok() {
            println!("Verifying that console.{suffix} resolves through the Platform DNS...");
            self_host::host_dns::check(&suffix, &host_ip)
                .await
                .map_err(|e| anyhow::anyhow!("DNS settings were saved, but verification failed: {e}. Check that the Platform DNS is running, then retry 'self-host setup-dns'."))?;
            println!("Host DNS configured: *.{suffix} resolves through {host_ip}.");
            println!("The configuration persists across reboots and worktree changes.");
        } else {
            println!(
                "Warning: nothing is listening for DNS on {nameserver} yet; start 'self-host serve'."
            );
            println!("Host DNS configuration is saved and applies once the Platform DNS runs.");
            println!("Re-run 'self-host setup-dns' to verify.");
        }
        Ok(())
    }
}

fn parse_init_api_key(value: &str) -> Result<String, String> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err("API key must contain only visible ASCII characters, without spaces".into());
    }
    Ok(value.to_owned())
}

fn check_existing_api_key(existing: &str, requested: Option<&str>) -> anyhow::Result<()> {
    anyhow::ensure!(
        requested.is_none_or(|key| key == existing),
        "Platform is already initialized with a different API key; init cannot change it"
    );
    Ok(())
}

const ROOT_RETIRED: &str = "The Platform key was retired after the first passkey login. Log in to the console with your passkey, or run 'self-host account recover' on this Host";

async fn read_initial_api_key(state_dir: std::path::PathBuf) -> anyhow::Result<String> {
    let store = FileStateStore::read_only(state_dir)?;
    if self_host::account::root_retired(&store).await {
        anyhow::bail!(ROOT_RETIRED);
    }
    store
        .get_api_key()
        .await?
        .filter(|key| !key.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!("No initial API key found. Run 'self-host init' on this Host first.")
        })
}

async fn run_account_recover_command() -> anyhow::Result<()> {
    let state = FileStateStore::read_only(file_store::state_dir())?;
    let secret = state
        .get_state(self_host::account::RECOVERY_SECRET_STATE)
        .await?
        .filter(|secret| !secret.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "The Platform has not prepared recovery yet. Start it with 'self-host serve' on this Host, then run this again."
            )
        })?;
    let listen: std::net::SocketAddr = state
        .get_state("api_listen_addr")
        .await?
        .unwrap_or_else(|| format!("127.0.0.1:{}", bootstrap::OPERATOR_API_PORT))
        .parse()?;
    let host = if listen.ip().is_unspecified() {
        std::net::SocketAddr::new(std::net::Ipv4Addr::LOCALHOST.into(), listen.port())
    } else {
        listen
    };
    let response = reqwest::Client::new()
        .post(format!("http://{host}/account/recover"))
        .header(self_host::account::RECOVERY_HEADER, secret)
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("The Platform does not answer on {host}: {e}"))?;
    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        anyhow::bail!("The Platform refused recovery (HTTP {status}): {body}");
    }
    let key: self_host::account::SetupKey = response.json().await?;
    println!("Setup key: {}", key.setup_key);
    println!(
        "It works once, for the next {} minutes, and only registers a passkey.",
        key.expires_in_seconds / 60
    );
    println!("Open {} and set up a passkey with it.", key.console_url);
    Ok(())
}

async fn run_account_use_key_command() -> anyhow::Result<()> {
    let mut config = CliConfig::load()?.ok_or_else(|| {
        anyhow::anyhow!("CLI config not found; run 'self-host init' on this Host first")
    })?;
    if std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        eprint!("Paste the API key, then press Enter: ");
    }
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let key = line.trim();
    anyhow::ensure!(
        !key.is_empty() && key.bytes().all(|byte| byte.is_ascii_graphic()),
        "An API key is visible ASCII characters, without spaces"
    );
    let base = config.api_base_url.trim_end_matches('/').to_owned();
    let response = platform_api_client()?
        .get(format!("{base}/whoami"))
        .bearer_auth(key)
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("The Platform does not answer at {base}: {e}"))?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(
            chain_from(error_report(&text)).context(format!("The key was not accepted ({status})"))
        );
    }
    let who: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
    config.api_key = key.to_owned();
    config.save()?;
    println!(
        "The CLI now uses the key '{}'.",
        who["label"].as_str().unwrap_or("unnamed")
    );
    Ok(())
}

async fn run_init_command(
    dns_suffix: &str,
    host_ip: Option<&str>,
    requested_api_key: Option<&str>,
) -> anyhow::Result<()> {
    info!("bootstrapping with DNS suffix: {dns_suffix}");

    let docker = CliDocker::new();

    refuse_legacy_state(&docker).await?;

    // Reading does not take the writer lock, so this still answers while the
    // daemon is running.
    let existing = FileStateStore::read_only(file_store::state_dir())?;
    if bootstrap::preflight_initialized(&existing, dns_suffix).await? {
        let retired = self_host::account::root_retired(&existing).await;
        if retired {
            anyhow::ensure!(requested_api_key.is_none(), ROOT_RETIRED);
        } else {
            let api_key = existing
                .get_api_key()
                .await?
                .ok_or_else(|| anyhow::anyhow!("initialized Platform has no API key"))?;
            check_existing_api_key(&api_key, requested_api_key)?;
            save_cli_config_values(dns_suffix, &api_key)?;
        }
        println!("Platform is already initialized with DNS Suffix '{dns_suffix}'.");
        println!("Existing DNS, TLS and routing configuration is consistent.");
        if retired {
            println!(
                "The Platform key is retired, so the CLI keeps its own key. Change it with 'self-host account use-key'."
            );
        } else {
            println!("CLI config points to https://console.{dns_suffix}.");
        }

        // Bootstrap completes on a Host with no Docker, leaving the Platform
        // configured but unable to run anything. Running init again is how the
        // Operator repairs that once Docker is there.
        match bootstrap::prepare_execution(&docker).await {
            Ok(()) => println!("Docker is ready to run Applications."),
            Err(e) => {
                println!();
                println!("Application execution is still unavailable:");
                println!("{}", ErrorReport::new(&e));
                println!("DNS, the Operator API and the console do not need it.");
            }
        }

        #[cfg(target_os = "linux")]
        println!("Run 'self-host setup-dns' to configure or repair persistent Host DNS.");
        return Ok(());
    }
    drop(existing);

    if bootstrap::platform_configuration_exists() {
        return Err(bootstrap::BootstrapError::ExistingConfiguration.into());
    }

    let mut result = bootstrap::run_bootstrap(&docker, dns_suffix, host_ip).await?;
    if let Some(api_key) = requested_api_key {
        result.api_key = api_key.to_owned();
    }

    let store = FileStateStore::open(file_store::state_dir())?;

    match bootstrap::persist_bootstrap_state(&store, &result).await {
        Ok(()) => {}
        Err(bootstrap::BootstrapError::AlreadyInitialized) => {
            let existing_key = store
                .get_api_key()
                .await?
                .ok_or_else(|| anyhow::anyhow!("initialized Platform has no API key"))?;
            check_existing_api_key(&existing_key, requested_api_key)?;
            eprintln!("Platform is already initialized.");
            eprintln!("Start the daemon with: self-host serve");
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    }

    save_cli_config(&result)?;

    bootstrap::print_bootstrap_instructions(&result);

    Ok(())
}

fn run_checked(command: &mut std::process::Command, description: &str) -> anyhow::Result<()> {
    let status = command.status()?;
    if !status.success() {
        return Err(anyhow::anyhow!("{description} failed with {status}"));
    }
    Ok(())
}

fn remote_ca_url(source: &str) -> anyhow::Result<String> {
    let base = if source.contains("://") {
        source.to_string()
    } else {
        format!("https://{source}")
    };
    let url = reqwest::Url::parse(&base)?;
    if url.scheme() != "https" {
        return Err(anyhow::anyhow!(
            "the remote CA must be downloaded over HTTPS"
        ));
    }
    Ok(url.join("/ca.pem")?.to_string())
}

fn normalized_fingerprint(value: &str) -> Option<String> {
    let mut normalized = String::new();
    for character in value.chars() {
        if character.is_ascii_hexdigit() {
            normalized.push(character.to_ascii_uppercase());
        } else if character == ':' || character == '-' || character.is_ascii_whitespace() {
            continue;
        } else {
            return None;
        }
    }
    Some(normalized)
}

fn fingerprints_match(expected: &str, actual: &str) -> bool {
    match (
        normalized_fingerprint(expected),
        normalized_fingerprint(actual),
    ) {
        (Some(expected), Some(actual)) => expected == actual,
        _ => false,
    }
}

struct TemporaryCa(std::path::PathBuf);

impl Drop for TemporaryCa {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn write_temporary_ca(ca: &[u8]) -> anyhow::Result<TemporaryCa> {
    use std::io::Write;

    let path = std::env::temp_dir().join(format!(
        "self-host-ca-{}-{}.pem",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    file.write_all(ca)?;
    Ok(TemporaryCa(path))
}

async fn download_remote_ca(source: &str, expected_fingerprint: &str) -> anyhow::Result<Vec<u8>> {
    use futures_util::StreamExt;

    let normalized = normalized_fingerprint(expected_fingerprint)
        .filter(|fingerprint| fingerprint.len() == 64)
        .ok_or_else(|| {
            anyhow::anyhow!("expected fingerprint must contain 64 hexadecimal digits")
        })?;
    let url = remote_ca_url(source)?;
    let client = reqwest::Client::builder()
        // The fingerprint is the trust anchor for this first download.
        .danger_accept_invalid_certs(true)
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let response = client.get(&url).send().await?;
    if !response.status().is_success() {
        return Err(anyhow::anyhow!(
            "failed to download {url}: HTTP {}",
            response.status()
        ));
    }

    const MAX_CA_SIZE: usize = 1024 * 1024;
    let mut ca = Vec::new();
    let mut body = response.bytes_stream();
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        if ca.len() + chunk.len() > MAX_CA_SIZE {
            return Err(anyhow::anyhow!("downloaded CA exceeds 1 MiB"));
        }
        ca.extend_from_slice(&chunk);
    }

    self_host::tls::validate_public_ca(&ca)?;
    let actual = self_host::tls::ca_sha256_fingerprint_from_pem(&ca)?;
    if !fingerprints_match(&normalized, &actual) {
        return Err(anyhow::anyhow!(
            "CA fingerprint mismatch: expected {expected_fingerprint}, received {actual}"
        ));
    }
    Ok(ca)
}

fn install_ca(ca_path: &std::path::Path) -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    run_checked(
        std::process::Command::new("sudo")
            .args([
                "security",
                "add-trusted-cert",
                "-d",
                "-r",
                "trustRoot",
                "-k",
            ])
            .arg("/Library/Keychains/System.keychain")
            .arg(ca_path),
        "installing the CA in the System Keychain",
    )?;

    #[cfg(target_os = "linux")]
    {
        if std::path::Path::new("/etc/arch-release").exists() {
            run_checked(
                std::process::Command::new("sudo")
                    .arg("trust")
                    .arg("anchor")
                    .arg("--store")
                    .arg(ca_path),
                "installing the CA with p11-kit",
            )?;
        } else {
            let destination = "/usr/local/share/ca-certificates/self-host-ca.crt";
            run_checked(
                std::process::Command::new("sudo")
                    .arg("cp")
                    .arg(ca_path)
                    .arg(destination),
                "copying the CA into the system trust store",
            )?;
            run_checked(
                std::process::Command::new("sudo").arg("update-ca-certificates"),
                "updating the system trust store",
            )?;
        }

        if std::process::Command::new("certutil")
            .arg("-H")
            .output()
            .is_ok()
        {
            let nss_db = dirs::home_dir()
                .ok_or_else(|| anyhow::anyhow!("cannot locate the home directory"))?
                .join(".pki/nssdb");
            std::fs::create_dir_all(&nss_db)?;
            let database = format!("sql:{}", nss_db.display());
            if !nss_db.join("cert9.db").exists() {
                run_checked(
                    std::process::Command::new("certutil")
                        .args(["-N", "--empty-password", "-d"])
                        .arg(&database),
                    "creating the browser certificate database",
                )?;
            }
            run_checked(
                std::process::Command::new("certutil")
                    .args(["-A", "-n", "Self-Host LAN CA", "-t", "C,,", "-i"])
                    .arg(ca_path)
                    .arg("-d")
                    .arg(&database),
                "installing the CA for Chromium-based browsers",
            )?;
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    return Err(anyhow::anyhow!(
        "automatic Host trust is supported only on Linux and macOS"
    ));

    #[cfg(target_os = "linux")]
    println!("Fully restart open browsers before testing HTTPS.");
    Ok(())
}

async fn run_trust_ca_command(
    from: Option<&str>,
    expected_fingerprint: Option<&str>,
) -> anyhow::Result<()> {
    if let Some(source) = from {
        let expected = expected_fingerprint.ok_or_else(|| {
            anyhow::anyhow!(
                "--fingerprint is required with --from; obtain it from the Host by a trusted channel"
            )
        })?;
        let ca = download_remote_ca(source, expected).await?;
        let fingerprint = self_host::tls::ca_sha256_fingerprint_from_pem(&ca)?;
        let temporary = write_temporary_ca(&ca)?;
        install_ca(&temporary.0)?;
        println!("Trusted CA downloaded from {source}");
        println!("SHA-256: {fingerprint}");
        return Ok(());
    }

    let ca_path = self_host::tls::ca_cert_path();
    if !ca_path.exists() {
        return Err(anyhow::anyhow!(
            "CA certificate not found; run 'self-host init' or use 'self-host trust-ca --from <host> --fingerprint <sha256>'"
        ));
    }
    install_ca(&ca_path)?;
    println!("Trusted CA: {}", ca_path.display());
    println!("SHA-256: {}", self_host::tls::ca_sha256_fingerprint()?);
    Ok(())
}

/// Polls an Application until its deploy settles. There is no upper bound on
/// how long a `docker pull` takes, so there is none here either — Ctrl-C is
/// the way out, and the Application keeps deploying without us.
async fn wait_for_deploy(
    client: &reqwest::Client,
    config: &CliConfig,
    id: &str,
) -> anyhow::Result<serde_json::Value> {
    let url = format!(
        "{}/apps/id/{}",
        config.api_base_url.trim_end_matches('/'),
        id
    );

    loop {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;

        let response = client.get(&url).bearer_auth(&config.api_key).send().await?;
        let status = response.status();
        let body = response.text().await?;
        if !status.is_success() {
            return Err(api_error("Deploy status unavailable", status, &body));
        }

        let parsed: serde_json::Value = serde_json::from_str(&body)?;
        if parsed["status"].as_str() != Some("pending") {
            return Ok(parsed);
        }
    }
}

fn platform_api_client() -> anyhow::Result<reqwest::Client> {
    use anyhow::Context;

    let ca_path = self_host::tls::ca_cert_path();
    let mut builder = reqwest::Client::builder();
    match std::fs::read(&ca_path) {
        Ok(pem) => {
            let ca = reqwest::Certificate::from_pem(&pem)
                .with_context(|| format!("cannot parse Platform CA at {}", ca_path.display()))?;
            builder = builder.add_root_certificate(ca);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error)
                .with_context(|| format!("cannot read Platform CA at {}", ca_path.display()));
        }
    }
    builder.build().context("building the Platform API client")
}

async fn run_apps_command(command: AppsCommand) -> anyhow::Result<()> {
    let config = CliConfig::load()?.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "CLI config not found; run 'self-host init' first",
        )
    })?;

    let client = platform_api_client()?;

    match command {
        AppsCommand::Add {
            name,
            image,
            path,
            compose_file,
            web_service,
            web_port,
            hostname,
            aliases,
            upstream,
            pin,
            native_command,
            working_dir,
            replicas,
            native_port,
            unpublished,
        } => {
            let image = image.unwrap_or_default();
            let path = path.unwrap_or_default();
            let compose = match &compose_file {
                Some(file) => std::fs::read_to_string(file)
                    .map_err(|e| anyhow::anyhow!("failed to read {file}: {e}"))?,
                None => String::new(),
            };
            let is_native = !native_command.is_empty();

            let given = [
                !image.is_empty(),
                !path.is_empty(),
                !compose.is_empty(),
                upstream.is_some(),
                is_native,
            ]
            .into_iter()
            .filter(|given| *given)
            .count();
            if given != 1 {
                return Err(anyhow::anyhow!(
                    "One of --image, --path, --compose-file, --upstream or --native-command is required for deploy."
                ));
            }

            let mut body = if is_native {
                let mut runtime = serde_json::json!({
                    "kind": "native",
                    "command": native_command,
                    "replicas": replicas,
                });
                if let Some(dir) = &working_dir {
                    runtime["working_dir"] = serde_json::json!(dir);
                }
                if let Some(port) = native_port {
                    runtime["port"] = serde_json::json!(port);
                }
                serde_json::json!({
                    "name": name,
                    "runtime": runtime,
                    "publication": {
                        "kind": if unpublished || native_port.is_none() { "unpublished" } else { "web" }
                    },
                })
            } else {
                match &upstream {
                    Some(upstream) => serde_json::json!({
                        "name": name,
                        "runtime": { "kind": "external", "upstream": upstream, "pin": pin },
                    }),
                    None => serde_json::json!({
                        "name": name, "image": image, "path": path, "compose": compose
                    }),
                }
            };
            if unpublished && !is_native {
                body["publication"] = serde_json::json!({ "kind": "unpublished" });
            }
            if let Some(service) = &web_service {
                body["web_service"] = serde_json::json!(service);
            }
            if let Some(port) = web_port {
                body["web_port"] = serde_json::json!(port);
            }
            if let Some(h) = &hostname {
                body["hostname"] = serde_json::json!(h);
            }
            if !aliases.is_empty() {
                body["aliases"] = serde_json::json!(aliases);
            }

            let url = format!("{}/apps", config.api_base_url.trim_end_matches('/'));
            let response = client
                .post(&url)
                .bearer_auth(&config.api_key)
                .json(&body)
                .send()
                .await?;

            let status = response.status();
            let body = response.text().await?;
            if !status.is_success() {
                return Err(api_error("Deploy failed", status, &body));
            }

            let parsed: serde_json::Value = serde_json::from_str(&body)?;

            // The API answers as soon as the Application is on record and
            // pulls in the background. An operator at a terminal is waiting
            // for the outcome, so wait for it here.
            let deployed = if parsed["status"].as_str() == Some("pending") {
                println!("Deploying {name}…");
                wait_for_deploy(&client, &config, parsed["id"].as_str().unwrap_or_default()).await?
            } else {
                parsed
            };

            if deployed["status"].as_str() == Some("failed") {
                let report = serde_json::from_value(deployed["last_error"].clone())
                    .unwrap_or_else(|_| ErrorReport::plain("unknown error"));
                return Err(chain_from(report).context("Deploy failed"));
            }

            let host = deployed["hostname"].as_str().unwrap_or("");
            if host.is_empty() {
                println!(
                    "Deployed {} ({})",
                    deployed["name"].as_str().unwrap_or(&name),
                    deployed["status"].as_str().unwrap_or("?")
                );
            } else {
                println!(
                    "Deployed {} → https://{} ({})",
                    deployed["name"].as_str().unwrap_or(&name),
                    host,
                    deployed["status"].as_str().unwrap_or("?")
                );
            }
            for alias in deployed["aliases"].as_array().unwrap_or(&vec![]) {
                println!("  also at https://{}", alias.as_str().unwrap_or("?"));
            }
        }
        AppsCommand::List => {
            let url = format!("{}/apps", config.api_base_url.trim_end_matches('/'));
            let response = client.get(&url).bearer_auth(&config.api_key).send().await?;

            let status = response.status();
            let body = response.text().await?;
            if !status.is_success() {
                return Err(api_error("List failed", status, &body));
            }

            let apps: Vec<serde_json::Value> = serde_json::from_str(&body)?;
            if apps.is_empty() {
                println!("No Applications deployed.");
                return Ok(());
            }

            println!("{:<20} {:<40} {:<10} STATUS", "NAME", "HOSTNAME", "SOURCE");
            for app in apps {
                println!(
                    "{:<20} {:<40} {:<10} {}",
                    app["name"].as_str().unwrap_or("?"),
                    app["hostname"].as_str().unwrap_or("?"),
                    app["source"].as_str().unwrap_or("?"),
                    app["status"].as_str().unwrap_or("?")
                );
            }
        }
        AppsCommand::Status { name, slot } => {
            let base = config.api_base_url.trim_end_matches('/');
            let id = application_id(&config, &client, &name).await?;
            let query = slot.map(|slot| format!("?slot={slot}")).unwrap_or_default();
            let response = client
                .get(format!("{base}/apps/id/{id}{query}"))
                .bearer_auth(&config.api_key)
                .send()
                .await?;
            let status = response.status();
            let body = response.text().await?;
            if !status.is_success() {
                return Err(api_error("Status failed", status, &body));
            }
            let app: serde_json::Value = serde_json::from_str(&body)?;
            print_app_status(&name, &app);
        }
        AppsCommand::Scale { name, replicas } => {
            let base = config.api_base_url.trim_end_matches('/');
            let id = application_id(&config, &client, &name).await?;
            let current_resp = client
                .get(format!("{base}/apps/id/{id}"))
                .bearer_auth(&config.api_key)
                .send()
                .await?;
            let status = current_resp.status();
            let current_body = current_resp.text().await?;
            if !status.is_success() {
                return Err(api_error("Scale failed", status, &current_body));
            }
            let current: serde_json::Value = serde_json::from_str(&current_body)?;
            if !current["git"].is_null() {
                anyhow::bail!(
                    "scaling replicas is only supported for native Applications without a Git source"
                );
            }
            let mut runtime = current["runtime"]
                .as_object()
                .filter(|r| r.get("kind").and_then(|v| v.as_str()) == Some("native"))
                .cloned()
                .ok_or_else(|| {
                    anyhow::anyhow!("scaling replicas is only supported for native Applications")
                })?;
            runtime.insert("replicas".into(), serde_json::json!(replicas));
            let update = client
                .put(format!("{base}/apps/id/{id}"))
                .bearer_auth(&config.api_key)
                .json(&serde_json::json!({ "runtime": runtime }))
                .send()
                .await?;
            let status = update.status();
            let update_body = update.text().await?;
            if !status.is_success() {
                return Err(api_error("Scale failed", status, &update_body));
            }
            let accepted: serde_json::Value = serde_json::from_str(&update_body)?;
            if accepted["task_id"].as_str().is_some() {
                let api = cli::Api {
                    client: client.clone(),
                    config: config.clone(),
                };
                cli::wait_for_task(&api, &accepted, "Scale failed").await?;
            }
            let after_resp = client
                .get(format!("{base}/apps/id/{id}"))
                .bearer_auth(&config.api_key)
                .send()
                .await?;
            let after_body = after_resp.text().await?;
            let after: serde_json::Value = serde_json::from_str(&after_body)?;
            print_app_status(&name, &after);
        }
        AppsCommand::Start { name, slot } => {
            run_lifecycle(&config, &client, &name, "start", slot).await?
        }
        AppsCommand::Stop { name, slot } => {
            run_lifecycle(&config, &client, &name, "stop", slot).await?
        }
        AppsCommand::Restart { name, slot } => {
            run_lifecycle(&config, &client, &name, "restart", slot).await?
        }
        AppsCommand::Remove { name } => {
            let id = application_id(&config, &client, &name).await?;
            let url = format!(
                "{}/apps/id/{}",
                config.api_base_url.trim_end_matches('/'),
                id
            );
            let response = client
                .delete(&url)
                .bearer_auth(&config.api_key)
                .send()
                .await?;

            let status = response.status();
            if !status.is_success() {
                let body = response.text().await?;
                return Err(api_error("Remove failed", status, &body));
            }

            println!("Removed Application '{name}'");
        }
        AppsCommand::Env { command } => {
            run_env_command(&config, &client, command).await?;
        }
    }

    Ok(())
}

fn format_uptime(seconds: u64) -> String {
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m{}s", seconds / 60, seconds % 60)
    } else if seconds < 86400 {
        format!("{}h{}m", seconds / 3600, (seconds % 3600) / 60)
    } else {
        format!("{}d{}h", seconds / 86400, (seconds % 86400) / 3600)
    }
}

fn print_app_status(name: &str, app: &serde_json::Value) {
    let replicas = app["runtime"]["replicas"].as_u64();
    if let Some(replicas) = replicas.filter(|r| *r > 1) {
        println!(
            "{name}: {} (replicas: {replicas})",
            app["status"].as_str().unwrap_or("?")
        );
    } else {
        println!("{name}: {}", app["status"].as_str().unwrap_or("?"));
    }
    let services = app["services"].as_array().cloned().unwrap_or_default();
    if services.is_empty() {
        return;
    }
    let show_slot_cols = services
        .iter()
        .any(|s| s["pid"].is_number() || s["uptime_seconds"].is_number());
    if show_slot_cols {
        println!(
            "  {:<16} {:<10} {:<10} {:<8} UPTIME",
            "SERVICE", "STATE", "HEALTH", "PID"
        );
        for service in &services {
            let pid = service["pid"]
                .as_u64()
                .map(|p| p.to_string())
                .unwrap_or_else(|| "-".into());
            let uptime = service["uptime_seconds"]
                .as_u64()
                .map(format_uptime)
                .unwrap_or_else(|| "-".into());
            println!(
                "  {:<16} {:<10} {:<10} {:<8} {}",
                service["service"].as_str().unwrap_or("?"),
                service["state"].as_str().unwrap_or("?"),
                service["health"].as_str().unwrap_or("-"),
                pid,
                uptime
            );
        }
    } else {
        for service in &services {
            println!(
                "  {:<20} {}",
                service["service"].as_str().unwrap_or("?"),
                service["state"].as_str().unwrap_or("?")
            );
        }
    }
}

/// Start, stop and restart are addressed by id on the API; the CLI speaks in
/// names, so it looks the id up first.
async fn run_lifecycle(
    config: &CliConfig,
    client: &reqwest::Client,
    name: &str,
    verb: &str,
    slot: Option<u32>,
) -> anyhow::Result<()> {
    let base = config.api_base_url.trim_end_matches('/');
    let id = application_id(config, client, name).await?;
    let mut url = format!("{base}/apps/id/{id}/{verb}");
    if let Some(slot) = slot {
        url.push_str(&format!("?slot={slot}"));
    }
    let response = client.post(url).bearer_auth(&config.api_key).send().await?;
    let status = response.status();
    let body = response.text().await?;
    if !status.is_success() {
        return Err(api_error(&format!("{verb} failed"), status, &body));
    }

    let app: serde_json::Value = serde_json::from_str(&body)?;
    print_app_status(name, &app);
    Ok(())
}

/// Human names are matched exactly. Only immutable IDs enter URL paths.
async fn application_id(
    config: &CliConfig,
    client: &reqwest::Client,
    name: &str,
) -> anyhow::Result<String> {
    let base = config.api_base_url.trim_end_matches('/');
    let response = client
        .get(format!("{base}/apps"))
        .bearer_auth(&config.api_key)
        .send()
        .await?;
    let status = response.status();
    let body = response.text().await?;
    if !status.is_success() {
        return Err(api_error("List failed", status, &body));
    }
    let apps: Vec<serde_json::Value> = serde_json::from_str(&body)?;
    apps.iter()
        .find(|a| a["name"].as_str() == Some(name))
        .and_then(|a| a["id"].as_str())
        .map(str::to_owned)
        .ok_or_else(|| anyhow::anyhow!("Application '{name}' not found"))
}

async fn run_env_command(
    config: &CliConfig,
    client: &reqwest::Client,
    command: EnvCommand,
) -> anyhow::Result<()> {
    let base = config.api_base_url.trim_end_matches('/');
    let name = match &command {
        EnvCommand::Set { app, .. }
        | EnvCommand::Get { app, .. }
        | EnvCommand::Unset { app, .. } => app,
    };
    let id = application_id(config, client, name).await?;

    match command {
        EnvCommand::Set { app, key_value } => {
            let (key, value) = key_value
                .split_once('=')
                .ok_or_else(|| anyhow::anyhow!("env must be in KEY=value format"))?;
            let url = format!("{base}/apps/id/{id}/env");
            let response = client
                .post(&url)
                .bearer_auth(&config.api_key)
                .json(&serde_json::json!({"key": key, "value": value}))
                .send()
                .await?;

            let status = response.status();
            if !status.is_success() {
                let body = response.text().await?;
                return Err(api_error("env set failed", status, &body));
            }
            println!("Set {key}={value} on '{app}'");
        }
        EnvCommand::Get { app, key } => {
            if let Some(key) = key {
                let url = format!("{base}/apps/id/{id}/env");
                let response = client.get(&url).bearer_auth(&config.api_key).send().await?;
                let status = response.status();
                if !status.is_success() {
                    let body = response.text().await?;
                    return Err(api_error("env get failed", status, &body));
                }
                let vars: Vec<(String, String)> = response.json().await?;
                if let Some((_, value)) = vars.iter().find(|(k, _)| k == &key) {
                    println!("{value}");
                } else {
                    eprintln!("env key '{key}' not found on '{app}'");
                }
            } else {
                let url = format!("{base}/apps/id/{id}/env");
                let response = client.get(&url).bearer_auth(&config.api_key).send().await?;
                let status = response.status();
                if !status.is_success() {
                    let body = response.text().await?;
                    return Err(api_error("env get failed", status, &body));
                }
                let vars: Vec<(String, String)> = response.json().await?;
                if vars.is_empty() {
                    println!("No env vars set on '{app}'");
                } else {
                    for (k, v) in &vars {
                        println!("{k}={v}");
                    }
                }
            }
        }
        EnvCommand::Unset { app, key } => {
            let mut url = reqwest::Url::parse(&format!("{base}/apps/id/{id}/env/"))?;
            url.path_segments_mut()
                .map_err(|_| anyhow::anyhow!("invalid API URL"))?
                .pop_if_empty()
                .push(&key);
            let response = client
                .delete(url)
                .bearer_auth(&config.api_key)
                .send()
                .await?;

            let status = response.status();
            if !status.is_success() {
                let body = response.text().await?;
                return Err(api_error("env unset failed", status, &body));
            }
            println!("Removed env '{key}' from '{app}'");
        }
    }

    Ok(())
}

async fn run_logs_command(app_name: &str, slot: Option<u32>) -> anyhow::Result<()> {
    let config = CliConfig::load()?.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "CLI config not found; run 'self-host init' first",
        )
    })?;

    let client = platform_api_client()?;
    let id = application_id(&config, &client, app_name).await?;
    let mut url = format!(
        "{}/apps/id/{}/logs",
        config.api_base_url.trim_end_matches('/'),
        id
    );
    if let Some(slot) = slot {
        url.push_str(&format!("?slot={slot}"));
    }

    let response = client.get(&url).bearer_auth(&config.api_key).send().await?;

    let status = response.status();
    if !status.is_success() {
        let body = response.text().await?;
        return Err(api_error("Logs failed", status, &body));
    }

    use futures_util::StreamExt;
    let mut stream = response.bytes_stream();

    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        let text = String::from_utf8_lossy(&chunk);

        for line in text.lines() {
            if let Some(data) = line.strip_prefix("data: ")
                && data != "keepalive"
            {
                println!("{data}");
            }
        }
    }

    Ok(())
}

/// Bytes in binary units with one decimal, as the console shows them.
fn format_bytes(bytes: u64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < units.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", units[unit])
    }
}

/// Shows what `prune` would remove, asks, then runs it as a task on the
/// Platform and waits for its event.
async fn run_prune_command(force: bool) -> anyhow::Result<()> {
    let config = CliConfig::load()?.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "CLI config not found; run 'self-host init' first",
        )
    })?;
    let client = platform_api_client()?;
    let base = config.api_base_url.trim_end_matches('/').to_string();

    let response = client
        .get(format!("{base}/prune"))
        .bearer_auth(&config.api_key)
        .send()
        .await?;
    let status = response.status();
    let body = response.text().await?;
    if !status.is_success() {
        return Err(api_error("Could not read what to prune", status, &body));
    }
    let plan: serde_json::Value = serde_json::from_str(&body)?;
    let items = plan["items"].as_array().cloned().unwrap_or_default();
    if items.is_empty() {
        println!("Nothing to prune.");
        return Ok(());
    }
    for item in &items {
        let size = item["bytes"].as_u64().map(format_bytes).unwrap_or_default();
        println!(
            "  {:<10} {}  {}",
            item["kind"].as_str().unwrap_or("?"),
            item["name"].as_str().unwrap_or("?"),
            size
        );
    }
    println!(
        "Frees {}.",
        format_bytes(plan["bytes"].as_u64().unwrap_or(0))
    );
    if !force {
        print!("Remove these? [y/N] ");
        std::io::Write::flush(&mut std::io::stdout())?;
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        if !input.trim().eq_ignore_ascii_case("y") {
            println!("Prune cancelled.");
            return Ok(());
        }
    }

    let response = client
        .post(format!("{base}/prune"))
        .bearer_auth(&config.api_key)
        .send()
        .await?;
    let status = response.status();
    let body = response.text().await?;
    if !status.is_success() {
        return Err(api_error("Prune failed", status, &body));
    }
    let task_id = serde_json::from_str::<serde_json::Value>(&body)?["task_id"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let response = client
            .get(format!("{base}/events"))
            .bearer_auth(&config.api_key)
            .send()
            .await?;
        let events: serde_json::Value = serde_json::from_str(&response.text().await?)?;
        let Some(event) = events.as_array().and_then(|events| {
            events
                .iter()
                .find(|event| event["id"].as_str() == Some(&task_id))
        }) else {
            continue;
        };
        match event["status"].as_str() {
            Some("completed") => {
                let removed = event["changes"].as_array().map(Vec::len).unwrap_or(0);
                println!("Removed {removed} of {} items.", items.len());
                return Ok(());
            }
            Some("failed") => {
                let report = serde_json::from_value(event["error"].clone())
                    .unwrap_or_else(|_| ErrorReport::plain("unknown error"));
                return Err(chain_from(report).context("Prune failed"));
            }
            _ => continue,
        }
    }
}

async fn run_reset_command(force: bool) -> anyhow::Result<()> {
    if !force {
        println!("This will remove all self-host containers, volumes, and configuration.");
        println!("All deployed applications will be lost.");
        print!("Continue? [y/N] ");
        std::io::Write::flush(&mut std::io::stdout())?;

        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;

        if !input.trim().eq_ignore_ascii_case("y") {
            println!("Reset cancelled.");
            return Ok(());
        }
    }

    // Docker can be shared with another Platform, one started with its own
    // data directory for testing. Only this Platform's Applications go:
    // their containers, volumes and networks are all named sf-app-<id>.
    //
    // An Application removed without its data is gone from the list but
    // keeps its volumes, its project and its deployment history, so those
    // name it too. State that cannot be read stops the reset: guessing an
    // empty Platform would delete the records and leave the containers.
    //
    // A Platform still in an older format, JSON files or PostgreSQL, names
    // its Applications nowhere this reset can read. It predates running two
    // Platforms on one Docker, so it gets the reset it always had: every
    // container and volume with the Platform's prefixes.
    let state = file_store::state_dir();
    // The PostgreSQL container has a fixed name, so on a shared Docker it
    // may be another Platform's. It can only be this one's when this one
    // uses the default places, which is all that release knew.
    let legacy = state.join("platform.json").exists()
        || (!self_host::paths::data_dir_given()
            && !state.join(file_store::DB_FILE).exists()
            && CliDocker::new()
                .container_running(&self_host::apps::system_container_name(
                    bootstrap::LEGACY_STATE_CONTAINER_ROLE,
                ))
                .await
                .unwrap_or(false));
    let mut store = None;
    if state.exists() && !legacy {
        let opened = FileStateStore::read_only(&state)
            .context("cannot read the Platform state to find its Applications")?;
        // Virtual machines and native Applications run outside Docker, and
        // reset only stops containers. Deleting their disks and homes under a
        // running machine or service is worse than refusing.
        let applications = opened.list_applications().await?;
        // Only a data directory holds them: by default machines stay in
        // ~/.lima and native data in its own root-owned place, which reset
        // leaves alone. On macOS native data never moves.
        let (native, machines) = if self_host::paths::data_dir_given() {
            let native = applications
                .iter()
                .filter(|app| {
                    cfg!(not(target_os = "macos")) && app.source == self_host::apps::SOURCE_NATIVE
                })
                .count();
            (
                native,
                self_host::collection::MACHINES.list(&opened).await?.len(),
            )
        } else {
            (0, 0)
        };
        if native + machines > 0 {
            anyhow::bail!(
                "this Platform has {machines} Virtual machine(s) and {native} native Application(s), \
                 which reset cannot stop. Remove them in the console first, or run 'self-host uninstall'"
            );
        }
        store = Some(opened);
    }
    let ids = self_host::uninstall::application_ids(store.as_ref()).await?;
    self_host::uninstall::remove_docker_resources(&ids, legacy)?;

    let config_dir = self_host::paths::platform_config_dir();
    if config_dir.exists() {
        println!("Removing configuration directory...");
        std::fs::remove_dir_all(&config_dir)?;
        println!("Configuration removed.");
    } else {
        println!("No configuration directory found.");
    }

    println!("\nReset complete. You can run 'self-host init' to start fresh.");
    Ok(())
}

async fn run_uninstall_command(force: bool) -> anyhow::Result<()> {
    let inventory = self_host::uninstall::inventory().await?;
    if !force {
        println!("This removes from this Host:");
        for line in self_host::uninstall::describe(&inventory) {
            println!("  - {line}");
        }
        anyhow::ensure!(
            std::io::IsTerminal::is_terminal(&std::io::stdin()),
            "no terminal to confirm on; pass --force to proceed"
        );
        print!("Continue? [y/N] ");
        std::io::Write::flush(&mut std::io::stdout())?;
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        if !input.trim().eq_ignore_ascii_case("y") {
            println!("Uninstall cancelled.");
            return Ok(());
        }
    }

    let failures = self_host::uninstall::run(&inventory).await;
    if !failures.is_empty() {
        let again = if self_host::paths::data_dir_given() {
            format!("self-host -D '{}' uninstall", inventory.data_dir.display())
        } else {
            "self-host uninstall".to_string()
        };
        anyhow::bail!(
            "{} step(s) did not finish, so {} stays for a second run. Fix the above, then run '{again}'",
            failures.len(),
            inventory.data_dir.display()
        );
    }
    println!(
        "\nUninstall complete. The binary itself stays; remove it, or its package, to finish."
    );
    Ok(())
}

/// Refuses to bootstrap on top of a Platform that still keeps its state in
/// PostgreSQL. The Platform cannot read that database any more, and silently
/// starting an empty installation next to it would strand every Application
/// the Operator deployed.
async fn refuse_legacy_state(docker: &CliDocker) -> anyhow::Result<()> {
    if file_store::state_dir().join(file_store::DB_FILE).exists() {
        return Ok(());
    }

    let legacy = self_host::apps::system_container_name(bootstrap::LEGACY_STATE_CONTAINER_ROLE);
    if !docker.container_running(&legacy).await.unwrap_or(false) {
        return Ok(());
    }

    Err(anyhow::anyhow!(
        "this Host still stores its Platform state in PostgreSQL ({legacy}), which this \
         Platform no longer reads.\n\
         Export it first, then start over:\n  \
         docker exec {legacy} pg_dump -U selfhost selfhost > self-host-state.sql\n  \
         self-host reset\n  \
         self-host init\n\
         See docs/operating.md for what the dump contains and how to re-create \
         Applications from it."
    ))
}

fn cli_config_from_bootstrap(result: &BootstrapResult) -> CliConfig {
    cli_config(&result.dns_suffix, &result.api_key)
}

fn cli_config(dns_suffix: &str, api_key: &str) -> CliConfig {
    CliConfig {
        api_base_url: format!("https://console.{dns_suffix}"),
        api_key: api_key.to_string(),
    }
}

fn save_cli_config_values(dns_suffix: &str, api_key: &str) -> anyhow::Result<()> {
    save_cli_config_object(cli_config(dns_suffix, api_key))
}

fn save_cli_config_object(config: CliConfig) -> anyhow::Result<()> {
    config.save()?;

    info!("CLI config saved to {}", CliConfig::config_path().display());

    Ok(())
}

fn save_cli_config(result: &BootstrapResult) -> anyhow::Result<()> {
    save_cli_config_object(cli_config_from_bootstrap(result))
}

/// The daemon is started by launchd at boot (ADR-0013), when the Docker
/// runtime is still coming up and the Platform Infra with it. Nothing here
/// gives up: each dependency is waited for, out loud, for as long as it
/// takes. Exiting would only make launchd start us again with less context.
fn parse_audit_events_max_age(text: &str) -> Result<std::time::Duration, String> {
    let value = self_host::metrics::parse_duration(text)?;
    if value < self_host::settings::MIN_AUDIT_EVENTS_MAX_AGE {
        return Err("audit_events_max_age must be at least 1d".into());
    }
    Ok(value)
}

fn parse_build_timeout(text: &str) -> Result<std::time::Duration, String> {
    self_host::settings::validate_timeout("build_timeout", text)
}

fn parse_image_timeout(text: &str) -> Result<std::time::Duration, String> {
    self_host::settings::validate_timeout("image_timeout", text)
}

fn console_mode_from_flags(no_console: bool, tailnet_console: bool) -> self_host::ConsoleMode {
    match (no_console, tailnet_console) {
        (true, false) => self_host::ConsoleMode::Disabled,
        (false, true) => self_host::ConsoleMode::TailnetOnly,
        (false, false) => self_host::ConsoleMode::Default,
        (true, true) => unreachable!("--no-console and --tailnet-console conflict in clap"),
    }
}

async fn run_server(
    window: self_host::metrics::Window,
    no_dns: bool,
    proxy: ProxyOptions,
    flags: (
        Option<std::time::Duration>,
        self_host::settings::SourceTimeoutFlags,
    ),
    port: Option<u16>,
) {
    match self_host::fd_limit::raise() {
        Ok(limit) => tracing::info!(limit, "open file limit"),
        Err(error) => tracing::warn!("could not raise the open file limit: {error}"),
    }
    // One set of metrics for the whole daemon: DNS, the proxy, the collector
    // and the API all count and read from the same place (ADR-0020).
    let metrics = self_host::metrics::Metrics::with_window(window);
    let result = async {
        if no_dns {
            // Port 53 belongs to something else on this Host. The rest of the
            // Platform does not depend on serving names, so it still runs.
            tracing::warn!(
                "starting without DNS: names under the DNS Suffix will not resolve from this Host"
            );
            run_api_server(
                metrics.clone(),
                Arc::new(self_host::dns_records::UnservedZone),
                proxy,
                flags,
                port,
            )
            .await;
            return Ok::<(), anyhow::Error>(());
        }
        let config = self_host::dns::Config::load()?;
        let (mut dns, zone) = self_host::dns::start(&config, &metrics).await?;
        tokio::select! {
            result = dns.block_until_done() => {
                result?;
                anyhow::bail!("DNS server stopped unexpectedly");
            }
            () = run_api_server(metrics.clone(), Arc::new(zone), proxy, flags, port) => Ok::<(), anyhow::Error>(()),
        }
    }
    .await;
    if let Err(error) = result {
        tracing::error!("Platform stopped: {error:#}");
        std::process::exit(1);
    }
}

struct PreloadedTailnet {
    name: String,
    chain: String,
    key: String,
    origin: self_host::account::Canonical,
}

async fn prepare_tailnet_console() -> anyhow::Result<PreloadedTailnet> {
    let Some(name) = self_host::tailnet::status()
        .await
        .and_then(|status| status.name)
    else {
        anyhow::bail!(
            "--tailnet-console requires Tailscale with MagicDNS and HTTPS certificates enabled. Enable HTTPS in your Tailscale admin console and run 'sudo tailscale set --operator=$USER'"
        );
    };
    let https_port = env_port("SELF_HOST_PROXY_HTTPS_PORT", 443);
    let origin = self_host::account::canonical_for_host(&name, https_port)
        .ok_or_else(|| anyhow::anyhow!("tailnet name '{name}' is not a valid HTTPS host"))?;
    let (chain, key) =
        self_host::tailnet::issue_certificate(&name, &file_store::state_dir().join("tailnet"))
            .await
            .with_context(|| {
                format!(
                    "obtain a Tailscale HTTPS certificate for {name} (run 'sudo tailscale set --operator=$USER' if permission was denied)"
                )
            })?;
    if let Ok(existing) = std::env::var(self_host::account::CONSOLE_ORIGIN_ENV)
        && !existing.is_empty()
        && existing != origin.origin_text()
    {
        tracing::warn!(
            "ignoring {}={existing} because --tailnet-console pins the console to {}",
            self_host::account::CONSOLE_ORIGIN_ENV,
            origin.origin_text()
        );
    }
    Ok(PreloadedTailnet {
        name,
        chain,
        key,
        origin,
    })
}

async fn run_api_server(
    metrics: self_host::metrics::Metrics,
    zone: Arc<dyn self_host::dns_records::Zone>,
    proxy: ProxyOptions,
    flags: (
        Option<std::time::Duration>,
        self_host::settings::SourceTimeoutFlags,
    ),
    port: Option<u16>,
) {
    let console_mode = proxy.mode;
    let (api_key, listen_addr) = resolve_server_config(port).await;

    // The state comes first, and from files. The console, the configuration
    // and the Operator's credentials no longer wait on a container runtime.
    let store = match FileStateStore::open(file_store::state_dir()) {
        Ok(store) => store,
        Err(e) => {
            tracing::error!("failed to open the Platform state: {e}");
            std::process::exit(1);
        }
    };

    if let Err(e) = store.initialize().await {
        tracing::error!("failed to prepare the Platform state directory: {e}");
        std::process::exit(1);
    }

    // If we have state but no stored API key, use env var
    self_host::account::seed_root_key(&store, &api_key).await;
    // Reading the CLI config tightens one an older release left 0644.
    let _ = CliConfig::load();

    // Native Applications must not take the port this daemon serves on,
    // which `--port` or SELF_HOST_LISTEN may have moved off the default.
    if let Err(e) = store.store_state("api_listen_addr", &listen_addr).await {
        tracing::warn!("could not record the API listen address: {e}");
    }
    self_host::account::ensure_recovery_secret(&store).await;

    // Nothing here talks to Docker yet, and nothing needs to: DNS, the
    // console and the API are served whether or not it ever answers.
    let docker: Arc<dyn DockerRuntime> = Arc::new(CliDocker::new());

    // Where every Application answers, as the proxy in this process reads it
    // (ADR-0019).
    let table = self_host::proxy::RouteTable::new();
    table.set_rewrite_host_default(self_host::settings::rewrite_host(&store).await);
    let routes: Arc<dyn self_host::routes::RouteStore> =
        Arc::new(self_host::routes::ProxyRoutes::new(table.clone()));

    // A record left `pending` by a restart is nobody's deploy any more; settle
    // it against what Docker is actually running before serving.
    if let Err(e) = self_host::apps::reconcile(&store, docker.as_ref(), routes.as_ref()).await {
        tracing::warn!("failed to reconcile Applications: {e}");
    }

    // The Zone is memory; the Operator's Records are state. Every one of
    // them answers again before the API can change them (ADR-0025).
    match self_host::dns_records::rebuild(&store, zone.as_ref()).await {
        Ok(count) => info!(count, "DNS Records published"),
        Err(e) => tracing::error!("failed to publish the DNS Records: {e}"),
    }

    // One runner for the whole daemon: the API drives machines through it and
    // the collector measures them through the same handle.
    let vm_runtime: Arc<dyn self_host::environments::VmRuntime> =
        Arc::new(self_host::vms::LimaRuntime::default());

    // Samples Applications and Virtual machines, and folds the proxy and DNS
    // counters, one tick at a time (ADR-0020).
    self_host::metrics::spawn_collector(
        store.clone(),
        docker.clone(),
        vm_runtime.clone(),
        Arc::new(self_host::native::lifecycle::HostRuntime::default()),
        metrics.clone(),
    );

    let dns_suffix = store.get_state("dns_suffix").await.ok().flatten();
    let preloaded_tailnet = if console_mode == self_host::ConsoleMode::TailnetOnly {
        if dns_suffix.is_none() {
            tracing::error!(
                "Platform stopped: --tailnet-console requires an initialized Platform; run 'self-host init' first"
            );
            std::process::exit(1);
        }
        match prepare_tailnet_console().await {
            Ok(tailnet) => Some(tailnet),
            Err(error) => {
                tracing::error!("Platform stopped: {error:#}");
                std::process::exit(1);
            }
        }
    } else {
        None
    };

    match console_mode {
        self_host::ConsoleMode::Default => {
            if let Some(ref dns_suffix) = dns_suffix {
                info!("console: https://console.{dns_suffix}");
            }
        }
        self_host::ConsoleMode::Disabled => {
            info!("console: disabled (--no-console)");
        }
        self_host::ConsoleMode::TailnetOnly => {
            if let Some(ref tailnet) = preloaded_tailnet {
                info!("console: {} (tailnet only)", tailnet.origin.console_url());
            }
        }
    }

    #[cfg(target_os = "linux")]
    if let Some(ref dns_suffix) = dns_suffix
        && let Ok(Some(host_ip)) = store.get_state("host_ip").await
        && let Err(error) = self_host::host_dns::check(dns_suffix, &host_ip).await
    {
        tracing::warn!("Host DNS is not ready: {error}. Run 'self-host setup-dns'.");
    }

    let console_config = self_host::ConsoleConfig {
        mode: console_mode,
        origin: preloaded_tailnet.as_ref().map(|t| t.origin.clone()),
    };

    let app = self_host::boot_app_with_vm_runtime(
        store.clone(),
        docker.clone(),
        routes,
        metrics.clone(),
        vm_runtime.clone(),
        zone,
        flags.0,
        flags.1,
        console_config,
    )
    .await;

    // Consumer traffic is the Platform's own listener now, so an upgrade has
    // to take the ports back from the container that used to hold them
    // before anything tries to bind.
    release_ports_from_legacy_proxy(docker.as_ref()).await;
    remove_legacy_system_network(docker.as_ref()).await;

    if let Some(dns_suffix) = dns_suffix {
        if let Err(error) = self_host::tls::validate_certificates_for_serve(&dns_suffix)
            .context("check the LAN certificates")
        {
            tracing::error!("Platform stopped: {error:#}");
            std::process::exit(1);
        }
        let proxy = serve_proxy(
            dns_suffix,
            proxy,
            preloaded_tailnet,
            app.clone(),
            table,
            metrics.clone(),
            store.clone(),
        );
        tokio::spawn(async move {
            if let Err(error) = proxy.await {
                // Without this listener there is no console, no API over
                // HTTPS and no Application reachable by Hostname. Exiting
                // hands the supervisor a Platform it can restart, which is
                // more use than one that is up and serving nobody.
                tracing::error!("Platform stopped: {error:#}");
                std::process::exit(1);
            }
        });
    }

    let listener = tokio::net::TcpListener::bind(&listen_addr)
        .await
        .expect("failed to bind to listen address");

    info!("listening on {listen_addr}");

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await
    .expect("server error");
}

/// Serves Consumer traffic on 80 and 443 (ADR-0019).
///
/// Both are privileged ports, and the two Hosts grant them the same way they
/// grant port 53 to DNS: `CAP_NET_BIND_SERVICE` on Linux, and on macOS the
/// unspecified address, which a non-root process may bind below 1024 where a
/// named one it may not. Binding the unspecified address on both keeps one
/// listener instead of one per Host.
async fn serve_proxy(
    dns_suffix: String,
    proxy: ProxyOptions,
    preloaded_tailnet: Option<PreloadedTailnet>,
    admin_router: axum::Router,
    table: self_host::proxy::RouteTable,
    metrics: self_host::metrics::Metrics,
    store: FileStateStore,
) -> anyhow::Result<()> {
    let certificates = self_host::certificates::CertificateManager::open(
        &file_store::state_dir().join("certificates"),
        &self_host::tls::cert_path(),
        &self_host::tls::key_path(),
    )
    .context("load persisted certificates")?;
    certificates.set_suffix(&dns_suffix);
    let config = self_host::proxy::ProxyConfig {
        cert_path: self_host::tls::cert_path(),
        key_path: self_host::tls::key_path(),
        bind_ip: env::var("SELF_HOST_PROXY_BIND_IP")
            .unwrap_or_else(|_| "0.0.0.0".into())
            .parse()
            .context("invalid SELF_HOST_PROXY_BIND_IP")?,
        https_port: env_port("SELF_HOST_PROXY_HTTPS_PORT", 443),
        http_port: env_port("SELF_HOST_PROXY_HTTP_PORT", 80),
        console_hostname: matches!(proxy.mode, self_host::ConsoleMode::Default)
            .then(|| format!("console.{dns_suffix}")),
    };
    let ports = format!("{} and {}", config.https_port, config.http_port);

    let mut bound = self_host::proxy::bind(config, admin_router, table, metrics)
        .await
        .with_context(|| format!("cannot serve Consumer traffic on {ports}. {}", bind_hint()))?
        .with_trusted_proxies(proxy.trust.ranges())
        .with_certificate_resolver(certificates.resolver())
        .with_challenge_router(certificates.challenge_router());

    let tailnet_name = match preloaded_tailnet {
        Some(tailnet) => {
            certificates.install_tailnet(&tailnet.name, &tailnet.chain, &tailnet.key)?;
            info!("agents reach this Host at https://{}", tailnet.name);
            Some(tailnet.name)
        }
        None => serve_tailnet_name(&certificates).await,
    };

    let tailnet_renewal = match tailnet_name {
        Some(name) => {
            bound = bound.with_tailnet(
                name.clone(),
                std::sync::Arc::new(self_host::tailnet::WhoIs::default()),
            );
            let certificates = certificates.clone();
            Some(tokio::spawn(async move {
                let mut interval =
                    tokio::time::interval(std::time::Duration::from_secs(24 * 60 * 60));
                interval.tick().await;
                loop {
                    interval.tick().await;
                    if let Err(error) = install_tailnet_certificate(&certificates, &name).await {
                        tracing::warn!("could not renew the certificate for {name}: {error:#}");
                    }
                }
            }))
        }
        None => None,
    };

    // Every Hostname outside the Suffix gets a public certificate, read off
    // the Applications once a minute along with the account the Operator
    // saved, so neither a new Hostname nor a changed CA needs a restart.
    let renewal = tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let hostnames = match store.list_applications().await {
                Ok(apps) => self_host::certificates::public_hostnames(&apps, &dns_suffix),
                Err(error) => {
                    tracing::warn!(
                        "could not read the Applications for their certificates: {error}"
                    );
                    continue;
                }
            };
            if let Err(error) = certificates.reconcile_for(hostnames).await {
                tracing::error!(
                    "certificate reconcile failed: {error:#}. Inspect state/certificates and its permissions"
                );
            }
        }
    });
    let result = bound.run().await;
    renewal.abort();
    if let Some(task) = tailnet_renewal {
        task.abort();
    }
    result
}

async fn serve_tailnet_name(
    certificates: &self_host::certificates::CertificateManager,
) -> Option<String> {
    let Some(name) = self_host::tailnet::status()
        .await
        .and_then(|status| status.name)
    else {
        info!(
            "agent access is off: Tailscale is not running here, or the tailnet has HTTPS certificates turned off"
        );
        return None;
    };
    match install_tailnet_certificate(certificates, &name).await {
        Ok(()) => {
            info!("agents reach this Host at https://{name}");
            Some(name)
        }
        Err(error) => {
            tracing::warn!("agent access is off: no certificate for {name}: {error:#}");
            None
        }
    }
}

async fn install_tailnet_certificate(
    certificates: &self_host::certificates::CertificateManager,
    name: &str,
) -> anyhow::Result<()> {
    let (chain, key) =
        self_host::tailnet::issue_certificate(name, &file_store::state_dir().join("tailnet"))
            .await?;
    certificates.install_tailnet(name, &chain, &key)
}

#[cfg(target_os = "macos")]
fn bind_hint() -> &'static str {
    "Find what already holds them with 'lsof -nP -iTCP:80 -iTCP:443'"
}

#[cfg(not(target_os = "macos"))]
fn bind_hint() -> &'static str {
    "Check for a conflict, and grant CAP_NET_BIND_SERVICE to the Platform \
     ('sudo setcap cap_net_bind_service=+ep' on the binary) if it is missing"
}

fn env_port(name: &str, default: u16) -> u16 {
    env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

/// Takes 80 and 443 back from the proxy container older installations run.
///
/// Only the container goes: it holds no Application data, and everything it
/// was configured with — certificates, Hostnames, aliases — is on record and
/// already serving from this process. A Host whose Docker cannot be reached
/// has no such container running either, so there is nothing to release and
/// nothing to wait for.
async fn release_ports_from_legacy_proxy(docker: &dyn DockerRuntime) {
    let name = self_host::apps::system_container_name(bootstrap::LEGACY_PROXY_CONTAINER_ROLE);
    if !docker.container_running(&name).await.unwrap_or(false) {
        return;
    }
    info!("removing the '{name}' container, which holds ports 80 and 443");
    match docker.remove_container(&name).await {
        Ok(()) => {
            info!("ports 80 and 443 released; this Platform serves them itself now");
            discard_generated_proxy_files();
        }
        Err(e) => tracing::warn!(
            "could not remove '{name}': {}. Remove it by hand, then restart the Platform",
            ErrorReport::new(&e)
        ),
    }
}

/// Throws away what an older Platform generated for the proxy it ran.
///
/// The Compose file is the one that matters: it still lists the container
/// just removed, and a `docker compose up` in that directory would hand the
/// ports straight back. The rest is configuration for a program this Host no
/// longer runs. None of it is Application data, and none of it is state — all
/// of it was generated from the records the Platform still has.
fn discard_generated_proxy_files() {
    let config = self_host::paths::platform_config_dir();
    let _ = std::fs::remove_file(config.join("docker-compose.yml"));
    let _ = std::fs::remove_file(config.join("traefik.yml"));
    let _ = std::fs::remove_dir_all(config.join("traefik-dynamic"));
}

/// Clears the `sf-system` bridge an upgrade leaves behind with no members.
///
/// The operating guide used to ask the Operator for `docker network rm
/// sf-system`; that is the daemon's job now, on the same startup pass that
/// takes the ports back from the legacy proxy. Docker refuses to remove a
/// network with members, so a bridge that is somehow still in use is left
/// alone and the warning says so.
async fn remove_legacy_system_network(docker: &dyn DockerRuntime) {
    match docker.remove_network_if_exists("sf-system").await {
        Ok(true) => info!("removed the leftover 'sf-system' bridge"),
        Ok(false) => {}
        Err(e) => {
            tracing::warn!(
                "could not remove the leftover 'sf-system' bridge: {}. Remove it by hand with 'docker network rm sf-system'",
                ErrorReport::new(&e)
            )
        }
    }
}

async fn resolve_server_config(port: Option<u16>) -> (String, String) {
    let api_key = env::var("SELF_HOST_API_KEY").unwrap_or_default();
    let listen_addr =
        env::var("SELF_HOST_LISTEN").unwrap_or_else(|_| format!("127.0.0.1:{OPERATOR_API_PORT}"));

    (api_key, with_port(&listen_addr, port))
}

/// `dir` with its longest existing ancestor resolved, symlinks and all, and
/// the components that do not exist yet appended as given.
fn resolve_existing(dir: &std::path::Path) -> std::path::PathBuf {
    let mut missing = Vec::new();
    let mut existing = dir;
    loop {
        if let Ok(resolved) = std::fs::canonicalize(existing) {
            return missing
                .iter()
                .rev()
                .fold(resolved, |path, part| path.join(part));
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name.to_owned());
                existing = parent;
            }
            _ => return dir.to_path_buf(),
        }
    }
}

/// `--port` replaces the port of the listen address and keeps its host.
fn with_port(listen_addr: &str, port: Option<u16>) -> String {
    match (port, listen_addr.rsplit_once(':')) {
        (Some(port), Some((host, _))) => format!("{host}:{port}"),
        (Some(port), None) => format!("{listen_addr}:{port}"),
        (None, _) => listen_addr.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unauthorized_answer_points_to_use_key() {
        let error = api_error(
            "List failed",
            reqwest::StatusCode::UNAUTHORIZED,
            r#"{"error":"invalid api key","caused_by":[]}"#,
        );
        assert_eq!(
            format!("{error:#}"),
            "List failed (401 Unauthorized): invalid api key. Run 'self-host account use-key' with a current key"
        );
        let ended = api_error(
            "List failed",
            reqwest::StatusCode::UNAUTHORIZED,
            r#"{"error":"invalid api key.","caused_by":[]}"#,
        );
        assert_eq!(
            format!("{ended:#}"),
            "List failed (401 Unauthorized): invalid api key. Run 'self-host account use-key' with a current key"
        );
        let empty = api_error("List failed", reqwest::StatusCode::UNAUTHORIZED, "");
        assert_eq!(
            format!("{empty:#}"),
            "List failed (401 Unauthorized): Run 'self-host account use-key' with a current key"
        );
    }

    #[test]
    fn version_flag_prints_the_package_version() {
        let error = match Cli::try_parse_from(["self-host", "--version"]) {
            Err(error) => error,
            Ok(_) => panic!("expected --version to stop argument parsing"),
        };
        assert_eq!(error.kind(), clap::error::ErrorKind::DisplayVersion);
        assert_eq!(
            error.to_string(),
            format!("self-host {}\n", env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn init_accepts_an_optional_api_key() {
        for key in [None, Some("local"), Some("dev-123_ABC")] {
            let mut args = vec!["self-host", "init", "--dns", "prototype.lan"];
            if let Some(key) = key {
                args.extend(["--api-key", key]);
            }
            let cli = Cli::try_parse_from(args).unwrap();
            let Some(Command::Init { api_key, .. }) = cli.command else {
                panic!("expected init");
            };
            assert_eq!(api_key.as_deref(), key);
        }
    }

    #[test]
    fn init_can_show_the_key_without_initialization_options() {
        let Some(Command::Init { show_key, .. }) =
            Cli::try_parse_from(["self-host", "init", "--show-key"])
                .unwrap()
                .command
        else {
            panic!("expected init");
        };
        assert!(show_key);

        for (flag, value) in [
            ("--dns", "prototype.lan"),
            ("--host-ip", "192.168.1.10"),
            ("--api-key", "local"),
        ] {
            let error = Cli::try_parse_from(["self-host", "init", "--show-key", flag, value])
                .err()
                .expect("show-key must not silently ignore initialization options");
            assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
    }

    #[tokio::test]
    async fn show_key_reads_authoritative_state_while_the_writer_is_open() {
        let path = std::env::temp_dir().join(format!(
            "self-host-show-key-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let writer = FileStateStore::open(&path).unwrap();
        writer
            .store_state("api_key", "test-initial-key")
            .await
            .unwrap();
        assert_eq!(
            read_initial_api_key(path.clone()).await.unwrap(),
            "test-initial-key"
        );
        assert_eq!(
            writer.get_api_key().await.unwrap().as_deref(),
            Some("test-initial-key")
        );
        drop(writer);
        std::fs::remove_dir_all(path).unwrap();
    }

    #[tokio::test]
    async fn show_key_does_not_initialize_a_missing_platform() {
        let path = std::env::temp_dir().join(format!(
            "self-host-show-key-missing-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let error = read_initial_api_key(path.clone()).await.unwrap_err();
        assert!(error.to_string().contains("Run 'self-host init'"));
        assert!(!path.exists());
    }

    /// A Host with something else on port 53 can still serve the API and the
    /// console, so the Operator can work while the conflict is sorted out.
    #[test]
    fn serve_can_leave_dns_to_whatever_already_holds_port_53() {
        let Some(Command::Serve { no_dns, .. }) =
            Cli::try_parse_from(["self-host", "serve"]).unwrap().command
        else {
            panic!("expected serve");
        };
        assert!(!no_dns);

        let Some(Command::Serve { no_dns, .. }) =
            Cli::try_parse_from(["self-host", "serve", "--no-dns"])
                .unwrap()
                .command
        else {
            panic!("expected serve");
        };
        assert!(no_dns);
    }

    #[test]
    fn proxy_trust_is_opt_in_and_accepts_custom_networks() {
        let Some(Command::Serve { trust, .. }) =
            Cli::try_parse_from(["self-host", "serve"]).unwrap().command
        else {
            panic!()
        };
        assert!(!trust.trust_cloudflare);
        assert!(trust.ranges().is_empty());
        let Some(Command::Serve { trust, .. }) = Cli::try_parse_from([
            "self-host",
            "serve",
            "--trust-cloudflare",
            "--trusted-proxy-cidrs",
            "10.0.0.1/32,fd00::/8",
        ])
        .unwrap()
        .command
        else {
            panic!()
        };
        assert!(trust.trust_cloudflare);
        assert_eq!(
            trust.ranges().len(),
            2 + self_host::proxy::ProxyCidr::cloudflare().count()
        );
        assert!(
            Cli::try_parse_from([
                "self-host",
                "serve",
                "--trusted-proxy-cidrs",
                "192.0.2.1/33"
            ])
            .is_err()
        );
    }

    #[test]
    fn serve_supports_no_console_and_tailnet_console_mutually_exclusively() {
        let Some(Command::Serve {
            no_console,
            tailnet_console,
            ..
        }) = Cli::try_parse_from(["self-host", "serve"]).unwrap().command
        else {
            panic!("expected serve");
        };
        assert_eq!(
            console_mode_from_flags(no_console, tailnet_console),
            self_host::ConsoleMode::Default
        );

        let Some(Command::Serve {
            no_console,
            tailnet_console,
            ..
        }) = Cli::try_parse_from(["self-host", "serve", "--no-console"])
            .unwrap()
            .command
        else {
            panic!("expected serve");
        };
        assert_eq!(
            console_mode_from_flags(no_console, tailnet_console),
            self_host::ConsoleMode::Disabled
        );

        let Some(Command::Serve {
            no_console,
            tailnet_console,
            ..
        }) = Cli::try_parse_from(["self-host", "serve", "--tailnet-console"])
            .unwrap()
            .command
        else {
            panic!("expected serve");
        };
        assert_eq!(
            console_mode_from_flags(no_console, tailnet_console),
            self_host::ConsoleMode::TailnetOnly
        );

        assert!(
            Cli::try_parse_from(["self-host", "serve", "--no-console", "--tailnet-console",])
                .is_err()
        );
    }

    /// Two Platforms on one machine, for testing: each its own data
    /// directory and port, given before or after the command.
    #[test]
    fn a_data_directory_and_a_port_pick_one_platform() {
        for args in [
            &["self-host", "-D", "/srv/a", "serve", "-p", "4000"][..],
            &[
                "self-host",
                "serve",
                "--data-dir",
                "/srv/a",
                "--port",
                "4000",
            ][..],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert_eq!(
                cli.data_dir.as_deref(),
                Some(std::path::Path::new("/srv/a"))
            );
            let Some(Command::Serve { port, .. }) = cli.command else {
                panic!("expected serve");
            };
            assert_eq!(port, Some(4000));
        }
        assert_eq!(with_port("0.0.0.0:3721", Some(4000)), "0.0.0.0:4000");
        assert_eq!(with_port("100.1.2.3:3721", Some(4000)), "100.1.2.3:4000");
        assert_eq!(with_port("0.0.0.0:3721", None), "0.0.0.0:3721");
    }

    #[tokio::test]
    async fn the_operator_api_listens_on_loopback_by_default() {
        assert!(env::var("SELF_HOST_LISTEN").is_err());
        assert_eq!(resolve_server_config(None).await.1, "127.0.0.1:3721");
    }

    /// On macOS /tmp is /private/tmp, and only the latter is mounted into
    /// the Colima guest, even for a data directory that does not exist yet.
    #[test]
    fn a_data_directory_resolves_symlinks_above_missing_parts() {
        let base = std::env::temp_dir().join(format!("sh-resolve-{}", std::process::id()));
        std::fs::create_dir_all(base.join("real")).unwrap();
        let link = base.join("link");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(base.join("real"), &link).unwrap();

        let resolved = resolve_existing(&link.join("new").join("platform"));

        let real = std::fs::canonicalize(base.join("real")).unwrap();
        assert_eq!(resolved, real.join("new").join("platform"));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn init_rejects_keys_that_cannot_be_used_as_bearer_tokens() {
        for key in ["", " ", "local dev", "local\n", "local\t", "olá"] {
            assert!(Cli::try_parse_from(["self-host", "init", "--api-key", key]).is_err());
        }
    }

    #[test]
    fn init_preserves_an_existing_api_key() {
        assert!(check_existing_api_key("local", None).is_ok());
        assert!(check_existing_api_key("local", Some("local")).is_ok());
        let error = check_existing_api_key("saved-secret", Some("different-secret"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("init cannot change it"));
        assert!(!error.contains("saved-secret"));
        assert!(!error.contains("different-secret"));
    }

    /// The layers, not the rendering: `{:?}` on an anyhow error also carries a
    /// backtrace wherever `RUST_BACKTRACE` is set, and CI sets it.
    #[test]
    fn an_api_failure_comes_back_as_a_chain() {
        let body = r#"{"error":"failed to deploy the Application",
                       "caused_by":["failed to pull image 'b'",
                                    "Error response from daemon"]}"#;

        let err = api_error(
            "Deploy failed",
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            body,
        );

        let layers: Vec<String> = err.chain().map(|layer| layer.to_string()).collect();

        assert_eq!(
            layers,
            [
                "Deploy failed (500 Internal Server Error)",
                "failed to deploy the Application",
                "failed to pull image 'b'",
                "Error response from daemon",
            ]
        );
    }

    #[test]
    fn a_body_that_is_not_a_report_is_still_the_failure() {
        let err = api_error(
            "List failed",
            reqwest::StatusCode::BAD_GATEWAY,
            "  gateway down  ",
        );

        assert_eq!(err.to_string(), "List failed (502 Bad Gateway)");
        assert_eq!(err.source().unwrap().to_string(), "gateway down");
    }

    #[test]
    fn remote_ca_requires_the_expected_fingerprint() {
        let actual = "AA:BB:CC";

        assert!(fingerprints_match("aa bb cc", actual));
        assert!(!fingerprints_match("AA:BB:CD", actual));
    }

    #[test]
    fn remote_ca_url_accepts_a_hostname_or_base_url() {
        assert_eq!(
            remote_ca_url("console.home.lan").unwrap(),
            "https://console.home.lan/ca.pem"
        );
        assert_eq!(
            remote_ca_url("https://console.home.lan/").unwrap(),
            "https://console.home.lan/ca.pem"
        );
        assert!(remote_ca_url("http://console.home.lan").is_err());
    }

    #[test]
    fn bootstrap_cli_config_uses_the_public_https_endpoint() {
        let result = BootstrapResult {
            dns_suffix: "home.lan".into(),
            api_key: "secret".into(),
            api_listen_addr: "0.0.0.0:3721".into(),
            host_ip: "192.168.1.10".into(),
            host_addresses: vec!["192.168.1.10".parse().unwrap()],
            execution_unavailable: None,
        };

        let config = cli_config_from_bootstrap(&result);

        assert_eq!(config.api_base_url, "https://console.home.lan");
        assert_eq!(config.api_key, "secret");
    }

    #[test]
    fn log_format_defaults_to_json_and_accepts_global_flag() {
        let default_cli = Cli::try_parse_from(["self-host"]).unwrap();
        assert_eq!(default_cli.log_format, LogFormat::Json);
        assert_eq!(
            log_output_for(default_cli.command.as_ref()),
            LogOutput::Stdout
        );
        assert_eq!(default_log_level(default_cli.command.as_ref()), "info");

        for args in [
            &["self-host", "--log-format=pretty", "serve"][..],
            &["self-host", "serve", "--log-format", "pretty"][..],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert_eq!(cli.log_format, LogFormat::Pretty);
            assert_eq!(log_output_for(cli.command.as_ref()), LogOutput::Stdout);
            assert_eq!(default_log_level(cli.command.as_ref()), "info");
        }

        let uninstall = Cli::try_parse_from(["self-host", "uninstall", "--force"]).unwrap();
        assert_eq!(
            log_output_for(uninstall.command.as_ref()),
            LogOutput::Stderr
        );
        assert_eq!(default_log_level(uninstall.command.as_ref()), "warn");

        let apps_list = Cli::try_parse_from(["self-host", "apps", "list"]).unwrap();
        assert_eq!(
            log_output_for(apps_list.command.as_ref()),
            LogOutput::Stderr
        );
        assert_eq!(default_log_level(apps_list.command.as_ref()), "info");

        assert!(Cli::try_parse_from(["self-host", "--log-format=xml"]).is_err());

        use clap::CommandFactory;
        let cmd = Cli::command();
        let arg = cmd
            .get_arguments()
            .find(|a| a.get_id() == "log_format")
            .expect("log_format argument");
        assert_eq!(arg.get_env(), Some(std::ffi::OsStr::new(LOG_FORMAT_ENV)));
    }

    #[test]
    fn cli_parses_native_replicas_scale_status_and_slot_targeting() {
        let add = Cli::try_parse_from([
            "self-host",
            "apps",
            "add",
            "--name",
            "gh-runner",
            "--native-command",
            "/bin/sh",
            "--native-command",
            "-c",
            "--native-command",
            "exec ./run.sh",
            "--working-dir",
            "runner",
            "--replicas",
            "3",
            "--unpublished",
        ])
        .unwrap();
        match add.command {
            Some(Command::Apps {
                command:
                    AppsCommand::Add {
                        name,
                        native_command,
                        working_dir,
                        replicas,
                        unpublished,
                        ..
                    },
            }) => {
                assert_eq!(name, "gh-runner");
                assert_eq!(native_command, vec!["/bin/sh", "-c", "exec ./run.sh"]);
                assert_eq!(working_dir.as_deref(), Some("runner"));
                assert_eq!(replicas, 3);
                assert!(unpublished);
            }
            _ => panic!("unexpected command"),
        }

        let scale = Cli::try_parse_from(["self-host", "apps", "scale", "gh-runner", "4"]).unwrap();
        assert!(matches!(
            scale.command,
            Some(Command::Apps {
                command: AppsCommand::Scale { name, replicas: 4 }
            }) if name == "gh-runner"
        ));

        let status =
            Cli::try_parse_from(["self-host", "apps", "status", "gh-runner", "--slot", "2"])
                .unwrap();
        assert!(matches!(
            status.command,
            Some(Command::Apps {
                command: AppsCommand::Status { name, slot: Some(2) }
            }) if name == "gh-runner"
        ));

        let stop =
            Cli::try_parse_from(["self-host", "apps", "stop", "gh-runner", "--slot", "2"]).unwrap();
        assert!(matches!(
            stop.command,
            Some(Command::Apps {
                command: AppsCommand::Stop { name, slot: Some(2) }
            }) if name == "gh-runner"
        ));

        let logs = Cli::try_parse_from(["self-host", "logs", "gh-runner", "--slot", "2"]).unwrap();
        assert!(matches!(
            logs.command,
            Some(Command::Logs { app, slot: Some(2) }) if app == "gh-runner"
        ));
    }
}
