# self-host

## 0.30.0

### Minor Changes

- 3966d03: Applications now receive the client address in `X-Real-IP` and
  `X-Forwarded-For`. Enable `--trust-cloudflare` or set `--trusted-proxy-cidrs`
  to accept `CF-Connecting-IP` from known proxies. On deploy, the Platform sets
  `SELF_HOST_PROXY_IP` to the Application's bridge gateway.
  
  New deployments of non-root images drop all capabilities and block privilege
  gains. Upgrading the Platform leaves running containers alone. Single-image
  deployments keep Variable values out of command arguments. Docker reads
  single-line values from a private file and inherits multiline values from
  its process environment.
  
  The proxy limits header reads to 15 seconds. The Tailscale console checks
  node membership in every mode, and public peers cannot open HTTP setup by IP.

## 0.29.2

### Patch Changes

- fe9ec48: The console moves to Kiso 1.20 and Kiso React 0.41. Links and button labels
  use refined accent colors, selected table rows show a stripe, and the action
  bar at the bottom of a form uses the same muted band as a card footer. The
  console pages now load Inter, DM Sans and JetBrains Mono from their own head,
  so text keeps the same fonts.

## 0.29.1

### Patch Changes

- 64fb518: The Update dialog of a Git Application stays usable when the app is many
  commits behind. The header and the buttons stay in place, the commit list
  scrolls inside the dialog, and Change branch or tag shows its field without
  scrolling past every commit.
- 53beead: An Application stays online when a deploy fails before replacing or stopping
  its containers. The console shows "Last deploy failed" and offers Retry.

## 0.29.0

### Minor Changes

- c177933: Docker builds of Git Applications no longer stop after a fixed 10 minutes.
  Settings > General > Docker build timeouts sets how long `docker build` may
  run, 15 minutes by default, and how long an image pull or inspect may run,
  10 minutes by default. Each accepts 1 minute to 6 hours. The
  `--build-timeout` and `--image-timeout` flags pin either value. An
  Application can set its own build timeout in its build settings, the API's
  `git.build_timeout` field, or the MCP `update_source` tool. A build that
  runs out of time names the limit it reached.
- e6de544: Native Applications can run parallel slots. Set `replicas` on an unpublished
  native Application without a Git source, and the Platform supervises that many
  independent copies. Slot 1 keeps the Application's current service and working
  directory. Slots 2 and up run as `<id>-<n>` in `slots/<n>`, each with its own
  `SELF_HOST_SLOT` variables. Scaling up or down leaves running slots alone, and
  start, stop, restart, status and logs can target one slot.

## 0.28.0

### Minor Changes

- afbe7cc: Added `--no-console` and `--tailnet-console` to `self-host serve`.
  `--no-console` disables the web console, browser passkey login, public
  `console.`/`admin.` proxy routes and HTTP `/setup` while keeping published
  Applications, the loopback Operator API and tailnet agent access running.
  `--tailnet-console` serves the console only on the Host's Tailscale name
  (`https://<host>.<tailnet>.ts.net`), disables the public console routes and
  HTTP `/setup`, refuses non-tailnet peers on the proxy, and binds passkeys to
  the tailnet origin automatically.
- 60788fe: Git builds now inject `SELF_HOST_GIT_COMMIT`, `SELF_HOST_GIT_BRANCH`, and `SELF_HOST_GIT_TAG` automatically while keeping `.git` removed from the build context. Container and Compose builds receive them as build arguments, and native Git builds receive them as build environment variables. `SELF_HOST_GIT_BRANCH` is omitted when the selected ref does not resolve to a branch, `SELF_HOST_GIT_TAG` is omitted when no tag points at the built commit, and user-supplied build arguments, Compose `build.args`, or Application Variables always override the injected values.

### Patch Changes

- e2a2ab3: The console shows the release tag only on a release build. Any other
  build shows `snapshot` and its commit, so a snapshot on a server is easy
  to tell apart from a release.
- b77181c: Git builds now show their real output. A container or Compose Git deploy
  records its checkout, build and start as stages, and the console's Last
  update tab shows each stage's build log. A failed build names Docker's own
  error, such as `"/.git": not found`, instead of saying the output was
  withheld. Credentials, build secrets, registry auth, secret-named build
  arguments and Host paths are cut out before any line is stored.

## 0.27.0

### Minor Changes

- fb56b34: MCP adds a `disconnect_database` tool. An agent with database write access
  can disconnect an Application from a PostgreSQL server, the same as
  **Disconnect** in the console.

### Patch Changes

- aa2c76c: The CLI no longer says "Database not found" when the API key is invalid. A
  401 answer now says to run `self-host account use-key` with a current key,
  and an answer that is not JSON names the status and content type and asks
  you to check `api_base_url`.
- 75f09ca: On a phone, the database Connections table hides the Database and Variable
  columns, so the Actions menu fits on screen. **View** still shows both.
- 675e739: After you remove a database, the console goes back to the Databases list.
  Before, the page stayed on "Failed" with "Application is down" until you left
  it by hand.
- f3233c8: The Remove database dialog shows the name to type in a monospace font and
  accepts it in any letter case, with spaces around it ignored. Phones no
  longer capitalize or autocorrect the field.
