import type { ImageDependency } from "./customImageTemplates.js";

/** Every failure reaches the console as this shape (ADR-0010). */
export type Report = {
  error: string;
  caused_by: string[];
  status?: number;
};

export type ServiceState = {
  service: string;
  container: string;
  state: string;
  exit_code?: number;
  restarts?: number;
  health?: string | null;
  slot?: number | null;
  pid?: number | null;
  uptime_seconds?: number | null;
};

/** Limits on a native Application's whole process tree; a missing field is
 * no limit. */
export type ResourceLimits = {
  cpu_percent?: number;
  memory_bytes?: number;
  max_tasks?: number;
};

/** Runtime tools and setup commands owned by one native Application. */
export type NativeRecipe = {
  dependencies: ImageDependency[];
  setup: string[];
};

/** What a native Application runs and under which Application Account. */
export type NativeDefinition = {
  account: string;
  command: string[];
  working_dir?: string | null;
  port?: number | null;
  replicas?: number;
  limits?: ResourceLimits;
  recipe?: NativeRecipe;
  /** Commands run in each Git candidate checkout, separate from account setup. */
  build?: string[];
  worker?: { config: string } | null;
};

/** How an Application runs (ADR-0028). Every Application predating the field
 * is a container. */
export type Runtime = { kind: "container" } | ({ kind: "native" } & NativeDefinition) | { kind: "external"; upstream: string; pin?: string | null };

/** Whether the Application's Hostname routes to it (ADR-0028). An unpublished
 * Application has an empty hostname, no aliases and no route. */
export type Publication = { kind: "web" } | { kind: "unpublished" };

/** A route under a path of a hostname, to a loopback target or, without one,
 * to the Application's Web Target. With `strip_prefix`, the target sees the
 * path without the prefix. */
export type RouteRule = {
  hostname: string;
  path_prefix: string;
  target?: string;
  strip_prefix?: boolean;
};

/** An answer the proxy gives on an Application's hostnames in place of the
 * Application: a pattern over the request URL, and where to send the client. */
export type RedirectRule = {
  pattern: string;
  replacement: string;
  permanent?: boolean;
};

/** How an Application's Variables reach a Compose project. */
export type VariableDelivery = "broadcast" | "referenced";

export type GitSource = {
  repository: string;
  git_ref: string;
  revision?: string | null;
  context: string;
  dockerfile: string;
  compose_path?: string | null;
  build_args: Record<string, string>;
  build_secrets: Record<string, string>;
  credential_id?: string | null;
  registry_credential_id?: string | null;
  strict_build?: boolean;
  build_target?: string | null;
  build_timeout?: string | null;
};

export type GitBuild = {
  revision: string;
  native_release?: string | null;
  images: Record<string, string>;
  status: string;
};

export type GitInspection = {
  revision: string;
  git_ref: string;
  build_files: { kind: "dockerfile" | "compose"; path: string }[];
  ports: number[];
  services: { name: string; ports: number[] }[];
  /** The commits since the deployed one, newest first, when the check asked for them. */
  history?: { commits: { revision: string; author: string; date: string; subject: string }[]; complete: boolean };
};

/**
 * An unpublished Compose Application grants named container Applications
 * access through `consumers`; a shared one joins the old common bridge.
 */
export type NetworkPolicy = { kind: "shared" } | { kind: "private"; consumers: string[] };

export type App = {
  managed_postgres?: { application_id: string; major: number; volume: string; native_port: number | null };
  id: string;
  name: string;
  image: string;
  /** Empty for an unpublished Application. */
  hostname: string;
  status: string;
  /** The task carrying an accepted action out; only on a 202. */
  task_id?: string;
  readiness?: "ready" | "checking" | "failed" | "unknown";
  source?: string;
  git?: GitSource;
  git_build?: GitBuild;
  aliases?: string[];
  route_rules?: RouteRule[];
  /** Answered on every hostname of the Application before a request reaches it; the first match wins. */
  redirects?: RedirectRule[];
  /** Whether every route sends the Web Target's loopback address as `Host`. Null follows the setting. */
  rewrite_host?: boolean | null;
  restarts?: number | null;
  last_error?: Report | string | null;
  compose?: string;
  web_service?: string;
  web_port?: number;
  development?: DevelopmentApplication;
  services?: ServiceState[];
  runtime?: Runtime;
  publication?: Publication;
  variable_delivery?: VariableDelivery;
  /** Which Applications may reach this one over a private network. Old rows read as shared. */
  network_policy?: NetworkPolicy;
  /** HTTP server readiness of the configured Web Target, separate from status. */
};

export type HttpReadiness = "responding" | "error" | "unreachable" | "unknown";

/** An Application connected to a managed database, with its own role and database. */
export type DatabaseConnection = {
  id: string; consumer_application_id: string; variable: string; database: string;
  role: string; status: string; task_id: string | null; imported_objects: number | null;
};

/** One import into a database, as `GET /databases/{id}/imports` lists it. The
 * Task carries its status, stages and log; null once history dropped it. */
