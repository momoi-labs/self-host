<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/lockup-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="assets/brand/lockup-light.svg">
    <img alt="self-host" src="assets/brand/lockup-light.svg" width="360">
  </picture>
</h1>

self-host runs on one machine on your LAN, called the Host. It gives each
Application its own name, such as `https://blog.home.lan`, serves DNS and HTTPS
for those names, and issues the certificates your devices trust. Nothing
outside the Host is needed for that local setup.

## What the Platform does

- **Applications.** Deploy a container image, a Compose file, a local build
  path, or a Git repository. Each Application answers at its own
  `https://<name>.home.lan`. A native Application runs as a process tree under
  its own account, with no container.
- **Databases.** Managed PostgreSQL 16, 17, 18 and 19 runs as a private container.
  For each connection, the Platform creates a database and a login, and stores
  the connection in a variable the Application reads, usually `DATABASE_URL`.
  A server can run a custom image, for extensions the official image lacks.
- **Custom images.** An image recipe carries its own Dockerfile. Setup commands
  run during the build, and you can edit the generated Dockerfile by hand
  ([ADR-0022](docs/adr/0022-custom-images-hand-over-their-dockerfile.md)).
- **DNS records.** The console shows and edits the zone. A name points where its
  record says, and a record can move
  ([ADR-0025](docs/adr/0025-names-are-records-and-a-machine-joins-the-lan.md),
  [ADR-0026](docs/adr/0026-a-machine-is-its-record-a-record-can-move-and-a-name-is-a-label.md)).
- **Routes.** The Routes page lists each hostname and path the proxy answers.
  A change applies at once, without a rebuild or restart.
- **Certificates.** A private CA issues a wildcard certificate for the DNS
  Suffix. With an ACME account saved in Settings, every hostname outside the
  Suffix gets a public certificate
  ([public certificates](docs/public-certificates.md)).
- **Virtual machines (macOS).** A persistent Ubuntu or Oracle Linux workspace
  with its own name and address on the LAN. It is not an Application
  ([ADR-0023](docs/adr/0023-virtual-machines-run-on-apple-virtualization.md)).
- **Event history.** The console keeps a history of platform events and audit
  records.
- **Host access.** The console's Host page opens a shell on the Host, as the
  account the Platform runs under, and on a Mac its screen through Screen
  Sharing, in a window of its own. Both are off until you turn them on in
  Settings ([ADR-0033](docs/adr/0033-the-console-shows-the-macs-screen-through-screen-sharing.md)).

## How it fits together

You run one daemon, `self-host serve`. It owns the DNS server, the proxy, the
certificates and the state. For each Application it starts the runtime that
fits: Docker for container Applications and managed databases, a supervisor for
native Applications, and Lima for virtual machines on macOS.

```mermaid
flowchart LR
  operator(["Operator<br/>console or CLI"])
  consumer(["Consumer<br/>any device on the LAN"])
  upstream["Upstream DNS<br/>1.1.1.1 and 1.0.0.1"]

  subgraph host["Host"]
    subgraph daemon["self-host serve"]
      api["Operator API and console<br/>port 3721, loopback only"]
      worker["Task worker"]
      dns["DNS server<br/>port 53"]
      proxy["HTTP and HTTPS proxy<br/>ports 80 and 443"]
      certs["Private CA and certificates"]
      state[("Platform State<br/>SQLite file")]
    end

    docker["Docker runtime<br/>Docker Engine, or Colima on macOS"]
    supervisor["Native supervisor<br/>s6, one account per Application"]
    lima["Lima<br/>macOS only"]

    subgraph apps["Applications"]
      containers["Container Applications<br/>image, Compose, custom image, Git build"]
      databases["Managed PostgreSQL<br/>container"]
      natives["Native Applications<br/>process trees"]
    end

    vms["Virtual machines<br/>not Applications"]
  end

  operator -->|"API key"| api
  api --> state
  api --> worker
  worker --> docker
  worker --> supervisor
  worker --> lima
  docker --> containers
  docker --> databases
  supervisor --> natives
  lima --> vms
  consumer -->|"DNS lookups"| dns
  dns -->|"names outside the DNS Suffix"| upstream
  consumer -->|"https://name.home.lan"| proxy
  proxy --> certs
  proxy -->|"Web Target"| containers
  proxy -->|"loopback port"| natives
```