- a584fd1: On a phone, the database Summary diagram no longer squeezes the server node
  under its volume. The diagram keeps each node's width and scrolls inside
  its own box.
- d822900: The MCP `backup_settings` tool now declares `enabled` as a boolean and
  `keep_days` as an integer, so an agent can turn backups on or off. Before,
  the schema listed only `id`, and clients sent `enabled` as a string that the
  API rejected.
- b2810c5: A PostgreSQL server with consumers can back up again. Its only network was
  the internal one shared with its consumers, so pgBackRest could not resolve
  or reach the bucket and failed with error [049]. While backups are on, or
  while they are turning on, the server also joins its own bridge network. No
  other Application joins it, and the server still publishes no port. The
  Summary tab says "Private, outbound for backups" when this applies.
- ec7219f: Connecting a database to an Application that keeps restarting no longer
  fails on "network sandbox not found". The Application gets the network the
  next time it starts. A failed connection that still holds the Variable is
  named in the error, with the step to clear it. Disconnect asks you to stop
  a restarting consumer first, so the cleanup does not fail halfway.

## 0.26.0

### Minor Changes

- 1ff0ac1: Managed PostgreSQL adds PostgreSQL 19 and makes it the default for new
  servers. The backups image and the PostgreSQL custom image template now
  install the CA certificates, so pgBackRest can reach S3-compatible storage
  over HTTPS. Turning backups on refuses a custom image without them and names
  the lines to add.
  
  A new server now runs the Platform image `postgres-<major>-backups` from the
  start, and keeps it when backups turn off. The database page says when a
  newer build of the server's image exists, and its Update button recreates the
  server on it. An existing server on the official image or an old backups
  image moves the same way.

### Patch Changes

- 307f8d3: Upgrade the console to Kiso 1.17 and kiso-react 0.39, move to the SNES
  neutral palette with mono technical text, segmented progress bars, small
  rounded bracketed panels on a quiet guides background, and recolour the
  brand lockup and symbol to match the new surfaces.

## 0.25.0

### Minor Changes

- 4e5aeb6: Adopt the Momoi Labs OpenTelemetry-aligned structured logging standard. The
  daemon now emits flat NDJSON logs to stdout by default, with a compact
  human-readable terminal mode via `--log-format=pretty` or
  `SELF_HOST_LOG_FORMAT=pretty`. CLI subcommands send tracing logs to stderr so
  command output on stdout stays clean. HTTP API and reverse proxy requests
  correlate W3C `traceparent` headers, echo `traceparent` and `x-request-id` on
  responses, and log structured completion events without query strings.
- c3d52cc: New LAN CAs, LAN certificates and public ACME certificates use ECDSA P-384
  keys. Existing P-256 certificates keep loading and serving until you rotate
  them or they renew on schedule. Nothing rotates on boot.
  
  `self-host certificates rotate-lan` issues a new LAN certificate under the
  same CA while the Platform is stopped, and `--include-ca` also replaces the
  LAN CA. Both copy the previous files aside first, build and check the new set
  in a staging directory, and print the old and new CA fingerprints. If the
  swap fails, the previous set is restored. If that fails too, the error and
  the boot check name the backup directory to copy back by hand. The daemon
  refuses to start while a rotation is unfinished or the LAN files do not
  match. The backup holds the previous private keys, so remove it once the new
  certificates work. `--dry-run` checks the current set and writes nothing.
  Symlinked LAN certificate files are refused.
  
  `self-host certificates renew [--hostname <name>]` and
  `POST /certificates/renew` ask the daemon to renew public certificates on its
  next reconcile. The request survives a daemon restart and is recorded in the
  event history. The current certificate keeps serving if the renewal fails. A
  name still backing off after a failed attempt is refused with `429` when asked
  for by name, and left out when every name is renewed. A name that no
  Application or setting manages any more is refused with `404`.
- 08d802b: TLS now uses the aws-lc-rs crypto provider and prefers the post-quantum
  `X25519MLKEM768` key exchange. Clients that offer it get a hybrid
  post-quantum handshake. Classical clients still negotiate `X25519`, and
  TLS 1.2 clients keep working. Existing P-256 certificates load and serve
  unchanged. Linux release binaries now build natively on x86_64 and arm64
  Ubuntu 24.04 runners.

## 0.24.0

### Minor Changes

- bf449a6: The console adds External apps from Routes. Pick **External app** as the
  destination, enter the LAN upstream and press **Fetch fingerprint**. The
  console shows the certificate the device presents, compares it with a
  fingerprint you typed, and saves it as the pin once you confirm it matches
  the device. The Routes HTTP column now probes External apps through their
  pin.

### Patch Changes

