/** The one seam between the panel and the server. Nothing else may fetch. */
import { QueryClient, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import type {
  ApiToken,
  App,
  AppChanges,
  CommandRun,
  AppDetail,
  AppLogLine,
  BuildLimits,
  BuildSettings,
  Database,
  DatabaseConnections,
  DatabaseRole,
  Deploy,
  DeployOutcome,
  Detected,
  Enrolled,
  EnvChange,
  Fail2banSettings,
  Firewall,
  FirewallRule,
  GithubHandoff,
  GithubRepo,
  GithubStatus,
  GithubTag,
  HostStatus,
  InstalledToolchain,
  LogLine,
  LogSource,
  Me,
  MetricRange,
  MetricSeries,
  MintedToken,
  NewApp,
  LabelChanges,
  NewDatabase,
  NewFirewallRule,
  NewRole,
  NginxFiles,
  PackageRemoval,
  PostgresStatus,
  Progress,
  RedisInstance,
  RedisListed,
  Release,
  Runtimes,
  Security,
  Session,
  Toolchain,
  UpdateStatus,
  User,
  VersionInfo,
} from "@/types/api";
import type { DnsProvider, FerrumEvent, HelpTopic, NewDnsProvider, PushDevice, PushPref, PushPrefs } from "@/types/api";

export class ApiError extends Error {
  readonly status: number;
  constructor(status: number, message: string) {
    super(message);
    this.status = status;
  }
}

export const queryClient = new QueryClient({
  defaultOptions: {
    queries: {
      staleTime: 5_000,
      gcTime: 60_000,
      retry: 1,
      refetchOnWindowFocus: true,
    },
  },
});

/** A 401 anywhere but `/me` asks `/me` again, so an expired session lands on sign-in. */
export async function request<T>(path: string, init?: RequestInit): Promise<T> {
  let res: Response;
  try {
    res = await fetch(`/api${path}`, {
      credentials: "same-origin",
      headers: { "content-type": "application/json", ...(init?.headers ?? {}) },
      ...init,
    });
  } catch {
    throw new ApiError(0, "Could not reach the server.");
  }

  if (res.status === 401 && path !== "/me") {
    void queryClient.invalidateQueries({ queryKey: keys.me }, { cancelRefetch: false });
  }
  return parse<T>(res.status, res.statusText, await res.text());
}

/** An empty body is `undefined`, whatever the status; a refusal's sentence comes from `error`. */
export function parse<T>(status: number, statusText: string, text: string): T {
  const body = text ? tryJson(text) : undefined;
  if (status < 200 || status >= 300) {
    const sentence = body && typeof body === "object" && "error" in body ? String(body.error) : null;
    throw new ApiError(status, sentence ?? `${status} ${statusText}`);
  }
  return body as T;
}

function tryJson(text: string): unknown {
  try {
    return JSON.parse(text);
  } catch {
    return undefined;
  }
}

export const keys = {
  me: ["me"] as const,
  version: ["version"] as const,
  host: ["host"] as const,
  apps: ["apps"] as const,
  app: (slug: string) => ["apps", slug] as const,
  deploys: ["deploys"] as const,
  running: ["deploys", "running"] as const,
  deploy: (id: string) => ["deploys", "one", id] as const,
  appDeploys: (slug: string) => ["deploys", "app", slug] as const,
  commands: (slug: string) => ["commands", slug] as const,
  releases: (slug: string) => ["releases", slug] as const,
  postgres: ["postgres"] as const,
  extensions: ["postgres", "extensions"] as const,
  databases: ["databases"] as const,
  redis: ["redis"] as const,
  metrics: (scope: string, range: MetricRange) => ["metrics", scope, range] as const,
  logs: (slug: string, source: LogSource) => ["logs", slug, source] as const,
  security: ["security"] as const,
  builds: ["settings", "builds"] as const,
  update: ["update"] as const,
  nginx: (slug: string) => ["nginx", slug] as const,
  users: ["users"] as const,
  sessions: ["sessions"] as const,
  tokens: ["tokens"] as const,
  github: ["github"] as const,
  githubRepos: ["github", "repos"] as const,
  runtimes: ["runtimes"] as const,
  events: ["events"] as const,
  unread: ["events", "unread"] as const,
  pushPrefs: ["push", "prefs"] as const,
  pushDevices: ["push", "devices"] as const,
  dnsProviders: ["dns-providers"] as const,
  help: ["help"] as const,
  helpTopic: (slug: string) => ["help", slug] as const,
  roles: (name: string) => ["databases", name, "roles"] as const,
  connections: (name: string, range: MetricRange) => ["databases", name, "connections", range] as const,
};

export function useMe(enabled = true) {
  return useQuery({
    queryKey: keys.me,
    queryFn: () => request<Me>("/me"),
    enabled,
    retry: false,
    staleTime: 30_000,
  });
}

export function useVersion() {
  return useQuery({
    queryKey: keys.version,
    queryFn: () => request<VersionInfo>("/version"),
    staleTime: Infinity,
  });
}

export function useHelp() {
  return useQuery({
    queryKey: keys.help,
    queryFn: () => request<HelpTopic[]>("/help"),
    staleTime: Infinity,
  });
}

export function useHelpTopic(slug: string | undefined) {
  return useQuery({
    queryKey: keys.helpTopic(slug ?? ""),
    queryFn: () => request<HelpTopic>(`/help/${slug}`),
    enabled: Boolean(slug),
    staleTime: Infinity,
  });
}

export function useHost() {
  return useQuery({
    queryKey: keys.host,
    queryFn: () => request<HostStatus>("/host"),
    refetchInterval: 10_000,
  });
}

export function useUpdate() {
  return useQuery({
    queryKey: keys.update,
    queryFn: () => request<UpdateStatus>("/update"),
    refetchInterval: (query) => (query.state.data?.running ? 2_000 : 60_000),
  });
}

export function useApps() {
  return useQuery({ queryKey: keys.apps, queryFn: () => request<App[]>("/apps") });
}

export function useApp(slug: string) {
  return useQuery({
    queryKey: keys.app(slug),
    queryFn: () =>
      request<AppDetail>(`/apps/${slug}`).catch((e: unknown) => {
        if (e instanceof ApiError && e.status === 404) return undefined;
        throw e;
      }),
    retry: false,
  });
}

const anyRunning = (deploys: Deploy[] | undefined) => deploys?.some((d) => d.state !== null) ?? false;

const anyFinished = (before: Deploy[] | undefined, after: Deploy[]) =>
  before?.some((d) => d.state !== null && after.some((a) => a.id === d.id && a.state === null)) ?? false;

export function useDeploys(slug?: string) {
  const client = useQueryClient();
  const queryKey = slug ? keys.appDeploys(slug) : keys.deploys;
  return useQuery({
    queryKey,
    queryFn: async () => {
      const deploys = await request<Deploy[]>(slug ? `/apps/${slug}/deploys` : "/deploys");
      if (anyFinished(client.getQueryData<Deploy[]>(queryKey), deploys)) {
        void client.invalidateQueries({ queryKey: keys.apps });
      }
      return deploys;
    },
    refetchInterval: (query) => (anyRunning(query.state.data) ? 2000 : false),
  });
}

/** Polls quickly while one runs and slowly otherwise, so a push shows up without a reload. */
export function useRunningDeploy() {
  return useQuery({
    queryKey: keys.running,
    queryFn: () => request<Deploy | null>("/deploys?running=1"),
    refetchInterval: (query) => (query.state.data ? 2000 : 15_000),
  });
}

export function useDeploy(id: string | null) {
  return useQuery({
    queryKey: keys.deploy(id ?? ""),
    queryFn: () => request<Deploy>(`/deploys/${id}`),
    enabled: id !== null,
    refetchInterval: (query) => (query.state.data?.state !== null ? 2000 : false),
  });
}

export function useReleases(slug: string) {
  return useQuery({
    queryKey: keys.releases(slug),
    queryFn: () => request<Release[]>(`/apps/${slug}/releases`),
  });
}

export function usePostgres() {
  return useQuery({
    queryKey: keys.postgres,
    queryFn: () => request<PostgresStatus>("/postgres"),
    refetchInterval: (query) => (query.state.data?.installing ? 1500 : false),
  });
}

/** What the server can CREATE EXTENSION, plus vector, which Ferrum installs a package for. */
export function useExtensions() {
  return useQuery({
    queryKey: keys.extensions,
    queryFn: () => request<string[]>("/postgres/extensions"),
    staleTime: 60_000,
  });
}

export function useDatabases() {
  return useQuery({
    queryKey: keys.databases,
    queryFn: () => request<Database[]>("/databases"),
    refetchInterval: (query) => (query.state.data?.some((d) => d.restore.running) ? 1500 : false),
  });
}

export function useRedisInstances() {
  return useQuery({ queryKey: keys.redis, queryFn: () => request<RedisListed[]>("/redis") });
}

/** `scope` is "host" or an app slug; the server buckets the window to at most 360 points. */
export function useMetrics(scope: string, range: MetricRange) {
  const path = scope === "host" ? `/metrics?range=${range}` : `/apps/${scope}/metrics?range=${range}`;
  return useQuery({
    queryKey: keys.metrics(scope, range),
    queryFn: () => request<MetricSeries>(path),
    refetchInterval: 30_000,
  });
}

/** Every role of the database with its connections now and its chart over `range`. */
export function useConnections(database: string, range: MetricRange) {
  return useQuery({
    queryKey: keys.connections(database, range),
    queryFn: () => request<DatabaseConnections>(`/databases/${database}/connections?range=${range}`),
    refetchInterval: 30_000,
  });
}

const logQuery = (process: string | null, lines: number) =>
  `lines=${lines}${process ? `&process=${encodeURIComponent(process)}` : ""}`;

/** `process` names the command process whose journal the app log reads; nginx logs ignore it. */
export function useAppLogs(slug: string, source: LogSource, process: string | null, lines = 200, enabled = true) {
  return useQuery({
    queryKey: [...keys.logs(slug, source), process] as const,
    queryFn: () => request<AppLogLine[]>(`/apps/${slug}/logs?source=${source}&${logQuery(process, lines)}`),
    enabled,
  });
}

export function useSecurity() {
  return useQuery({
    queryKey: keys.security,
    queryFn: () => request<Security>("/security"),
    refetchInterval: (query) => {
      const jobs = query.state.data?.jobs;
      return jobs && Object.values(jobs).some((j) => j.running) ? 1_500 : 15_000;
    },
  });
}

export function useBuildLimits() {
  return useQuery({
    queryKey: keys.builds,
    queryFn: () => request<BuildSettings>("/settings/builds"),
  });
}

export function useNginx(slug: string) {
  return useQuery({
    queryKey: keys.nginx(slug),
    queryFn: () => request<NginxFiles>(`/apps/${slug}/nginx`),
  });
}

export function useUsers() {
  return useQuery({ queryKey: keys.users, queryFn: () => request<User[]>("/users") });
}

export function useSessions() {
  return useQuery({ queryKey: keys.sessions, queryFn: () => request<Session[]>("/sessions") });
}

export function useTokens() {
  return useQuery({ queryKey: keys.tokens, queryFn: () => request<ApiToken[]>("/tokens") });
}

export function useGithub() {
  return useQuery({ queryKey: keys.github, queryFn: () => request<GithubStatus>("/github/status") });
}

export function useGithubTags(repository: string | null) {
  return useQuery({
    queryKey: ["github", "tags", repository] as const,
    queryFn: () => request<GithubTag[]>(`/github/repos/${repository}/tags`),
    enabled: repository !== null,
  });
}

export function useGithubRepos() {
  return useQuery({
    queryKey: keys.githubRepos,
    queryFn: () => request<GithubRepo[]>("/github/repos"),
    retry: false,
  });
}

export function useRuntimes() {
  return useQuery({ queryKey: keys.runtimes, queryFn: () => request<Runtimes>("/runtimes") });
}

function useInvalidating<TArgs, TResult>(
  key: readonly unknown[] | Array<readonly unknown[]>,
  run: (args: TArgs) => Promise<TResult>,
) {
  const client = useQueryClient();
  const affected = key.length > 0 && Array.isArray(key[0]) ? (key as Array<readonly unknown[]>) : [key];
  return useMutation({
    mutationFn: run,
    onSuccess: () =>
      Promise.all(affected.map((queryKey) => client.invalidateQueries({ queryKey }))),
  });
}

const body = (value: unknown, method = "POST") => ({ method, body: JSON.stringify(value) });

export function useCreateUser() {
  return useInvalidating(keys.users, (name: string) =>
    request<Enrolled>("/users", body({ name })),
  );
}

export function useEnrollmentLink() {
  return useInvalidating(keys.users, (id: string) =>
    request<{ enrollment_url: string }>(`/users/${id}/enrollment`, { method: "POST" }),
  );
}

export function useRemoveUser() {
  return useInvalidating(keys.users, (id: string) =>
    request<void>(`/users/${id}`, { method: "DELETE" }),
  );
}

export function useCreateToken() {
  return useInvalidating(keys.tokens, (token: { name: string; read_only: boolean }) =>
    request<MintedToken>("/tokens", body(token)),
  );
}

export function useRevokeToken() {
  return useInvalidating(keys.tokens, (id: string) =>
    request<void>(`/tokens/${id}`, { method: "DELETE" }),
  );
}

export function useRevokeSession() {
  return useInvalidating(keys.sessions, (id: string) =>
    request<void>(`/sessions/${id}`, { method: "DELETE" }),
  );
}

export function useDetect() {
  return useMutation({
    mutationFn: (input: { repository: string; ref: string; root: string }) =>
      request<Detected>("/apps/detect", body(input)),
  });
}

export function useCreateApp() {
  return useInvalidating(keys.apps, (app: NewApp) => request<App>("/apps", body(app)));
}

export function useUpdateApp(slug: string) {
  return useInvalidating(keys.apps, (changes: AppChanges) =>
    request<App>(`/apps/${slug}`, body(changes, "PATCH")),
  );
}

export function useDeleteApp(slug: string) {
  return useInvalidating(keys.apps, (deletion: { name: string; uninstall: boolean }) =>
    request<void>(`/apps/${slug}`, body(deletion, "DELETE")),
  );
}

export function usePackageRemoval(slug: string, enabled: boolean) {
  return useQuery({
    queryKey: [...keys.app(slug), "packages"] as const,
    queryFn: () => request<PackageRemoval>(`/apps/${slug}/packages`),
    enabled,
  });
}

export function useSetEnv(slug: string) {
  return useInvalidating(keys.app(slug), (vars: EnvChange[]) =>
    request<void>(`/apps/${slug}/env`, body(vars, "PUT")),
  );
}

export function useInstallPostgres() {
  return useInvalidating(keys.postgres, () =>
    request<PostgresStatus>("/postgres/install", { method: "POST" }),
  );
}

export function useCreateDatabase() {
  return useInvalidating([keys.databases, keys.apps], (database: NewDatabase) =>
    request<Database>("/databases", body(database)),
  );
}

export function useDeleteDatabase() {
  return useInvalidating([keys.databases, keys.apps], (name: string) =>
    request<void>(`/databases/${name}`, body({ name }, "DELETE")),
  );
}

export interface FromDump {
  name: string;
  file: File;
  connection_limit?: number;
  app_slug?: string;
  extensions?: string[];
  onProgress?: (fraction: number) => void;
}

/** Only XMLHttpRequest reports upload progress, so this one call does not go through fetch. */
export function createFromDump({
  name,
  file,
  connection_limit,
  app_slug,
  extensions,
  onProgress,
}: FromDump): Promise<Database> {
  const query = new URLSearchParams();
  if (connection_limit !== undefined) query.set("connection_limit", String(connection_limit));
  if (app_slug) query.set("app_slug", app_slug);
  if (extensions?.length) query.set("extensions", extensions.join(","));
  return new Promise((resolve, reject) => {
    const xhr = new XMLHttpRequest();
    xhr.open("POST", `/api/databases/${name}/restore?${query}`);
    xhr.setRequestHeader("content-type", "application/octet-stream");
    xhr.upload.onprogress = (e) => {
      if (e.lengthComputable) onProgress?.(e.loaded / e.total);
    };
    xhr.onerror = () => reject(new ApiError(0, "Could not reach the server."));
    xhr.onload = () => {
      let body: unknown = null;
      try {
        body = JSON.parse(xhr.responseText);
      } catch {
        body = null;
      }
      if (xhr.status >= 200 && xhr.status < 300) return resolve(body as Database);
      const error = (body as { error?: unknown } | null)?.error;
      reject(
        new ApiError(xhr.status, typeof error === "string" ? error : `${xhr.status} ${xhr.statusText}`),
      );
    };
    xhr.send(file);
  });
}

export function useCreateFromDump() {
  return useInvalidating([keys.databases, keys.apps], createFromDump);
}

export function useEnableExtension() {
  return useInvalidating(keys.databases, (input: { database: string; extension: string }) =>
    request<void>(`/databases/${input.database}/extensions`, body({ name: input.extension })),
  );
}

export function useRoles(name: string) {
  return useQuery({
    queryKey: keys.roles(name),
    queryFn: () => request<DatabaseRole[]>(`/databases/${name}/roles`),
  });
}

export function useCreateRole(name: string) {
  return useInvalidating([keys.databases, keys.apps], (role: NewRole) =>
    request<DatabaseRole>(`/databases/${name}/roles`, body(role)),
  );
}

export function useRemoveRole(name: string) {
  return useInvalidating([keys.databases, keys.apps], (role: string) =>
    request<void>(`/databases/${name}/roles/${role}`, { method: "DELETE" }),
  );
}

export function useRotateRole(name: string) {
  return useInvalidating(keys.roles(name), (role: string) =>
    request<DatabaseRole>(`/databases/${name}/roles/${role}/rotate`, { method: "POST" }),
  );
}

/** Only a signed-in session gets an answer; an API token is refused. */
export function useRoleUrl(name: string) {
  return useMutation({
    mutationFn: (role: string) =>
      request<{ url: string }>(`/databases/${name}/roles/${role}/url`, { method: "POST" }),
  });
}

export function useSetLabels(slug: string) {
  return useInvalidating([keys.apps, keys.databases], (changes: LabelChanges) =>
    request<void>(`/apps/${slug}/labels`, body(changes, "PATCH")),
  );
}

export function useLinkDatabase(slug: string) {
  return useInvalidating([keys.apps, keys.databases], (name: string) =>
    request<void>(`/apps/${slug}/databases/${name}`, { method: "POST" }),
  );
}

export function useUnlinkDatabase(slug: string) {
  return useInvalidating([keys.apps, keys.databases], (name: string) =>
    request<void>(`/apps/${slug}/databases/${name}`, { method: "DELETE" }),
  );
}

export function useRequestRedis(slug: string) {
  return useInvalidating([keys.apps, keys.redis], (maxmemory_mb: number) =>
    request<RedisInstance>(`/apps/${slug}/redis`, body({ maxmemory_mb })),
  );
}

export function useReleaseRedis(slug: string) {
  return useInvalidating([keys.apps, keys.redis], () =>
    request<void>(`/apps/${slug}/redis`, { method: "DELETE" }),
  );
}

export function useCommandRuns(slug: string) {
  return useQuery({
    queryKey: keys.commands(slug),
    queryFn: () => request<CommandRun[]>(`/apps/${slug}/commands`),
    refetchInterval: (query) => (query.state.data?.some((r) => r.finished_at === null) ? 2000 : false),
  });
}

export function useRunCommand(slug: string) {
  return useInvalidating(keys.commands(slug), (command: string) =>
    request<CommandRun>(`/apps/${slug}/commands`, body({ command })),
  );
}

export function useTriggerDeploy(slug: string) {
  return useInvalidating([keys.deploys, keys.apps], (ref?: string) =>
    request<Deploy>(`/apps/${slug}/deploys`, body(ref ? { ref } : {})),
  );
}

export function useRollback(slug: string) {
  return useInvalidating([keys.deploys, keys.apps], (input: { release_id: string; restore_deploy_id?: string }) =>
    request<Deploy>(`/apps/${slug}/rollback`, body(input)),
  );
}

export function useRestoreSnapshot() {
  return useInvalidating(keys.deploys, (id: string) =>
    request<void>(`/snapshots/${id}/restore`, { method: "POST" }),
  );
}

export function useCancelDeploy() {
  return useInvalidating([keys.deploys, keys.apps], (id: string) =>
    request<void>(`/deploys/${id}/cancel`, { method: "POST" }),
  );
}

export function useRetryCertificate(slug: string) {
  return useInvalidating(keys.apps, () =>
    request<void>(`/apps/${slug}/certificates`, { method: "POST" }),
  );
}

export function useRestartApp(slug: string) {
  return useInvalidating([keys.apps, keys.app(slug)], (process?: string) =>
    request<void>(`/apps/${slug}/restart`, process ? body({ process }) : { method: "POST" }),
  );
}

const hardening = (path: string) =>
  useInvalidating([keys.security, keys.host], () =>
    request<Security>(`/security/${path}`, { method: "POST" }),
  );

export function useHideChecklist() {
  return useInvalidating(keys.host, (hidden: boolean) =>
    request<void>("/settings/checklist", body({ hidden }, "PUT")),
  );
}

export function useHideUpgradeNotice() {
  return useInvalidating(keys.host, () => request<void>("/host/upgrade-notice/hide", { method: "POST" }));
}

export const useEnableFirewall = () => hardening("firewall");
export const useEnableFail2ban = () => hardening("fail2ban");
export const useEnableUpdates = () => hardening("updates");

/** The answer is the re-read rule list; a refusal re-reads it too. */
function useFirewallWrite<T>(send: (input: T) => Promise<Firewall>) {
  const client = useQueryClient();
  return useMutation({
    mutationFn: send,
    onSuccess: (firewall) => {
      client.setQueryData<Security>(keys.security, (s) => (s ? { ...s, firewall } : s));
      return client.invalidateQueries({ queryKey: keys.host });
    },
    onError: () => client.invalidateQueries({ queryKey: keys.security }),
  });
}

export const useAddFirewallRule = () =>
  useFirewallWrite((rule: NewFirewallRule) => request<Firewall>("/security/firewall/rules", body(rule)));

export const useRemoveFirewallRule = () =>
  useFirewallWrite((rule: FirewallRule) =>
    request<Firewall>("/security/firewall/rules", body(rule, "DELETE")),
  );

export function useUnban() {
  return useInvalidating([keys.security, keys.host], (ip: string) =>
    request<void>(`/security/bans/${encodeURIComponent(ip)}/unban`, { method: "POST" }),
  );
}

/** The answer is the re-read security view; a refusal re-reads it too. */
function useBansWrite<T>(send: (input: T) => Promise<Security>) {
  const client = useQueryClient();
  return useMutation({
    mutationFn: send,
    onSuccess: (security) => client.setQueryData(keys.security, security),
    onError: () => client.invalidateQueries({ queryKey: keys.security }),
  });
}

export const useAllowlist = () =>
  useBansWrite((ip: string) => request<Security>("/security/allowlist", body({ ip })));

export const useRemoveAllowlistEntry = () =>
  useBansWrite((entry: string) =>
    request<Security>(`/security/allowlist/${encodeURIComponent(entry)}`, { method: "DELETE" }),
  );

export const useSaveFail2banSettings = () =>
  useBansWrite((settings: Fail2banSettings) =>
    request<Security>("/security/fail2ban/settings", body(settings, "PUT")),
  );

export function useDisablePasswords() {
  return useInvalidating(keys.security, (name: string) =>
    request<void>("/security/ssh/disable-passwords", body({ name })),
  );
}

export function useSetBuildLimits() {
  return useInvalidating(keys.builds, (limits: BuildLimits) =>
    request<BuildSettings>("/settings/builds", body(limits, "PUT")),
  );
}

export function useSetTunnelUser() {
  return useInvalidating(keys.postgres, (user: string) =>
    request<void>("/settings/tunnel-user", body({ user }, "PUT")),
  );
}

export function useCheckForUpdate() {
  return useInvalidating(keys.update, () => request<UpdateStatus>("/update/check", { method: "POST" }));
}

export function useApplyUpdate() {
  return useInvalidating(keys.update, () => request<UpdateStatus>("/update", { method: "POST" }));
}

export function useSetAutoUpdate() {
  return useInvalidating(keys.update, (auto: boolean) =>
    request<UpdateStatus>("/settings/updates", body({ auto }, "PUT")),
  );
}

export function useSetCustomNginx(slug: string) {
  return useInvalidating(keys.nginx(slug), (custom: string) =>
    request<void>(`/apps/${slug}/nginx`, body({ custom }, "PUT")),
  );
}

/** Opens an SSE response and hands each `event`/`data` frame over until the body ends. */
async function readFrames(
  path: string,
  onFrame: (event: string, data: string) => boolean | void,
  signal?: AbortSignal,
): Promise<void> {
  const res = await fetch(`/api${path}`, {
    credentials: "same-origin",
    headers: { accept: "text/event-stream" },
    signal,
  });
  if (!res.ok || !res.body) {
    const failed = await res.json().catch(() => null);
    throw new ApiError(res.status, failed?.error ?? `${res.status} ${res.statusText}`);
  }
  const reader = res.body.getReader();
  const decoder = new TextDecoder();
  let buffered = "";
  for (;;) {
    const { value, done } = await reader.read();
    if (done) return;
    buffered += decoder.decode(value, { stream: true });
    const frames = buffered.split("\n\n");
    buffered = frames.pop() ?? "";
    for (const frame of frames) {
      let event = "message";
      const data: string[] = [];
      for (const line of frame.split("\n")) {
        if (line.startsWith("event:")) event = line.slice(6).trim();
        else if (line.startsWith("data:")) data.push(line.slice(5).trim());
      }
      if (data.length === 0) continue;
      if (onFrame(event, data.join("\n")) === true) {
        await reader.cancel();
        return;
      }
    }
  }
}

/** Stored lines first, then live ones; resolves with the outcome once the deploy ends. */
export async function followDeployLog(
  id: string,
  onLine: (line: LogLine) => void,
  signal?: AbortSignal,
): Promise<DeployOutcome> {
  let outcome: DeployOutcome | null = null;
  await readFrames(
    `/deploys/${id}/log`,
    (event, data) => {
      if (event === "done") {
        outcome = (JSON.parse(data) as { outcome: DeployOutcome }).outcome;
        return true;
      }
      if (event === "line") onLine(JSON.parse(data) as LogLine);
    },
    signal,
  );
  if (outcome === null) throw new ApiError(0, "The log ended before the deploy did.");
  return outcome;
}

/** Stored lines first, then live ones; resolves with the exit sentence once the command ends. */
export async function followCommandLog(
  id: string,
  onLine: (line: LogLine) => void,
  signal?: AbortSignal,
): Promise<string> {
  let exit: string | null = null;
  await readFrames(
    `/commands/${id}/log`,
    (event, data) => {
      if (event === "done") {
        exit = (JSON.parse(data) as { exit: string }).exit;
        return true;
      }
      if (event === "line") onLine(JSON.parse(data) as LogLine);
    },
    signal,
  );
  if (exit === null) throw new ApiError(0, "The log ended before the command did.");
  return exit;
}

/** The last lines, then live ones from journald; ends only when `signal` aborts. */
export async function followAppLog(
  slug: string,
  process: string | null,
  lines: number,
  onLine: (line: AppLogLine) => void,
  signal?: AbortSignal,
): Promise<void> {
  await readFrames(
    `/apps/${slug}/logs?follow=1&${logQuery(process, lines)}`,
    (event, data) => {
      if (event === "line") onLine(JSON.parse(data) as AppLogLine);
    },
    signal,
  );
}

export async function resolveVersion(kind: Toolchain, wanted: string | null): Promise<string> {
  const query = wanted ? `?version=${encodeURIComponent(wanted)}` : "";
  const { version } = await request<{ version: string }>(`/runtimes/${kind}/resolve${query}`);
  return version;
}

/** Any answer re-reads the list: a stale row's 404 drops it, a 409 brings its reasons. */
export function useRemoveRuntime() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: ({ kind, version }: Pick<InstalledToolchain, "kind" | "version">) =>
      request<void>(`/runtimes/${kind}/${version}`, { method: "DELETE" }),
    onSettled: () => client.invalidateQueries({ queryKey: keys.runtimes }),
  });
}