## Features by operating system

| Feature | Linux | macOS |
| --- | --- | --- |
| Container Applications (image, Compose, local build) | Yes, with Docker | Yes. The installer sets up Colima unless Docker already runs |
| Git repository builds | Yes, with Docker or native runtime | Yes, with Docker or native MVP |
| Custom image builds | Yes, with Docker | Yes, with Docker |
| Managed PostgreSQL | Yes | Yes |
| Native Applications | Yes, after the native supervisor is installed | MVP, through a restricted helper |
| Resource limits, metrics and terminal for native Applications | Yes | No |
| Managed PostgreSQL connections for native Applications | Yes | No |
| Virtual machines | No | Yes, on Apple Silicon with macOS 13 or later |
| DNS server and Zone | Yes. `setup-dns` configures systemd-resolved, other resolvers need manual setup | Yes. `setup-dns` writes `/etc/resolver` |
| HTTP and HTTPS proxy, local CA | Yes | Yes |
| Public certificates (ACME) | Yes, needs public DNS and inbound port 80, or a deSEC zone for DNS validation | Yes, same needs |
| Platform starts at boot | Not set up by the installer. Add a systemd unit yourself | Yes. The installer installs LaunchDaemons, so no login is needed |

- Native Applications on macOS are an MVP. The
  [validation record](docs/macos-native-applications.md) lists the checks and
  release gates.
- Linux native Applications need cgroup v2 with the cpu, memory and pids
  controllers.
- Virtual machines run only on macOS. The Lima template asks for Apple
  Virtualization (`vmType: vz`), and only macOS provides it.

## Install

### macOS

```bash
curl -fsSL https://raw.githubusercontent.com/momoi-labs/self-host/main/install.sh | bash
```

The installer puts the binary in place. It sets up Colima for Docker unless a
Docker runtime already answers `docker info`. It also configures the DNS
resolver and the CA, and installs the LaunchDaemons. The installer resolves
`latest`. To pin a version, pass it after `bash -s --`.

You need Homebrew unless Docker already runs, and the Xcode Command Line Tools
to build `socket_vmnet`. The prerequisites and the Host record are in
[docs/macos-host.md](docs/macos-host.md).

