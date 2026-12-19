export type Runtime = "node" | "bun" | "dotnet";
export type Toolchain = Runtime;
export type PackageManager = "npm" | "pnpm" | "yarn" | "bun";

export type AppStatus = "new" | "live" | "building" | "failed" | "stopped" | "maintenance";

export const DEPLOY_STATES = [
  "Queued",
  "Cloning",
  "InstallingSystemPackages",
  "InstallingDeps",
  "Building",
  "Snapshotting",
  "MaintenanceOn",
  "Migrating",
  "Swapping",
  "Restarting",
  "HealthChecking",
  "MaintenanceOff",
] as const;

export type DeployState = (typeof DEPLOY_STATES)[number];
export type DeployOutcome = "Live" | "Failed" | "RolledBack";
export type DeployTrigger = "webhook" | "manual" | "cli" | "rollback";

export interface DeployStep {
  state: DeployState;
  elapsed_secs: number | null;
  status: "done" | "active" | "pending" | "skipped" | "failed";
  note: string | null;
}

export interface Snapshot {
  id: string;
  database_id: string;
  database: string;
  deploy_id: string | null;
  path: string;
  taken_at: string;
}

export interface Deploy {
  id: string;
  app_id: string;
  app_slug: string;
  trigger: DeployTrigger;
  git_ref: string;
  commit_sha: string | null;
  commit_message: string | null;
  author: string | null;
  state: DeployState | null;
  outcome: DeployOutcome | null;
  failure_reason: string | null;
  queue_position: number | null;
  release_id: string | null;
  restore_deploy_id: string | null;
  started_at: string;
  finished_at: string | null;
  duration_secs: number | null;
  steps: DeployStep[];
  snapshots: Snapshot[];
}

export interface Release {
  id: string;
  app_id: string;
  dir: string;
  git_ref: string;
  commit_sha: string;
  commit_message: string | null;
  built_at: string;
  current: boolean;
}

export interface LogLine {
  seq: number;
  at: string;
  stream: "system" | "stdout" | "stderr";
  text: string;
}

export interface CommandRun {
  id: string;
  app_id: string;
  command: string;
  started_at: string;
  finished_at: string | null;
  exit: string | null;
}

export type CertStatus =
  | { kind: "issued"; not_after: string }
  | { kind: "waiting_for_dns"; detail: string }
  | { kind: "failed"; detail: string; retry_at: string }
  | { kind: "none" };

export interface DomainCert {
  domain: string;
  status: CertStatus;
}

export interface Route {
  path: string;
  process: string;
  websocket: boolean;
}

export interface RouteInput {
  path: string;
  process: string;
  websocket: boolean;
}

export interface Commands {
  install: string | null;
  build: string | null;
  migrate: string | null;
}

export type ProcessKind = "command" | "folder";

/** A program Ferrum runs under systemd, or a folder nginx serves from the release. */
export interface Process {
  name: string;
  kind: ProcessKind;
  start?: string;
  static_dir?: string;
  dir: string;
  port: number | null;
  health_path: string | null;
  memory_mb: number;
}

export interface ProcessInput {
  name: string;
  start?: string | null;
  dir?: string;
  port?: boolean;
  health?: string | null;
  static_dir?: string | null;
  /** Left out, the limit already stored for that name is kept. */
  memory_mb?: number | null;
}

export interface ProcessStatus extends Process {
  active: boolean;
  memory_bytes: number | null;
  memory_peak_bytes: number | null;
}

export interface App {
  id: string;
  slug: string;
  name: string;
  repository: string;
  git_ref: string;
  root: string;
  runtime: Runtime;
  toolchain: Toolchain;
  runtime_version: string;
  commands: Commands;
  startup_budget_secs: number;
  cpu_percent: number;
  pause_for_migrations: boolean;
  /** The repo's ferrum.toml decides processes, paths, commands, packages and required variables on every deploy. */
  follow_repo_file: boolean;
  processes: Process[];
  routes: Route[];
  packages: string[];
  domains: Domain[];
  /** The keys the ferrum.toml Ferrum read last stated; null until a file is first read. */
  file_record: FileRecord | null;
  /** The largest request body nginx passes on, as nginx writes it, such as `64m`. Set only by a following deploy's ferrum.toml. */
  upload_limit: string;
  current_release_id: string | null;
  status: AppStatus;
  /** No deploy has ever gone live, so there is no unit to restart. */
  never_live: boolean;
  created_at: string;
  updated_at: string;
}