- 583c72a: The console has a new layout.
  
  The sidebar now has groups. Workloads holds Apps, Databases, Machines and
  Images. Network holds Routes and DNS. System holds Events, Host and
  Settings. Apps, Databases and Machines show a red count when a workload has
  failed.
  
  The Overview is now a triage screen. A Needs attention card lists every
  failed workload with its error and a button to open it. One card shows
  workloads up, Host load, proxy traffic and DNS queries. Below them, Top
  workloads ranks apps, databases and machines by resource use, and Recent
  activity shows the latest events and running operations.
  
  Apps and Machines have their own list pages, with search and a status
  filter. A detail screen's breadcrumb leads back to its list.
  
  A failed application or database says "Failed" once, in the status badge.
  The loud alert stays while the workload is down. A failed deploy on a
  workload that still runs gets a quiet alert.
  
  The console moves to Kiso's default look with the stone accent: square
  frames, corner ticks and a soft shadow on the outermost panel only, and a
  quiet solid background. Tables have a single frame. A table inside a card or
  a detail tab no longer draws a second border or shadow. A pane that holds
  only a table shows its title above the table frame, with no card around it.
  Every pane on a summary and on the Overview now has the same shape: a title
  above one framed body.
  
  The diagram on an application or database summary follows the theme in the
  Stone hue: card-colored nodes on a recessed canvas with a quiet cross
  pattern. It has small rounded corners and notched arrowheads. The sidebar
  brand bar no longer draws a dark stripe under the logo.
- de58331: The console moves to Kiso 1.15 and a new look: editorial headings, clean
  panels with no corner marks, a hard shadow only on the outer frame, a paper
  fibers background and an inset shell that fills to the bottom and right
  edges.
  
  A failed deploy, database operation, image build or virtual machine
  operation now shows Kiso's loud error Alert, with an animated hazard tape.
  It leads with the root cause and reads the rest bottom-up as a Git graph:
  what the platform was doing when it broke, then the result. Details and
  the recovery action sit in the Alert's header.

## 0.23.0

### Minor Changes

- 179423d: The Platform can front a service that already runs on the LAN, such as a
  UniFi gateway, as an External Application. Deploy it with the `external`
  runtime in the API, `self-host apps add --upstream` or the MCP `deploy_app`
  tool. The upstream must be a private LAN address. A self-signed certificate
  is accepted only when its SHA-256 fingerprint is pinned.

## 0.22.0

### Minor Changes

- f5b7526: An agent can change a Git Application's source through the MCP tool
  `update_source` and rebuild it, for example to remove a build arg. The tool
  needs a key with the `apps:write` and `host` scopes. An agent key can now hold
  `host`, which is off by default; the API keys form warns what it allows. Agent
  keys without `host` behave as before.
- 2521596: The Platform has an Operator account that logs in with passkeys at
  `console.{dns_suffix}`. The Platform key registers the first passkey, and
  `self-host account recover` on the Host prints a one-time setup key when every
  passkey is lost. Creating a Person key, or a key with the `host` scope, now
  needs a logged-in session and a fresh passkey confirmation. An API key alone,
  the Platform key included, can no longer create one. Existing keys keep
  working.
  
  The console logs in with passkeys only and keeps its session in a cookie. The
  first passkey login retires the Platform key for good, even after a restart
  with `SELF_HOST_API_KEY` set. The console then offers a Person key for the CLI,
  which `self-host account use-key` saves. Settings, Access, Passkeys lists, adds
  and removes passkeys, and each key shows the passkey that authorized it.

## 0.21.0

### Minor Changes

- 53d9803: `self-host change-suffix <new>` moves an initialized Host to a new DNS Suffix
  while the Platform is stopped. It copies the state first, then rewrites
  Application and machine names, the DNS config, the CLI config and the local
  certificate. `--dry-run` prints every change and writes nothing.
- 53d9803: The console answers on `console.<suffix>` on every new Host. `admin.<suffix>`
  stays as a legacy alias with the same answer, certificate and routing, and an
  Application still cannot take either name. The CLI, the installer and the
  trust-ca instructions use `console.<suffix>`.
- 53d9803: Public certificates can be validated through DNS-01 with deSEC. Settings has a
  DNS zone and a deSEC token field. Hostnames inside the zone get their
  certificate with no inbound port 80, and the token never leaves Platform
  State. Hostnames outside the zone keep HTTP-01.
- 53d9803: The installer asks whether to use a public DNS zone on deSEC for trusted
  certificates. The answer defaults to no. Scripted installs set
  `SELF_HOST_PUBLIC_ZONE`, `SELF_HOST_ACME_EMAIL` and
  `SELF_HOST_DESEC_TOKEN_FILE` instead.
- 53d9803: When the saved deSEC zone contains the DNS Suffix, the Platform orders one
  Let's Encrypt wildcard for the Suffix and serves it for every name one label
  under it, the console included. Names keep the local CA certificate until the
  wildcard is issued and after a failed renewal.

### Patch Changes

- 3144d0d: The console uses Kiso's console shell. Health and the Host version stay in
  the header, left of the account menu, and Overview in the navigation shows a
  warning dot when a workload is down. From 700px to 1023px the navigation
  opens in a drawer. On phones it is a bar at the bottom of the screen, with
  More for the destinations that do not fit.
- e49692a: Every empty list in the console matches the Kiso CRUD empty screen: a title
  and one sentence in a striped frame that fills its card, with no search,
  filter or table header until the list has rows. Lists wait for their data
  before they show an empty state. On phones, list filters stay on one line and
  each Overview group shows a short "New" button beside its title.
- 4185379: Settings has four sections: General, Access, Network, and Backups and tasks.
  On a wide screen a sidebar lists them, and the title and sidebar stay in place
  while the cards scroll. On narrower screens a select picks the section. The
  Settings text now describes what each setting does on the Platform, and
  schedule run times stay on one line.