Do not use the Homebrew cask for a Host. It installs the binary only, so the
Host gets no native supervision and no launch at boot. The cask is tracked in
[#169](https://github.com/momoi-labs/self-host/issues/169).

### Linux

Download the package for your distribution and architecture, plus
`checksums.txt`, from [GitHub Releases](https://github.com/momoi-labs/self-host/releases).
Verify it with `sha256sum --check --ignore-missing checksums.txt`, then install:

```bash
sudo pacman -U ./self-host-bin-<version>-1-<arch>.pkg.tar.zst # Arch / Omarchy
sudo apt install ./self-host-bin_<version>_<arch>.deb       # Debian / Ubuntu
sudo dnf install ./self-host-bin-<version>-1.<arch>.rpm      # Fedora
```

Install a newer release's file the same way to upgrade. Remove it with
`sudo pacman -R self-host-bin`, `sudo apt remove self-host-bin`, or
`sudo dnf remove self-host-bin`. AUR publication is disabled.

Packages keep Platform State and install the binary, a capability-free native
build copy and the s6 tools. They do not configure Docker, DNS, daemon startup
or native supervision. After each install or upgrade, grant only the main
binary the bind privilege with
`sudo setcap cap_net_bind_service=+ep /usr/bin/self-host`, or use the systemd
setting described under [DNS](#dns).

Native Applications on Linux need the `self-host-native.service` unit. The
script installer creates it when you run it with `SELF_HOST_NATIVE=1`.
Packages do not. See [docs/native-applications.md](docs/native-applications.md).

Supported platforms: macOS (Intel and Apple Silicon) and Linux (amd64 and
arm64).

## Quick start

On Linux, or with the script installer and `SELF_HOST_BINARY_ONLY=1`:

```bash
self-host init
self-host serve # keep running; use another terminal for the next command
self-host setup-dns # Linux with systemd-resolved; the macOS installer does this
self-host trust-ca # trust the Platform CA; the macOS installer does this
```

Then open `https://console.<your-dns-suffix>`, which is `https://console.home.lan`
by default.

`init` generates a random API key and saves it for the CLI and the first
passkey. To
choose the key, pass `--api-key`. For a local test:

```bash
self-host init --dns prototype.lan --api-key local
```

Running `init` again accepts the same key or no key. It rejects a different key
without replacing the saved one. To print the saved key, run
`self-host init --show-key`. That reads Platform State only, so it works while
the daemon runs or stopped. After the first passkey login the key is retired,
and `--show-key` says so.

Deploy a container image or a Compose file from the CLI:

```bash
self-host apps add --name blog --image nginx:alpine
self-host apps add --name hermes --compose-file hermes.yml --web-port 9119
self-host apps stop hermes && self-host apps start hermes
```

The CLI also manages routes, Virtual machines and managed databases:

```bash
self-host routes add-alias blog www.home.lan
self-host routes add-path blog /api --strip-prefix
self-host vms create --name workbench --ssh-key ~/.ssh/id_ed25519.pub
self-host db create --name main && self-host db connect main --app blog
self-host db backup enable main --keep-days 14
```

Run `self-host <command> --help` for the rest. Native Applications are created
in the console. The supported Compose subset is in
[docs/compose-applications.md](docs/compose-applications.md), and the Hermes
workflow is in [docs/hermes.md](docs/hermes.md).

### DNS

`serve` starts DNS before Docker is ready. It answers on port 53, over UDP and
TCP. On Linux it listens at the saved Host IP. On macOS it listens on every
interface, because that is the only privileged bind the Operator gets there
([ADR-0017](docs/adr/0017-host-native-dns.md)). Names under the DNS Suffix
resolve locally. Other names go to Cloudflare (`1.1.1.1` and `1.0.0.1`). The
configuration is in `~/.config/self-host/dns.json`. Restart `serve` after you
change it, and keep the Host IP fixed.

On Linux, the installer grants the binary `CAP_NET_BIND_SERVICE`. For a binary
built from source, run `sudo setcap cap_net_bind_service=+ep /path/to/self-host`
after each rebuild. If you run the Platform as a systemd system unit under the
Operator's account, add `AmbientCapabilities=CAP_NET_BIND_SERVICE` under
`[Service]` instead. The installer does not configure Linux supervision.

A minimal unit for `/etc/systemd/system/self-host.service`:

```ini
[Unit]
Description=self-host platform daemon
After=network-online.target docker.service
Wants=network-online.target
Requires=docker.service

[Service]
# The Operator's account: the daemon keeps its state in that home directory.
User=operator
AmbientCapabilities=CAP_NET_BIND_SERVICE
ExecStart=/usr/bin/self-host serve
Restart=always
RestartSec=5
LimitNOFILE=65536

[Install]
WantedBy=multi-user.target
```

Replace `operator` with the account that ran `self-host` during setup.
Each proxied connection uses one open file. `serve` raises its soft limit
to the hard limit at start, and `LimitNOFILE` sets both, so a CDN that keeps
many connections open cannot exhaust the systemd default of 1024.

On Linux with systemd-resolved, `self-host setup-dns` installs
`self-host-dns.service`. It routes only the DNS Suffix to the Host. The service
restores that route at boot and when systemd-resolved restarts. It does not
depend on the binary or the worktree path. Run the command again to repair the
configuration. `serve` warns when Host DNS does not resolve. Other Linux
resolvers need manual configuration.

On macOS, `setup-dns` writes `/etc/resolver/<dns-suffix>`. mDNSResponder reads it
and sends only the DNS Suffix to the Platform's DNS on loopback. The file
survives LAN address changes and reboots.

Stop the daemon before you reset or uninstall. Remove the Host DNS configuration
with:

```bash
sudo systemctl disable --now self-host-dns.service    # Linux
sudo rm /etc/systemd/system/self-host-dns.service
sudo systemctl daemon-reload
sudo rm "/etc/resolver/<your-dns-suffix>"             # macOS
```

## Platform state

Your configuration lives in `~/.config/self-host/state/`. The daemon keeps it in
one SQLite file, `platform.db`. Each Compose definition stays as a file under
`applications/<id>/`. There is no database server to run. The console, the API
and your saved settings work when Docker is missing or stopped.

Docker runs the container Applications. The Platform's own proxy serves HTTP
and HTTPS on ports 80 and 443.

Backup, restore and upgrades are in [docs/operating.md](docs/operating.md).

## Operator account and passkeys

The Platform has one Operator account. It logs in to the console with passkeys,
and has no password. API keys stay for machines: the CLI, MCP and agents.

Passkeys work only at `https://console.<your-dns-suffix>/console`. A login on
any other name, such as `localhost` or the tailnet name, is refused. The
passkeys belong to that name, so changing the DNS Suffix voids every passkey.
After a change, run `self-host account recover` and register a new one.

The first passkey is set up with the Platform's API key. The first passkey
login retires that key for good: the Platform refuses it from then on, and does
not take it back from `SELF_HOST_API_KEY` or `self-host init` after a restart.
After that, only a
logged-in console session adds a passkey, and it asks the passkey you used to
confirm. The account keeps at least one passkey. A synced passkey works on
every device you sign in to, and a second passkey is a backup.

Creating a Person key, or any key with the `host` scope, needs a logged-in
session and a fresh passkey confirmation for that exact key. An API key alone,
the Platform's own key included, cannot create one. The key and its history
event record which passkey authorized it.

### Give the CLI its own key

The CLI used the Platform key, so after the first login it needs a Person key.
The console offers to create one right after that login, or create one in
Settings, API keys. Then run this on the Host and paste the key:

```bash
self-host account use-key
```

It checks the key against the Platform and saves it in the CLI config.

### Serve passkeys on another name

`SELF_HOST_CONSOLE_ORIGIN` replaces the console name with a full HTTPS origin,
such as `https://host.example.ts.net:8443`. Passkeys then belong to that name.
Use it only when `console.<your-dns-suffix>` cannot reach the Host.

### Restrict or disable the console

By default the daemon serves the console on `console.<your-dns-suffix>` (and
the legacy `admin.` alias). For a Host that publishes Applications on the
internet, two mutually exclusive flags on `self-host serve` control console
exposure without affecting Applications on ports 80 and 443:

- **`self-host serve --tailnet-console`** serves the console only on the Host's
  Tailscale name (`https://<host>.<tailnet>.ts.net/console`). It disables
  `console.<your-dns-suffix>`, `admin.<your-dns-suffix>` and the HTTP `/setup`
  page on the proxy, refuses requests to the tailnet name from peers outside
  the tailnet, and automatically binds passkeys to the tailnet origin. It
  requires Tailscale with MagicDNS and HTTPS certificates enabled (plus
  `sudo tailscale set --operator=$USER` once) and stops startup if the tailnet
  certificate cannot be obtained. Switching an existing Host to
  `--tailnet-console` changes the console address, so run
  `self-host account recover` once on the Host to register a passkey on the
  tailnet name.
- **`self-host serve --no-console`** disables the web console completely:
  console pages, browser passkey login, `console.<your-dns-suffix>`,
  `admin.<your-dns-suffix>` and HTTP `/setup` are not served. Published
  Applications, the loopback Operator API on port 3721 and tailnet agent access
  keep working.

### Recover the account

If every passkey is lost, or the DNS Suffix changed, run this on the Host while
the Platform runs, as the account the Platform runs under:

```bash
self-host account recover
```

It prints a setup key and the console address. The setup key works once, for
15 minutes, and does nothing but register a passkey. The command reaches the
daemon on the Host itself and proves it can read the Platform state, so it
does not work from another machine.

## Agent access over Tailscale

An AI agent such as Claude Code or Codex can configure the Platform through its
MCP server at `/mcp`. Agents reach it only on the Host's tailnet name, over
HTTPS. Port 3721 listens on loopback, so nothing on the LAN reaches the API
without TLS.

Agent access needs Tailscale on the Host, with MagicDNS and HTTPS certificates
turned on for the tailnet. The daemon reads the Host's name from
`tailscale status` and gets its certificate with `tailscale cert`. The account
that runs the daemon needs that right: run `sudo tailscale set --operator=$USER`
once. Without Tailscale, the Platform works as before and agent access stays
off. The certificate is public, so the machine name appears in certificate
transparency logs.

Create the key in the console, under Settings > API keys. Choose the kind
Agent. An agent key has scopes, expires in 30 days by default and in 365 days
at most, and can be bound to one tailnet device. It cannot manage keys or
settings, read secrets, reach the Host's disk or delete anything, unless you
give it the `host` scope. That scope is off by default. It lets the key change
bind mounts, read secrets and edit Git sources on the Host, and it adds the MCP
tool `update_source`, which changes a Git Application's source (such as a build
arg) and rebuilds it. Creating a key with that scope needs a passkey
confirmation in the console. The console login refuses an agent key. Then, on a machine on the tailnet:

```bash
export SELF_HOST_AGENT_KEY=...   # shown once, when the key is created
claude mcp add --transport http self-host https://<host>.<tailnet>.ts.net/mcp \
  --header "Authorization: Bearer ${SELF_HOST_AGENT_KEY}"
```

Keep the CLI configuration, which holds the admin key, off machines where an
agent runs.

## Local HTTPS

Bootstrap creates one private CA and a wildcard certificate for the chosen DNS
Suffix. The CA stays the same until `self-host reset` removes the Platform.

Trust the CA on the Host:

```bash
self-host trust-ca
```

On another machine, configure its DNS first. Then install the binary only, and
the public CA directly from the Host. Without `SELF_HOST_BINARY_ONLY=1`, the
macOS installer would set that machine up as a Host:

```bash
curl -fsSL https://raw.githubusercontent.com/momoi-labs/self-host/main/install.sh | SELF_HOST_BINARY_ONLY=1 bash
self-host trust-ca --from console.home.lan --fingerprint <sha256-from-host>
```

Get the fingerprint that `self-host init` prints through a trusted channel. The
command downloads only `/ca.pem`, and it refuses a mismatch before it changes
the Consumer's trust store. Fully restart any browser that was open during the
installation. Never copy `ca-key.pem` or `key.pem` to another device.

The Host and every Consumer must resolve the DNS Suffix through the Platform's
DNS. `self-host init` prints the exact Host command and the DNS address to set
on the router or on each Consumer.

## Documentation

- [Product vision](docs/vision.md) and [MVP plan](docs/mvp-plan.md). The plan
  describes upcoming work, not capabilities that already exist.
- [CONTEXT.md](CONTEXT.md) defines the domain language.
- [Operating the Platform](docs/operating.md) covers backup, restore and upgrades.
- [The macOS Host](docs/macos-host.md) and
  [native Applications on macOS](docs/macos-native-applications.md).
- [Native Applications on Linux](docs/native-applications.md).
- [Compose Applications](docs/compose-applications.md),
  [managed PostgreSQL](docs/managed-postgresql.md),
  [builds from Git](docs/git-source-builds.md),
  [public certificates](docs/public-certificates.md) and
  [virtual machines](docs/virtual-machines.md).
- [Architecture decisions](docs/adr/).

Docs, issues, and PRs are English-only.