/** The install streams progress over SSE, and `EventSource` cannot POST. */
export async function installRuntime(
  kind: Toolchain,
  version: string,
  onProgress: (p: Progress) => void,
): Promise<void> {
  const res = await fetch(`/api/runtimes/${kind}/${version}`, {
    method: "POST",
    credentials: "same-origin",
  });
  if (!res.ok || !res.body) {
    const failed = await res.json().catch(() => null);
    throw new ApiError(res.status, failed?.error ?? `${res.status} ${res.statusText}`);
  }

  const reader = res.body.getReader();
  const decoder = new TextDecoder();
  let buffered = "";
  let last: Progress | null = null;
  for (;;) {
    const { value, done } = await reader.read();
    if (done) break;
    buffered += decoder.decode(value, { stream: true });
    const events = buffered.split("\n\n");
    buffered = events.pop() ?? "";
    for (const event of events) {
      const data = event
        .split("\n")
        .filter((line) => line.startsWith("data:"))
        .map((line) => line.slice(5).trim())
        .join("\n");
      if (!data) continue;
      last = JSON.parse(data) as Progress;
      onProgress(last);
      if (last.state === "failed") throw new ApiError(0, last.error);
    }
  }
  if (last?.state !== "ready") throw new ApiError(0, "The install ended without finishing.");
}