## 0.20.0

### Minor Changes

- 411c1ad: A Git Application can name a Dockerfile stage as its build target. The build
  stops at that stage and the numeric `USER` rule applies to it, so one
  multi-stage Dockerfile can build several Applications. The console has a
  Build target field. Compose sources do not take it.

## 0.19.0

### Minor Changes

- 6ad089c: AI agents can configure the Platform through an MCP server at `/mcp`, reached
  only on the Host's Tailscale name over HTTPS. Agent keys have scopes, expire
  within a year, can be bound to one tailnet device, and cannot open the console
  or a terminal. Events marks changes made by an agent or through MCP. The
  Operator API on port 3721 now listens on loopback only, so other machines use
  the admin hostname or the tailnet name.

## 0.18.0

### Minor Changes

- c693fef: The console header ends with an account menu that holds the theme choice and
  Sign out. The breadcrumb starts at the Host's DNS suffix, and the sidebar bar
  carries the torii brand with an accent stripe. Every list page keeps its table
  on screen, with skeleton rows while it loads and an empty state with a next
  step when it has no records. Panels use hard shadows.
- f4a7d1c: Back up managed PostgreSQL servers to an S3-compatible bucket with pgBackRest.
  Each server keeps continuous WAL archiving and scheduled full backups inside a
  maintenance window, and you can restore any point in time into a new server.
  New servers can start from a custom image, for extensions the official image
  lacks. The console tables share kiso's framed panels with hard shadows.

## 0.17.1

### Patch Changes

- 969b6fb: Keep native Git builds executable when the main Linux binary has its network
  bind capability. Report preparation failures with their real cause, allow
  failed deploys to retry, and keep long logs inside the Application page.

## 0.17.0

### Minor Changes

- 983d3fe: Native Applications can build from a Git repository and run under the native
  runtime. The form gains a Worker or static site mode that builds a module
  Worker (a `main` config) or a static site (an `assets` config) with a pinned
  Wrangler and runs it locally with workerd. Nothing is deployed to Cloudflare.
  Host native build limits (source size, file count and build payload) are
  editable under Settings > General > Applications and apply to the next build.

### Patch Changes

- a446bd1: Update Kiso React to 0.28.0 and use the same default visual style across the console, login and device setup. Default to light while preserving saved theme choices. Use inset framing, soft pixel shadows, a fibers background and stepped charts with dotted fills.

## 0.16.0

### Minor Changes

- 77082c3: Virtual machines can run Oracle Linux 10 as well as Ubuntu 24.04. Pick the
  Base OS when you create a machine in the console, or pass `--os
  oracle-linux-10` to `self-host vms create`. A machine keeps its OS for life,
  and machines created before this release keep running Ubuntu.

## 0.15.0

### Minor Changes

- b663532: The CLI manages routes, Virtual machines and databases, like the console. `self-host routes` adds and removes aliases, path rules and redirects, and sets whether the proxy rewrites the Host header. `self-host vms` creates, starts, stops, restarts, retries and removes Virtual machines. `self-host db` creates, recreates and removes PostgreSQL databases, connects and disconnects Applications, and prints a connection's URL. Each command waits for its task and prints the failure when it fails.

### Patch Changes

- 0e59ee2: The proxy no longer runs out of open files behind a CDN. It closes a connection after 960 seconds with no request in flight, drops clients that do not finish the TLS handshake within 10 seconds, and detects vanished peers with TCP keepalive and HTTP/2 pings. Responses, streams and WebSockets that run longer are not cut. `serve` raises its open file limit to the hard limit at start, and the proxy pauses after a failed accept instead of flooding the log.

## 0.14.0

### Minor Changes

- 82c6869: Connect application has a Database choice. By default the Platform creates a database named after the Application, such as `mochi_cut`, and the name can be edited. Existing database picks one the Platform already made on the server, so a second Application can share it and an Application can reach data an import or an earlier connection left there. New import can fill a new database with no Application connected, and Disconnect keeps the database for a later connection to pick. Connections made before this release keep their database and access as they were.
- 39e95e9: New import has an All or nothing choice, on by default. Off, pg_restore or psql goes on past errors and keeps what restored, and the stage log lists every error at the end. The import still shows as failed, with the number of failed statements and the last error.
- a6f1c05: An uploaded database import now resumes. The console sends the dump in chunks and the Host keeps every byte that arrived, so Retry after a dropped connection sends only the rest. After a page refresh, choose the same file again in New import and the upload goes on from where it stopped; the Imports list shows its progress from the bytes already on the Host. Another file starts over. An upload left unfinished for a day is removed, file included, and Dismiss removes it at once.

### Patch Changes

- 7bb179a: A Compose deploy that fails on a missing bind source now says which source is missing, the Host path it looked for, and to create the file there. It used to say only "prepare bind source" and "No such file or directory". When the source comes from a Variable, the message leaves out the path, so the Variable's value stays out of the failure report.

## 0.13.1

### Patch Changes

- af84dbc: Application containers resolve names under the DNS Suffix, such as another Application's Hostname. They used Docker's resolver, which on a Mac is Colima's VM and does not know the Suffix, so a call to `https://comfyui.momoi.internal` failed with `ENOTFOUND`. When the Platform serves DNS, containers now use it, and it forwards every other name upstream. Existing Applications pick this up the next time their containers are recreated.