export interface FileRecord {
  runtime?: Runtime;
  version?: string;
  install?: string;
  build?: string;
  migrate?: string;
  start?: string;
  upload_limit?: string;
  processes?: boolean;
  paths?: boolean;
  packages?: boolean;
  required_variables?: boolean;
}

export type FileKey = keyof FileRecord;

/** A key the app has set, or one ferrum.toml names that nothing has set yet. */
export interface EnvEntry {
  key: string;
  set: boolean;
  source: string | null;
  about: string | null;
  optional: boolean;
}

export interface AppDetail extends Omit<App, "processes"> {
  processes: ProcessStatus[];
  env: EnvEntry[];
  deployed: boolean;
  current_release: Release | null;
  certificates: DomainCert[];
  databases: string[];
  redis: RedisInstance | null;
  managed: string[];
  managed_vars: ManagedVar[];
  /** From the unit's cgroup; null while no process runs. */
  memory_bytes: number | null;
  memory_peak_bytes: number | null;
  cpu_pct: number | null;
}

export type LogSource = "app" | "access" | "error";
export type LogLevel = "info" | "warn" | "error";

export interface AppLogLine {
  at: string;
  level: LogLevel;
  text: string;
}

export type MetricRange = "1h" | "24h" | "7d";

export interface EnvVar {
  key: string;
  value: string;
}

/** A variable the repo's ferrum.toml says the app reads; `{{shared}}` in a default is the app's shared directory. An optional one never holds a deploy back. */
export interface EnvRequirement {
  key: string;
  about: string | null;
  default: string | null;
  optional: boolean;
}

/** A row without a value keeps the value already stored; values are never read back. */
export interface EnvChange {
  key: string;
  value?: string;
}

export interface NewApp {
  slug: string;
  name: string;
  repository: string;
  git_ref: string;
  root: string;
  runtime: Runtime;
  toolchain: Toolchain;
  runtime_version: string;
  commands: Commands;
  startup_budget_secs: number;
  cpu_percent: number;
  pause_for_migrations: boolean;
  follow_repo_file: boolean;
  processes: ProcessInput[];
  routes: RouteInput[];
  packages: string[];
  domains: DomainInput[];
  env: EnvVar[];
  env_required: EnvRequirement[];
}

export type AppChanges = Partial<Omit<NewApp, "slug" | "repository" | "env" | "env_required">>;

export interface Health {
  path: string;
  startup_budget_secs: number;
}

export interface Detection {
  kind: Runtime;
  toolchain: Toolchain;
  version: string | null;
  confidence: number;
  reasons: string[];
  commands: Commands;
  processes: ProcessInput[];
  health: Health;
  package_manager: PackageManager | null;
}

export interface DatabaseSpec {
  url: string | null;
  roles: Record<string, { url: string | null }>;
}

/** What the repo's ferrum.toml says about the app's shape; `null` where the file is silent. */
export interface Manifest {
  runtime: Runtime | null;
  version: string | null;
  processes: ProcessInput[];
  routes: RouteInput[];
  commands: Commands;
  packages: string[] | null;
  database: DatabaseSpec | null;
  redis: { url: string | null } | null;
  env: EnvRequirement[] | null;
}

/** What deleting the app, or dropping these packages, would do on the server. */
export interface PackageRemoval {
  removable: string[];
  kept: { name: string; by: string }[];
  preexisting: string[];
}

export interface Wants {
  postgres: string | null;
  redis: string | null;
}

export interface Detected {
  candidates: Detection[];
  manifest: Manifest | null;
  wants: Wants;
}

export interface InstalledToolchain {
  kind: Toolchain;
  version: string;
  path: string;
  size_bytes: number;
  installed_at: string;
  used_by: string[];
  in_use: string[];
}

export interface Runtimes {
  installed: InstalledToolchain[];
  dotnet_channels: string[];
}

export type Progress =
  | { state: "downloading"; received: number; total: number | null }
  | { state: "extracting" }
  | { state: "installing" }
  | { state: "ready" }
  | { state: "failed"; error: string };

export interface Database {
  name: string;
  role: string;
  connection_limit: number;
  connections_active: number | null;
  size_bytes: number | null;
  extensions: string[];
  linked_apps: string[];
  roles: DatabaseRole[];
  created_at: string;
  restore: JobStatus;
}