export type DatabaseImport = {
  task_id: string; connection_id: string; consumer_application_id: string;
  consumer_name: string | null;
  /** The consumer database it went into. An import with no connection has an empty connection and consumer. */
  database: string | null;
  file_name: string; file_bytes: number;
  created_at: string; imported_objects: number | null;
  task: import("./platformEvents.js").PlatformEvent | null;
};

/** One backup in a server's pgBackRest repository, as `GET /databases/{id}/backups` lists it. */
export type DatabaseBackup = {
  label: string; kind: "full" | "diff" | "incr";
  started_at: string; finished_at: string;
  /** The size of the server the backup holds. */
  bytes: number;
  /** What this backup added to the bucket. */
  repository_bytes: number;
};

/** The last test restore of a server's latest backup. */
export type BackupVerification = { status: "running" | "passed" | "failed"; task_id: string; at: string; label?: string | null; error?: string | null };

/** A server's backups, as `GET /databases/{id}/backups/settings` reads them. */
export type BackupSettings = {
  enabled: boolean; keep_days: number;
  /** The Task that is turning backups on or off. */
  change?: { task_id: string; enable: boolean } | null;
  /** The backup Task that is queued or running. */
  running?: string | null;
  /** When the next scheduled backup starts and its type; null when backups are off. */
  next_run_at: string | null; next_kind: DatabaseBackup["kind"] | null;
  storage_configured: boolean;
  archiving: { last_archived_at: string | null; last_failed_at: string | null; failing: boolean };
  verification: BackupVerification | null;
  /** What needs the Operator: WAL that does not reach the bucket, or the last failure. */
  problem: string | null;
  /** The Task a change of `enabled` queued. */
  task_id?: string;
};

/** One row of `GET /backups`: a server that has backups on or a repository. */
export type BackupSummary = { database_application_id: string; enabled: boolean; last: DatabaseBackup | null; problem: string | null };

/** The Host's backup storage, as `GET /backups/storage` shows it: never the secret key. */
export type BackupStorage = {
  configured: boolean; endpoint: string; region: string; bucket: string; prefix: string;
  path_style: boolean; verify_tls: boolean; access_key_id: string; has_secret: boolean;
};

/** The hours the Host may run planned database work in, in the Host's local time. */
export type MaintenanceWindow = { start_hour: number; hours: number; utc_offset: string };

/** A consumer database the Platform made on a server, as
 * `GET /databases/{id}/databases` lists it: a connection can choose it. */
export type ConsumerDatabase = {
  name: string;
  /** An import made it with no Application connected. */
  standalone: boolean;
  /** The Applications connected to it now. */
  consumers: string[];
};

/** A managed database as `GET /databases/{id}` reads it. Its connections are
 * the only record of which Applications use it. */
export type DatabaseDetail = {
  major: number;
  volume: string;
  /** What the volume held when Docker last measured it; null when Docker did not say. */
  volume_bytes?: number | null;
  readiness: string;
  connections: DatabaseConnection[];
  /** A newer build of the server's image exists; Recreate moves the server to it. */
  image_outdated?: boolean;
  backup_egress?: boolean;
};

/** A workload `/health` names because it should be up and is not. */
export type FailingWorkload = { id: string; name: string; kind: "application" | "database" };

/** What `/health` says: the daemon answers, and whether every workload is up. */
export type Health = {
  status: "ok" | "degraded";
  version?: string;
  failing?: FailingWorkload[];
};

export type DevelopmentApplication = {
  image_id: string;
  tag: string;
  command: string;
  web_port: number;
  persist_data: boolean;
};

/** A saved custom image recipe and its latest build on this Host. A
 * `dockerfile` means the Operator owns the file and the builder is off
 * (ADR-0022). */
export type CustomImage = {
  id: string;
  name: string;
  template_id?: string | null;
  dependencies: ImageDependency[];
  setup?: string[];
  build_checks?: string[];
  dockerfile?: string | null;
  /** The Platform wrote this recipe and rebuilds it; nobody edits it. */
  platform?: boolean;
  image: string;
  status: "building" | "ready" | "failed";
  last_error: Report | null;
  log: string;
  in_use?: boolean | null;
};

export type ComposePort = { container: number | string };

export type ComposeVolume = {
  kind: "data" | "named" | "host" | "anonymous";
  target: string;
  source?: string;
  data_path?: string;
};

export type ComposeService = {
  name: string;
  image?: string;
  command?: string;
  ports: ComposePort[];
  volumes: ComposeVolume[];
};

export type Inspection = {
  services: ComposeService[];
  web_service?: string;
};

/** The ACME account public certificates are issued under; `null` turns issuance off. */
export type AcmeSettings = {
  directory_url: string;
  email: string;
  dns: { provider: "desec"; zone: string; token_set: boolean } | null;
};

/** How one public certificate stands, as `GET /certificates` reads it. Times are Unix seconds. */
export type Certificate = {
  hostname: string;
  state: "pending" | "valid" | "renewal_failed" | "expired";
  not_before: number | null;
  expires_at: number | null;
  renew_at: number | null;
  last_attempt: number | null;
  retry_at: number | null;
  last_error: string | null;
};