## 0.13.0

### Minor Changes

- d22f90d: A database's Imports tab lists every import into it, newest first, with its Application, file, size, result and imported object count, and shows the steps and pg_restore log of the one you select. The import runs in the daemon, so the list shows how it ended even if the console was closed. `GET /databases/{id}/imports` returns the same list. A database keeps its last 50 imports. An import no longer needs an empty target database: what clashes with existing data fails the restore and shows pg_restore's error. The import also stops checking the archive's PostgreSQL version and stops timing the restore, waits on its database's queue instead of holding the consumer Application back, shows pg_restore's output unfiltered except for the Platform's passwords, and fails with pg_restore's last error line. New import takes any pg_dump format (custom, tar, directory or plain SQL, read from the file and preselected, or chosen when it cannot be told), either uploaded with no size limit or read from a path on the Host. New import opens in a dialog with numbered steps that turn into checks as they are filled, and an upload runs in the background with its progress in the list and a Retry when it fails.

### Patch Changes

- 7c59ebb: A database import no longer waits for the consumer Application to be stopped, so an Application that failed its first deploy can take its data. The restore now shows pg_restore's log, error included, under Last operation, and the Import tab gives the `pg_dump` command that makes a compatible archive. Stopping a Compose Application whose definition needs a Variable that is not set, such as a Git Application whose first deploy failed for it, stops it instead of failing with "The database runtime operation failed". Every database stage in Last operation now lists the commands it ran with their output and exit status, passwords cut out, instead of "Check PostgreSQL and Docker logs", and an archive from a newer PostgreSQL names both versions.

## 0.12.0

### Minor Changes

- 946d5b3: Git builds are a plain `docker build` by default, so a Dockerfile can install packages as root before it switches user, and Git Applications with a `RUN` now build on a Mac. The image still has to run as a numeric nonzero `USER`. Turn on **Strict build** in an Application's Git source for a repository you do not trust: every `RUN` then goes through the build guard as before, which refuses root and needs a Linux Host.

## 0.11.0

### Minor Changes

- d52b7f5: The console works on a phone. Below 700px the navigation moves to a bar at the bottom, with Applications, virtual machines and Settings behind More, and from 700px to 1023px it opens from a menu button. The top bar shows the Platform version and the health dot at every width. Detail screens show their tabs as sections you open one at a time, the status badges wrap, and Start, Stop, Restart and Remove sit behind one "More actions" button. The Summary diagram fits the screen instead of running off it. The console moves to kiso-react 0.16.1 and kiso 0.20.4.

### Patch Changes

- bea3acd: The console has a Host page. It opens a login shell on the Host, as the account the Platform runs under, and on a Mac it opens the screen through Screen Sharing in a window of its own, for the dialogs that only take a click. Both are off until the Operator turns them on in Settings > Host, and the page leaves the menu while both are off. On a Linux Host that runs the Platform as root, the shell is a root shell.
- 1f424a0: A long dependency chip, such as a mise tool with a `url=` option, no longer shows a scrollbar that squeezes it under classic scrollbars. The console moves to kiso 0.19.1.
- 7cc17be: Upgrading a macOS Host with `install.sh` now reminds you that native Applications reading an external drive need Full Disk Access granted to the helper again, since an upgrade drops it. The steps are in `docs/macos-native-applications.md`.
- cdadfae: Creating several Applications at once no longer fails some of them with "network with name sf-app-… already exists". Every deploy makes sure each Application's network exists, so two deploys could create the same one; the one that loses now finds it there and goes on.
- ff5e5c0: The console manages private access. An unpublished Compose Application's Configuration has **Applications with access**, to grant or remove other container Applications, and the Summary lists who reaches whom with each service's address to copy. Editing an unpublished Compose Application no longer asks for a Hostname and a web service it cannot have.
- 0afbba3: The console's container terminal opens on images without Bash, such as Alpine, with their `sh`. It used to end at once with code 127. Bash is still the shell wherever the image has it.

## 0.10.0

### Minor Changes

- 04e5666: An Application's Summary shows what it runs right now. A card under the container that receives requests says how many processes run and the CPU and memory they use together, and opens into the process tree as a table with each command, PID, CPU and memory. A Compose Application has a chip per container. The card reads again every 5 seconds while the Summary is open, and replaces the Command line the container used to show. `GET /apps/id/{id}/processes` returns the same tree by container: from the cgroup on Linux, from `ps` under the s6 runner on macOS, and from `docker top` for containers. Variable values in command lines are replaced with `[redacted]`. CPU is what `ps` reports: on Linux the average over the process's lifetime, on macOS a recent average.

### Patch Changes