export interface NewDatabase {
  name: string;
  connection_limit?: number;
  extensions?: string[];
  app_slug?: string;
  env_label?: string;
}

export interface PostgresStatus {
  installed: boolean;
  major: number | null;
  installing: boolean;
  error: string | null;
  tunnel: string;
  tunnel_user: string;
}

export type EventKind =
  | "deploy_refused"
  | "deploy_failed"
  | "deploy_live"
  | "broke_on_its_own"
  | "update_available"
  | "package_dropped"
  | "port_removed"
  | "role_kept"
  | "processes_changed"
  | "ubuntu_upgrade";

export interface FerrumEvent {
  id: string;
  kind: EventKind;
  app_id: string | null;
  subject: string;
  sentence: string;
  link: string | null;
  created_at: string;
  read_at: string | null;
}

export type PushPref = "deploy_failed" | "deploy_live" | "broke" | "update" | "ubuntu_upgrade";

export interface PushPrefs {
  enabled: Record<PushPref, boolean>;
}

export interface PushDevice {
  id: string;
  created_at: string;
  last_ok_at: string | null;
}

export interface DnsProvider {
  id: string;
  name: string;
  kind: "cloudflare" | "route53";
  created_at: string;
}

export type DomainJob = "serve" | "redirect";

/** A name Ferrum answers for: served by one process, or redirected to another served name. */
export interface Domain {
  domain: string;
  job: DomainJob;
  /** The process for a served name; the target name for a redirect. */
  target: string;
  primary: boolean;
  wildcard: boolean;
  dns_provider_id: string | null;
}

/** A bare string is a served name pointing at `web`; the first one sent is primary. */
export type DomainInput =
  | string
  | { domain: string; job?: DomainJob; target?: string; primary?: boolean; dns_provider_id?: string | null };

export interface HelpTopic {
  slug: string;
  title: string;
  body?: string;
}

export interface DatabaseRole {
  name: string;
  env_label: string;
  connection_limit: number;
  owner: boolean;
  bypass_rls: boolean;
}

export interface NewRole {
  name: string;
  env_label?: string;
  connection_limit?: number;
}

/** A variable Ferrum sets in the app's env, by where it comes from; never its value. */
export interface ManagedVar {
  key: string;
  kind: "owner" | "role" | "redis";
  database?: string;
  role?: string;
}

/** Roles are keyed `<database>/<role>`. */
export interface LabelChanges {
  database?: Record<string, string>;
  roles?: Record<string, string>;
  redis?: string;
}

export type DnsCredentials =
  | { kind: "cloudflare"; credentials: { token: string } }
  | { kind: "route53"; credentials: { access_key_id: string; secret_access_key: string } };

export type NewDnsProvider = DnsCredentials & { name: string; zone: string };

export interface RedisInstance {
  app_id: string;
  port: number;
  maxmemory_mb: number;
  created_at: string;
}

export interface RedisListed {
  app_slug: string;
  port: number;
  maxmemory_mb: number;
  created_at: string;
}

export interface ServiceStatus {
  name: string;
  ok: boolean;
  detail: string;
}

export interface HostStatus {
  hostname: string;
  ferrum_version: string;
  build_id: string;
  commit_sha: string;
  os: string;
  arch: string;
  uptime_secs: number;
  cpu_cores: number;
  cpu_pct: number;
  memory_used_mb: number;
  memory_total_mb: number;
  swap_used_mb: number;
  swap_total_mb: number;
  disk_used_gb: number;
  disk_total_gb: number;
  /** Certificates come from Let's Encrypt's staging directory, which browsers do not trust. */
  certificates_staging: boolean;
  checklist_hidden: boolean;
  release: HostRelease;
  services: ServiceStatus[];
}

export interface HostRelease {
  version: string;
  codename: string;
  known: boolean;
  banner: string | null;
  upgrade_notice: boolean;
}

export interface MetricSeries {
  t: number[];
  values: Record<string, number[]>;
}

export interface ConnectionCount {
  busy: number;
  idle: number;
}

/** `at` in Unix seconds, the start of its slice; busy and idle are the slice's busiest reading. */
export interface ConnectionPoint extends ConnectionCount {
  at: number;
}

export interface RoleConnections {
  role: string;
  owner: boolean;
  limit: number;
  /** null when PostgreSQL could not be asked. */
  now: ConnectionCount | null;
  points: ConnectionPoint[];
}