/** GitHub renders a confirmation page, which only a form the browser submits can reach. */
export function useConnectGithub() {
  return useMutation({
    mutationFn: async (organization?: string) => {
      const { manifest, action } = await request<GithubHandoff>(
        "/github/connect",
        body(organization ? { organization } : {}),
      );
      const form = document.createElement("form");
      form.method = "POST";
      form.action = action;
      const field = document.createElement("input");
      field.type = "hidden";
      field.name = "manifest";
      field.value = JSON.stringify(manifest);
      form.appendChild(field);
      document.body.appendChild(form);
      form.submit();
    },
  });
}

export function useDisconnectGithub() {
  return useInvalidating(keys.github, (appId: number) =>
    request<void>(`/github/${appId}`, { method: "DELETE" }),
  );
}

export function useSignOut() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: () => request<void>("/auth/logout", { method: "POST" }),
    onSuccess: () => client.clear(),
  });
}

export function useEvents(unreadOnly = false) {
  return useQuery({
    queryKey: [...keys.events, "list", unreadOnly] as const,
    queryFn: () => request<FerrumEvent[]>(`/events?limit=50${unreadOnly ? "&unread=1" : ""}`),
  });
}

export function useUnreadCount() {
  return useQuery({
    queryKey: keys.unread,
    queryFn: () => request<{ count: number }>("/events/unread"),
    refetchInterval: 15_000,
  });
}