- 3669988: Events name who acted: work done with the Platform key shows as **admin**, and work the Platform starts on its own, like a scheduled run, shows as **system**. The Platform key is listed in Settings, API keys, as admin and cannot be revoked there. New keys cannot take the labels admin or system.
- a44685b: `-D <dir>` (or `--data-dir`, or `SELF_HOST_DATA_DIR`) keeps everything the Platform stores under one directory, the way `postgres -D` does: configuration, state, certificates, Compose projects and their data, Virtual machines, and native Application data on Linux. Without it the default paths apply, and nothing is moved. `install.sh` passes `SELF_HOST_DATA_DIR` on to `init` and the macOS LaunchDaemon. `serve --port` (or `-p`) picks the API port, so two Platforms can run on one machine for testing.
- 6f7c876: Upgrading a macOS Host with `install.sh` no longer stops with `Bootstrap failed: 5` and needs a second run. The installer now waits for launchd to let go of a daemon it unloaded before loading it again, retries the load a few times, and then checks that each daemon stays up and that the Platform answers on its API before it reports success.
- fde566b: Git Applications build on macOS Hosts. A build's isolated Docker configuration now uses the Operator's Docker endpoint and plugin directories, so it reaches Colima and finds buildx.
- 72f50a2: Removing a native Application with its data works on macOS. Its data goes, and its home stays as an empty folder: macOS refuses to delete the home of a registered account, even as root, and deleting the account needs an approval on the Mac's screen.
- bda44c4: Removing an Application can now delete everything it stored. The console's Remove dialog has **Also delete everything it stored**, confirmed by typing the Application's name, and the API takes `?delete_data=true`: its named volumes, its project directory and data, its deployment history and the images only it used go with it. Without it, removal keeps the data as before.
  
  `self-host prune` removes what removed Applications left behind, and Git builds no deployment keeps: volumes, project directories, images and deployment history. It lists each item with the space it frees and asks first. It is safe while everything runs: it only touches names that carry an Application id, and anything that still has a container stays. `GET /prune` shows the list and `POST /prune` runs it as a task.
- 64e5267: Settings has a Scheduled tasks pane: work the Platform runs on its own. The first is **Remove unused data**, which runs `prune`. It is off until turned on, then runs daily or weekly on Sunday at the hour picked in the browser's time. Each run is a task with its outcome in Events, a run missed while the Host was off runs once on start, and runs never overlap. **Run now** starts one at once.
- 93189ba: `self-host uninstall` removes everything the Platform created on the Host, on Linux and macOS: Applications with their data and images, Virtual machines, native Applications and their accounts, the CA in the system trust store, the host DNS routing and the data directory. It lists what goes and asks first, and only touches this Platform's names when Docker is shared. On macOS, `uninstall.sh` runs it and then removes what the installer set up. The installer now marks the `/etc/resolver` file it writes, so the uninstall can tell it from Tailscale's.

## 0.9.2

### Patch Changes

- a21ab99: Typing or pasting `NAME=value` into the Name field of the Add variable dialog now fills both fields, so a line copied from a `.env` file lands in the right place. An `export` prefix and one pair of quotes around the value are dropped.
- 8879353: Routes are now a hostname, a path and what they do. The Add route dialog picks the domain first, the Zone or any other domain pointed at the Host, then a subdomain or the whole hostname; before, it appended the Zone to anything typed. It then chooses between sending requests to the Application and redirecting them to a path or URL, so sending `admin.example.com` to `/admin` no longer needs a regular expression. A redirect on a new hostname makes it an alias too, so the Host answers it.
  
  Redirects are listed with the routes, on the Routes page and an Application's Routes tab, and Hostname, Alias, Path and Redirect each have an icon, the alias a corner arrow. A redirect written as a pattern still opens in the pattern editor. On the Summary, a Domains card lists the hostnames, paths and redirects in sections with their icons and an add action each, drawn as a tree. The card folds, and chips show one kind at a time when there is more than one. The connected databases get the same card, each line with an env chip naming the variable that carries its connection URL, and the diagram fits its card, scrolling only when its content cannot wrap any further. The Application shows the container that receives requests, with its image and port, and the arrow from the domains ends on it; any other containers are listed under it in the same card. That container lists its image, port and start command, or for a Git Application its repository, ref, the file it was built from and the deployed commit with a badge saying whether the ref has moved since. The database page draws the same way: its Applications in a card with their env chips, and the database and volume with their facts.
- 2d3400f: Updating a Git Application now checks the saved branch or tag as soon as the dialog opens and lists the commits it would deploy, newest first, down to the deployed one. When nothing moved it says so and offers to rebuild the deployed commit. Changing the branch or tag is one action away, in the console's form style.
- f89b800: An Application that failed because a required Variable has no value can now have its Variables set one at a time. Before, each save failed while any other required Variable was still empty. On a failed Application a Variable change is only saved, and Retry redeploys it; Retry also redeploys now when nothing else changed, where before it did nothing.

## 0.9.1

### Patch Changes

- 5e8857e: The Configuration tab of an image, Compose, Git or custom image Application now edits its Variables: add one, replace its value or remove it. Before, only a native Application had this editor, and the others needed `self-host apps env set` on the Host.
- 591e106: A container image Application can now listen on a port other than 80. The create and edit forms have a Web port field, and the API accepts `web_port` when creating one from an image. Changing the port of an existing image Application now recreates its container on the new port; before, the change was saved but the container kept publishing the old one, and the Hostname answered with an error.
- 9ed1622: Git builds with a Dockerfile `RUN` no longer need a C compiler on the Host. The release now ships the static build launcher with its bundled s6 tools, and the Platform uses it instead of compiling one with `/usr/bin/cc`. A Platform built from source still compiles it.

## 0.9.0

### Minor Changes

