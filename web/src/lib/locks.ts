import type { App, FileKey, FileRecord, Manifest, Runtime } from "@/types/api";

export const FROM_FILE = "from the repo's file";

const NAME: Record<Runtime, string> = { node: "Node", bun: "Bun", dotnet: ".NET" };

const AFTER = "Change it in the repo and deploy, or turn off Follow the repo's file.";

export function locked(follow: boolean, record: FileRecord | null, key: FileKey): boolean {
  const value = record?.[key];
  return follow && value !== undefined && value !== null && value !== false;
}

/** The line under a locked Runtime card; null when the record states neither runtime nor version. */
export function runtimeLine(app: Pick<App, "runtime">, record: FileRecord | null): string | null {
  if (record?.version) return `ferrum.toml sets ${NAME[record.runtime ?? app.runtime]} ${record.version}. ${AFTER}`;
  if (record?.runtime) return `ferrum.toml sets the runtime to ${NAME[record.runtime]}. ${AFTER}`;
  return null;
}

/** The record the new-app wizard locks from, read off the tag's ferrum.toml as detection parsed it. */
export function recordFromManifest(manifest: Manifest | null): FileRecord | null {
  if (!manifest) return null;
  const { commands } = manifest;
  return {
    ...(manifest.runtime ? { runtime: manifest.runtime } : {}),
    ...(manifest.version ? { version: manifest.version } : {}),
    ...(commands.install ? { install: commands.install } : {}),
    ...(commands.build ? { build: commands.build } : {}),
    ...(commands.migrate ? { migrate: commands.migrate } : {}),
    processes: manifest.processes.length > 0,
    paths: manifest.routes.some((r) => r.path !== "/"),
    packages: manifest.packages !== null,
    required_variables: manifest.env !== null,
  };
}