export function useMarkRead() {
  return useInvalidating(keys.events, (which: { ids: string[] } | { all: true }) =>
    request<void>("/events/read", body(which)),
  );
}

export function usePushPrefs() {
  return useQuery({ queryKey: keys.pushPrefs, queryFn: () => request<PushPrefs>("/push/prefs") });
}

export function useSetPushPref() {
  return useInvalidating(keys.pushPrefs, (change: Partial<Record<PushPref, boolean>>) =>
    request<PushPrefs>("/push/prefs", body(change, "PUT")),
  );
}

export function usePushDevices() {
  return useQuery({ queryKey: keys.pushDevices, queryFn: () => request<PushDevice[]>("/push/devices") });
}

export function useRegisterDevice() {
  return useInvalidating(keys.pushDevices, (subscription: PushSubscriptionJSON) =>
    request<PushDevice>("/push/devices", body(subscription)),
  );
}

export function useUnregisterDevice() {
  return useInvalidating(keys.pushDevices, (endpoint: string) =>
    request<void>("/push/devices", body({ endpoint }, "DELETE")),
  );
}

export interface PushTried {
  id: string;
  result: "delivered" | "gone" | "rejected" | "failed";
  status: number | null;
}

export function useTestPush() {
  return useInvalidating(keys.pushDevices, () => request<PushTried[]>("/push/test", { method: "POST" }));
}

export function useDnsProviders() {
  return useQuery({ queryKey: keys.dnsProviders, queryFn: () => request<DnsProvider[]>("/dns-providers") });
}

export function useCreateDnsProvider() {
  return useInvalidating(keys.dnsProviders, (provider: NewDnsProvider) =>
    request<DnsProvider>("/dns-providers", body(provider)),
  );
}

export function useRemoveDnsProvider() {
  return useInvalidating(keys.dnsProviders, (id: string) =>
    request<void>(`/dns-providers/${id}`, { method: "DELETE" }),
  );
}