- 141be8a: An Application can answer a request with a redirect instead of serving it. Each rule is a regular expression over the request URL and a location, with `${1}` for the pattern's groups and a choice of 301 or 302. Rules are tried in order on every hostname the Application owns, before the request reaches it, so they answer even while it is stopped. The Routes tab lists them and adds, edits or removes one in a dialog; `PUT /apps/id/{id}/routes` takes them as `redirects`.
- 5cfc3fe: An image Application can enable a deploy trigger from its Deployments tab, like a Git Application. CI calls `POST /deploy/{id}` with the trigger token after pushing to the image's registry repository, naming the new tag in `image` or leaving it out to pull the configured reference again. The trigger binds to the repository, so a different tag deploys and a different repository is refused.
- 78498e8: A hostname without a certificate of its own now answers HTTPS with the Platform's own certificate instead of refusing the handshake. A browser reaching the Host directly still rejects the mismatch, but an edge proxy that trusts the origin on its own terms, such as Cloudflare in "Full" mode, completes the handshake and serves the Application. A Host whose domains all sit behind such a proxy needs no ACME account.
- 1de8cb3: Public certificates follow the Applications. Save an ACME account once, in the new Public certificates card of Settings or with `PUT /certificates/acme`, and every Hostname outside the DNS Suffix is issued a certificate: Hostnames, aliases and route rule names alike. The daemon reads the account and the Hostnames again every minute, so a new name, a removed one or a changed CA no longer needs a restart or a hand-edited `public.json`. The card lists each certificate's state, expiry and last error.

## 0.8.0

### Minor Changes

- 77f8cd5: The proxy can send an Application's Web Target address as `Host` instead of the Hostname a client asked for. Turn it on for every Application under Settings > General, or set `rewriteHost` on `PUT /settings`. Each Application can override it on its Routes tab, or with `rewrite_host` on `PUT /apps/id/{id}/routes`. A change applies at once, without a rebuild or restart, and `X-Forwarded-Host` still names the Hostname. Use it for an app that refuses any `Host` but a loopback one, such as `laya-apple serve`.
- 0c67949: The Operator API serves Virtual machines under `/virtual-machines` instead of `/environments`, and the console links to them as `#virtual-machine-<id>` and `#new-virtual-machine`. The old paths are gone, with no alias. Existing machines keep their records, MAC addresses and Lima instances.

### Patch Changes

- 0c67949: The address bar follows the console. Opening an Application, a Virtual machine, Events or a custom image writes its fragment, so the URL can be shared or bookmarked, and a screen without one clears the previous fragment. A link to a removed Application no longer traps Back.

## 0.7.0

### Minor Changes

- 28b8771: Manage routes from the console. A Routes page lists every hostname and path the proxy answers, and each Application has a Routes tab. Adding, changing or removing a route applies at once through `PUT /apps/id/{id}/routes`, without a rebuild, pull or restart. A path rule without a `target` follows its Application's Web Target.
- 09c52ff: Rebuild the console on Kiso React 0.14. Applications and databases open on a Summary that draws what reaches them and what they use, with panes the Operator can rearrange, variable names with values on request, and the database volume size. The Overview, Settings, login and the new application picker use Kiso's components, and every page keeps one spacing between blocks.
- 6f234b2: Name failing Applications and databases in the console header. `/health` answers `degraded` with the failing workloads, still with HTTP 200, and the header opens the first one.
- bccbab9: Make operator login easier to use with a responsive help panel, revealable API key, pending feedback and separate key, Host and connection errors. Add `self-host init --show-key` to print the existing initial key without repeating bootstrap.

### Patch Changes