export type ApiKey = {
  id: string;
  label: string;
  created_at: string;
  /** The Platform's own key, `admin`: made by init, never revoked. */
  primary?: boolean;
  kind: "human" | "agent";
  scopes: string[];
  expires_at?: string;
  node_id?: string;
  last_used_at?: string;
  authorized_by?: { account: string; passkey: string; passkey_name: string };
};

export type TailnetStatus = {
  name: string | null;
  nodes: { id: string; name: string }[];
};

/** One minute of one scope: an Application, or one of its containers
 * (ADR-0020). */
export type AppSample = {
  at: number;
  cpu_percent: number;
  memory_bytes: number;
  memory_limit_bytes: number;
  rx_bytes: number;
  tx_bytes: number;
  /** Present for native process trees; their network counters are unavailable. */
  tasks?: number;
};

/** What the Platform's own proxy and DNS did during one interval. */
export type PlatformSample = {
  at: number;
  proxy_requests: number;
  proxy_errors: number;
  dns_queries: number;
};

export type HostTraffic = {
  hostname: string;
  requests: number;
  errors: number;
};

export type ContainerSeries = {
  container: string;
  samples: AppSample[];
};

export type AppSeries = {
  id: string;
  samples: AppSample[];
  containers: ContainerSeries[];
};

/** A Virtual machine measures itself from inside, so unlike an Application
 * there is nothing to break down into. */
export type MachineSeries = {
  id: string;
  samples: AppSample[];
};

export type Metrics = {
  interval_seconds: number;
  host_cpus: number;
  applications: AppSeries[];
  machines: MachineSeries[];
  platform: PlatformSample[];
  proxy: HostTraffic[];
  dns: { queries_total: number; by_name: { name: string; queries: number }[] };
};

/** The Linux a Virtual machine boots. */
export type BaseOs = "ubuntu-24.04" | "oracle-linux-10";

/** A Virtual machine's saved settings. `applied_config` is what the Host has
 * actually installed; `config` is what the Operator last saved.
 *
 * The Platform omits an empty list instead of sending `[]`, so these arrays
 * are only guaranteed after `normalizeConfig` has put them back. */
export type EnvironmentConfig = {
  name: string;
  cpus: number;
  memory_gib: number;
  disk_gib: number;
  /** Chosen at create and kept for the machine's life. */
  os: BaseOs;
  ssh_public_key: string;
  recipe: {
    name: string;
    template_id?: string | null;
    dependencies: ImageDependency[];
    setup: string[];
    build_checks: string[];
  };
  command: string;
  web_port: number;
};

/** A durable lifecycle action. It outlives the request that started it, so an
 * interrupted one is still here to retry. */
export type Operation = {
  action: string;
  status: string;
  step?: string | null;
  error?: Report | null;
} | null;

export type Environment = {
  id: string;
  config: EnvironmentConfig;
  applied_config?: EnvironmentConfig;
  state: string;
  service_ready: boolean;
  operation: Operation;
  log: string;
  ssh_command: string;
  tunnel_command?: string;
  web_url: string | null;
  hostname?: string;
  mac_address?: string | null;
  lan_address?: string | null;
  installed_versions?: unknown;
};

/** What `GET /bootstrap/status` answers: the Host as its DNS publishes it. */
export type BootstrapStatus = {
  initialized: boolean;
  host_ip: string | null;
  host_addresses: string[];
  dns_suffix: string | null;
  forwarders: string[];
};

/** What `GET /settings` answers. */
export type Settings = {
  nativeBuildLimits: { max_source_bytes: number; max_files: number; max_input_bytes: number } | null;
  auditEventsMaxAge: {
    effective: string;
    source: "command-line" | "operator" | "default";
    /** The Operator's setting, kept even while the daemon flag pins the value. */
    setting: string | null;
  };
  buildTimeout: {
    effective: string;
    source: "command-line" | "operator" | "default";
    setting: string | null;
  };
  imageTimeout: {
    effective: string;
    source: "command-line" | "operator" | "default";
    setting: string | null;
  };
  /** Whether a restart pulls newer images when the Operator does not say. */
  pullNewerImages: {
    effective: boolean;
    source: "operator" | "default";
    setting: boolean | null;
  };
  /** Whether an Application that does not choose gets its target's address as `Host`. */
  rewriteHost: {
    effective: boolean;
    source: "operator" | "default";
    setting: boolean | null;
  };
  /** Whether the console may open the Host's screen. */
  remoteScreen: {
    effective: boolean;
    source: "operator" | "default";
    setting: boolean | null;
  };
  /** Whether the console may open a shell on the Host. */
  hostTerminal: {
    effective: boolean;
    source: "operator" | "default";
    setting: boolean | null;
  };
};

/** What the console can open on the Host, and what stands in the way. */
export type HostStatus = {
  screen: {
    /** The Host is a Mac. Other Hosts have no screen to offer yet. */
    supported: boolean;
    /** The Operator allows it in Settings. */
    allowed: boolean;
    /** Screen Sharing answers on the Host. */
    listening: boolean;
  };
  terminal: {
    /** The Operator allows it in Settings. */
    allowed: boolean;
    /** The account the shell runs as: the one the Platform runs under. */
    account: string | null;
  };
};