/** Owner role first. */
export interface DatabaseConnections {
  roles: RoleConnections[];
}

export type RuleAction = "allow" | "deny" | "reject" | "limit";
export type RuleDirection = "in" | "out";
export type IpVersion = "both" | "v4" | "v6";

export interface FirewallRule {
  /** A port, a `low:high` range, a ufw profile name, or "Anywhere" for a rule that names no port. */
  port: string;
  protocol: string | null;
  destination: string | null;
  from: string;
  action: RuleAction;
  direction: RuleDirection;
  ip: IpVersion;
  note: string | null;
  /** SSH, 80 or 443 from Anywhere: the panel offers no Remove and the API refuses one. */
  protected: boolean;
}

export interface BannedIp {
  ip: string;
  jail: string;
  /** fail2ban's local time read as UTC; null when the client printed no time. */
  banned_at: string | null;
}

export interface KeyFingerprint {
  bits: number;
  fingerprint: string;
  comment: string;
  kind: string;
  /** Every account whose authorized_keys holds the key, root first. */
  accounts: string[];
}

export interface JobStatus {
  running: boolean;
  error: string | null;
}

export interface Firewall {
  enabled: boolean;
  ssh_port: number;
  rules: FirewallRule[];
  persisted: boolean;
}

/** An empty `from` means Anywhere. */
export interface NewFirewallRule {
  port: string;
  protocol: "tcp" | "udp" | "both";
  from: string;
  note: string;
}

export type BanWindow = "5m" | "10m" | "1h" | "1d";
export type FirstBan = "10m" | "1h" | "1d" | "1w";

export interface Fail2banSettings {
  failures: number;
  window: BanWindow;
  first_ban: FirstBan;
  repeat_offenders: boolean;
}

export interface Bans {
  /** fail2ban is installed and running. */
  on: boolean;
  jails: string[];
  banned: BannedIp[];
  allowlist: string[];
  settings: Fail2banSettings;
}

export interface Security {
  firewall: Firewall;
  bans: Bans;
  updates: { enabled: boolean };
  ssh: { port: number; password_auth: boolean; keys: KeyFingerprint[] };
  jobs: { firewall: JobStatus; fail2ban: JobStatus; updates: JobStatus };
}

export interface BuildLimits {
  memory_mb: number;
  build_secs: number;
  migrate_secs: number;
}

export interface BuildSettings extends BuildLimits {
  memory_total_mb: number;
}

export interface NginxFiles {
  managed: string;
  custom: string;
}

export interface Me {
  kind: "user" | "machine";
  id: string | null;
  name: string;
  read_only: boolean;
}

export interface VersionInfo {
  version: string;
  build_id: string;
  commit_sha: string;
  os: string;
  arch: string;
}

export interface LatestRelease {
  tag: string;
  version: string;
  name: string;
  notes: string;
  security: boolean;
  published_at: string | null;
  url: string;
  size_bytes: number;
}

export interface UpdateStatus {
  current: string;
  latest: LatestRelease | null;
  available: boolean;
  checked_at: string | null;
  auto: boolean;
  running: boolean;
  step: string | null;
  error: string | null;
  restarting: boolean;
}

export interface Passkey {
  id: string;
  label: string | null;
  added_at: string;
  last_used_at: string | null;
}

export interface User {
  id: string;
  name: string;
  created_at: string;
  credential_count: number;
  passkeys: Passkey[];
}

export interface ApiToken {
  id: string;
  name: string;
  prefix: string;
  read_only: boolean;
  created_at: string;
  last_used: string | null;
}

export interface MintedToken {
  token: ApiToken;
  secret: string;
}

export interface Enrolled {
  user: User;
  enrollment_url: string;
}

export interface Session {
  id: string;
  device: string | null;
  ip: string | null;
  started_at: string;
  last_seen: string;
  current: boolean;
}

export interface GithubConnection {
  app_id: number;
  app_slug: string;
  app_name: string;
  account: string;
  account_type: "user" | "organization";
  installation_id: number | null;
  connected_at: string;
}

export interface GithubStatus {
  connected: boolean;
  connections: GithubConnection[];
}

export interface GithubHandoff {
  manifest: Record<string, unknown>;
  state: string;
  action: string;
}

export interface GithubRepo {
  full_name: string;
  private: boolean;
  default_branch: string;
  pushed_at: string | null;
}

export interface GithubTag {
  name: string;
  sha: string;
}