- a4a9d20: Say why a managed database failed when Docker could not prepare its PostgreSQL image, instead of leaving the failed stage without a reason.
- 18e2257: Use Kiso's default visual style for console headings and spacing.
- ab7433d: Deleting a native Application on macOS now completes. macOS only deletes an
  account when the responsible process has Full Disk Access, which the Platform
  daemon cannot hold durably, so the Platform retires the account instead: the
  service is removed, nothing can run as the account, its number is never
  reused, and the retained data stays protected. `uninstall.sh` still deletes
  live and retired accounts from a terminal that macOS can ask (#168).
- 18e2257: Keep native command text visible with pixel corners and apply the selected border style to the whole editor, including its line numbers.
- a897b57: Report HTTP readiness for native Applications. The probe looked for a container service name, so a native Application always read "HTTP unknown".

## 0.6.0

### Minor Changes

- c9f9ea8: Dependencies accept any mise tool option, such as `extras=serve,ane` on a pypi
  tool. Press `+` on a dependency chip to add one as `name=value`. A list takes
  its items comma separated, and mise receives one value as a string and several
  as an array. This works for custom images, environments and native
  Applications. npm `allow_builds` keeps its own field.

## 0.5.0

### Minor Changes

- c3e788f: Persist and renew public ACME certificates while preserving local CA mode.
  Connect native Application lifecycle actions to the existing non-root launcher
  and s6 supervision, including stopped intent and retained data after reboot.
  
  Build Applications from reviewed Git commits with contained checkout paths and
  private build credentials. Select repositories through saved GitHub App or
  GitLab OAuth connections, review updates before deployment, and rebuild the
  current commit. Settings manages saved Git access.
- ab56ffe: Run native Applications on a macOS Host. Each Application runs under its own
  non-administrator account, supervised by s6. A protected helper, reached
  through a restricted sudo rule, creates the accounts and controls the
  supervisor, so the Platform keeps running as the Operator. The macOS release
  bundles s6, and the installer sets up the helper and a boot LaunchDaemon.
  
  On macOS the console hides resource limits, metrics, the terminal and managed
  PostgreSQL connections for native Applications, and the API rejects them.
  
  Deleting a native Application on macOS stops it and protects its data, but
  cannot remove its account yet: macOS requires Full Disk Access for that (#168).
- a974ef2: Add Linux s6 supervision for native processes using the existing dedicated
  non-root launcher. Supervision supports readiness checks, crash recovery,
  descendant cleanup, rotating logs and persisted running or stopped intent.
  The installer can opt into one boot supervisor with cgroup delegation.
  Native Application API requests remain disabled until lifecycle integration.
- 8d46bfd: Applications can save hostname/path routes to loopback targets through the API.
  The proxy chooses the longest matching path and applies changes without
  restarting Applications. Prefix handling is explicit; management and
  certificate-challenge paths remain reserved.
  
  Compose Applications can map existing named volumes explicitly and preserve
  file, directory and read-only bind mounts. New Applications use private
  networks, with explicit consumer grants for unpublished database providers.
  Existing Applications retain their shared network policy. Unpublished services
  report container health without requiring an HTTP target.
  
  This adds storage and connectivity support. Managed PostgreSQL provisioning
  and dedicated database screens remain pending.
- a084efa: An Application's record now says how it runs and whether it is published. A
  Compose Application can be created unpublished: no Hostname, no DNS Record, no
  proxy route and no Host port, which is what a worker or a database wants.
  Requests and responses gain optional `runtime`, `publication` and
  `variable_delivery` fields; existing Applications and older clients keep
  working unchanged. A native runtime is recognized but refused with 501 until a
  later release runs it.
  
  The Platform resolves Compose files itself: `${VAR}` and the other Compose
  forms read the Application's Variables and never the daemon's environment, and
  a Variable reaches a service only where the file names it. Applications
  created before this keep the old behavior, every Variable on every service,
  until switched with `variable_delivery`. YAML merge keys and `x-` extension
  fields are accepted; unsupported volume options and mount modes are refused by
  name.
- 4cd8eea: Manage native Applications from the console with private mise environments,
  non-root setup commands, logs, terminals and resource limits.
  
  Create PostgreSQL 16, 17 or 18 with persistent storage, private Application
  connections and guarded logical imports. Add deployment history, health checks,
  optional per-Application Git triggers and recovery from recorded images.
  
  Preserve display names while generating safe technical identifiers. Update the
  console to Kiso React 0.11.0 and Kiso 0.15.0, with numbered configuration steps,
  shared command editors and the selected theme.

### Patch Changes

- d1f59d5: Include s6 and its supervision helpers in Linux releases. The installer and
  Linux packages install a private bundle with its license notices, so native
  Applications no longer require a separate distribution s6 package. Boot
  supervision remains opt-in through `SELF_HOST_NATIVE=1`.
- 4266137: The console reads Platform state through TanStack Query. Screens that show
  the same data share one cached copy, so a screen opened again shows the last
  answer at once while it refreshes. Polling pauses while the console tab is
  hidden and catches up when the tab is shown again. A failed read keeps the
  last answer on screen beside the error, where some lists used to go empty.
- 3ede7b0: Let a restart or a redeploy pull newer images, so an Application on a moving
  tag such as `:latest` can pick up a new release from the console. Restart opens
  a confirmation with a "Pull newer images" checkbox, and Save and redeploy has
  the same checkbox beside it. Both start from a new Platform setting and can be
  changed each time. The event records the old and new image id of each pull,
  and a failed pull before a restart leaves the containers running as they were.
  Settings is now one page of cards that fills the screen instead of tabs.

## 0.4.1

### Patch Changes

- 4845b50: Show the installed version on the login screen and operator console, and expose it through `self-host --version`.
- d7cff57: Name a Virtual machine's guest after the machine, so its shell shows `net-test` instead of `lima-sf-dev-env-...`. Existing machines take the name on their next update.
- c4880a8: Upgrade the console to Kiso React 0.9.0 and use its shared status badges,
  lifecycle controls, and screen layouts. This brings the upstream keyboard,
  focus, touch-target, and select-menu fixes into the console while preserving
  terminal and virtual machine detail layouts. Keep dependency searches intact
  on Escape and event tables within narrow screens.
- 2ee53ac: Fit the terminal to its pane again, so the last lines of a Virtual machine or container shell are no longer cut off and the scrollbar stays inside the terminal.

## 0.4.0

### Minor Changes

- 26283d1: Install self-host through Homebrew on macOS or download Linux packages for
  pacman, apt, and dnf. Releases update the Homebrew Cask and include Arch, Debian,
  and RPM packages. AUR publication is disabled until maintainer access is ready.
  
  Keep Platform State in SQLite and run console actions as queued Tasks with
  status and event history. The console shows paginated events, Virtual machine
  runs, and unsaved changes. Narrow screens stack the sidebar above the content.
