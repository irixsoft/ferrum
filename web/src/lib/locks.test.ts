import { describe, expect, test } from "bun:test";
import type { FileKey, FileRecord, Manifest } from "@/types/api";
import { locked, recordFromManifest, runtimeLine } from "./locks";

const EVERY_KEY = Object.keys({
  runtime: true,
  version: true,
  install: true,
  build: true,
  migrate: true,
  start: true,
  upload_limit: true,
  processes: true,
  paths: true,
  packages: true,
  required_variables: true,
} satisfies Record<FileKey, true>) as FileKey[];

const lockedKeys = (follow: boolean, record: FileRecord | null) => EVERY_KEY.filter((k) => locked(follow, record, k));

const everything: FileRecord = {
  runtime: "bun",
  version: "1.4.5",
  install: "bun install",
  build: "bun run build",
  migrate: "bun run migrate",
  start: "bun run start",
  upload_limit: "600m",
  processes: true,
  paths: true,
  packages: true,
  required_variables: true,
};

describe("locked", () => {
  test("a record stating only the runtime locks the runtime and leaves the version editable", () => {
    expect(lockedKeys(true, { runtime: "bun" })).toEqual(["runtime"]);
  });

  test("nothing locks with Follow off, whatever the record states, nor with Follow on and no record", () => {
    expect(lockedKeys(false, everything)).toEqual([]);
    expect(lockedKeys(true, null)).toEqual([]);
    expect(lockedKeys(true, everything)).toEqual(EVERY_KEY);
  });

  test("the wizard's record from a file stating build and runtime locks those two and nothing else", () => {
    const manifest: Manifest = {
      runtime: "bun",
      version: null,
      processes: [],
      routes: [],
      commands: { install: null, build: "bun run build", migrate: null },
      packages: null,
      database: null,
      redis: null,
      env: null,
    };
    expect(lockedKeys(true, recordFromManifest(manifest))).toEqual(["runtime", "build"]);
  });
});

describe("runtimeLine", () => {
  test("names the runtime and version when the file states the version, and only the runtime otherwise", () => {
    expect(runtimeLine({ runtime: "node" }, { runtime: "bun", version: "1.4.2" })).toBe(
      "ferrum.toml sets Bun 1.4.2. Change it in the repo and deploy, or turn off Follow the repo's file.",
    );
    expect(runtimeLine({ runtime: "node" }, { runtime: "bun" })).toBe(
      "ferrum.toml sets the runtime to Bun. Change it in the repo and deploy, or turn off Follow the repo's file.",
    );
  });

  test("names the file's version when the app runs another", () => {
    const app = { runtime: "bun" as const, runtime_version: "1.4.4" };
    expect(runtimeLine(app, { version: "1.4.5" })).toBe(
      "ferrum.toml sets Bun 1.4.5. Change it in the repo and deploy, or turn off Follow the repo's file.",
    );
  });
});
