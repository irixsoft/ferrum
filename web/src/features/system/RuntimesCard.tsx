import { useState } from "react";
import { ApiError, installRuntime, resolveVersion, useRemoveRuntime, useRuntimes } from "@/lib/api";
import type { InstalledToolchain, Progress, Toolchain } from "@/types/api";
import { RuntimeMark, runtimeLabel } from "@/components/RuntimeMark";
import { Card, CardBody, CardFoot, CardHeader } from "@/components/ui/Card";
import { Button } from "@/components/ui/Button";
import { Code } from "@/components/ui/Code";
import { Segmented } from "@/components/ui/Segmented";
import { Sheet } from "@/components/ui/Sheet";
import { bytes } from "@/lib/utils";
import { ProgressLine } from "@/features/apps/NewAppPage";

const INPUT =
  "h-9 px-3 bg-inset border border-line-strong rounded-control text-sm text-ink placeholder:text-ink-4 w-full disabled:opacity-50";

const KINDS: Toolchain[] = ["node", "bun", "dotnet"];

const VERSION_HINT: Record<Exclude<Toolchain, "dotnet">, string> = {
  node: "A full version such as 22.11.0, a partial one such as 22, or latest",
  bun: "A full version such as 1.4.5, a partial one such as 1.4, or latest",
};

export function RuntimesCard() {
  const { data } = useRuntimes();
  const [adding, setAdding] = useState(false);
  const [removing, setRemoving] = useState<InstalledToolchain | null>(null);
  if (!data) return null;

  const empty = data.installed.length === 0;
  const open = (
    <Button size="sm" variant="ghost" onClick={() => setAdding(true)}>
      Install a version
    </Button>
  );

  return (
    <Card>
      <CardHeader
        title="Runtimes"
        hint="Toolchains installed for your apps, one directory per version"
        action={adding || empty ? null : open}
      />
      <CardBody className="pb-3">
        {adding ? <InstallVersion channels={data.dotnet_channels} onClose={() => setAdding(false)} /> : null}
        {empty ? (
          <div className="grid gap-3 justify-items-start">
            <p className="text-[13px] text-ink-3">
              No toolchains yet. Install one here, or create an app and Ferrum installs what it needs.
            </p>
            {adding ? null : open}
          </div>
        ) : (
          <ul>
            {data.installed.map((t) => (
              <li key={`${t.kind}-${t.version}`} className="py-3 border-b border-line last:border-0 min-w-0">
                <div className="flex items-center gap-x-3 gap-y-1 flex-wrap">
                  <RuntimeMark runtime={t.kind} version={t.version} />
                  <span className="text-[12.5px] text-ink-3">
                    {t.used_by.length ? `used by ${t.used_by.join(", ")}` : "used by nothing yet"}
                  </span>
                  <span className="ml-auto text-[12.5px] text-ink-4 tnum">{bytes(t.size_bytes)}</span>
                </div>
                <div className="flex items-center gap-2 mt-2">
                  <Code className="flex-1 min-w-0 break-all">{t.path}</Code>
                  <Button size="sm" variant="ghost" onClick={() => navigator.clipboard?.writeText(t.path)}>
                    Copy
                  </Button>
                  <Button
                    size="sm"
                    variant="ghost"
                    disabled={t.in_use.length > 0}
                    onClick={() => setRemoving(t)}
                  >
                    Remove
                  </Button>
                </div>
                {t.in_use.length ? (
                  <p className="text-[12px] text-ink-4 mt-1.5">{t.in_use.join("; ")}</p>
                ) : null}
              </li>
            ))}
          </ul>
        )}
      </CardBody>
      <RemoveToolchain toolchain={removing} onClose={() => setRemoving(null)} />
      <CardFoot>
        <span>
          Toolchains are private to Ferrum and are never on the system PATH. Run one over SSH with its
          full path.
        </span>
      </CardFoot>
    </Card>
  );
}

function RemoveToolchain({ toolchain, onClose }: { toolchain: InstalledToolchain | null; onClose: () => void }) {
  const remove = useRemoveRuntime();
  const close = () => {
    remove.reset();
    onClose();
  };
  const confirm = (t: InstalledToolchain) =>
    remove.mutate(t, {
      onSuccess: close,
      onError: (e) => {
        if (e instanceof ApiError && e.status === 404) close();
      },
    });
  return (
    <Sheet
      open={toolchain !== null}
      onClose={close}
      title="Remove toolchain"
      side="center"
      footer={
        <div className="flex justify-end gap-2">
          <Button variant="ghost" onClick={close}>
            Cancel
          </Button>
          <Button
            variant="danger"
            disabled={!toolchain || remove.isPending}
            onClick={() => toolchain && confirm(toolchain)}
          >
            Remove
          </Button>
        </div>
      }
    >
      {toolchain ? (
        <p className="text-[13px] text-ink-2 leading-relaxed">
          Remove {runtimeLabel(toolchain.kind)} {toolchain.version}? Frees {bytes(toolchain.size_bytes)}. Rolling
          back to a release that used it will need it installed again.
        </p>
      ) : null}
      {remove.error ? <p className="text-[12.5px] text-fail mt-2">{remove.error.message}</p> : null}
    </Sheet>
  );
}

function InstallVersion({ channels, onClose }: { channels: string[]; onClose: () => void }) {
  const runtimes = useRuntimes();
  const [kind, setKind] = useState<Toolchain>("node");
  const [version, setVersion] = useState("");
  const [channel, setChannel] = useState(channels[0] ?? "");
  const [installing, setInstalling] = useState<{ kind: Toolchain; version: string } | null>(null);
  const [progress, setProgress] = useState<Progress | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const wanted = kind === "dotnet" ? channel : version.trim();

  const install = async () => {
    setBusy(true);
    setError(null);
    setProgress(null);
    try {
      const resolved = await resolveVersion(kind, wanted.toLowerCase() === "latest" ? null : wanted);
      setInstalling({ kind, version: resolved });
      await installRuntime(kind, resolved, setProgress);
      await runtimes.refetch();
      onClose();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      setInstalling(null);
      setProgress(null);
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="grid gap-3 mb-4 pb-4 border-b border-line">
      <div className="grid gap-3 sm:grid-cols-2">
        <div className="grid gap-1.5 content-start">
          <span className="text-[13px] text-ink-3">Runtime</span>
          <Segmented
            className="justify-self-start"
            options={KINDS.map((k) => ({ value: k, label: runtimeLabel(k) }))}
            value={kind}
            onChange={(k) => {
              if (busy) return;
              setKind(k);
              setError(null);
            }}
          />
        </div>
        {kind === "dotnet" ? (
          <label className="grid gap-1.5 content-start">
            <span className="text-[13px] text-ink-3">Channel</span>
            <select
              value={channel}
              disabled={busy}
              onChange={(e) => setChannel(e.target.value)}
              className={INPUT}
            >
              {channels.map((c, i) => (
                <option key={c} value={c}>
                  {i === 0 ? c : `${c} — out of support`}
                </option>
              ))}
            </select>
          </label>
        ) : (
          <label className="grid gap-1.5 content-start">
            <span className="text-[13px] text-ink-3">Version</span>
            <input
              autoFocus
              value={version}
              disabled={busy}
              onChange={(e) => setVersion(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter" && wanted && !busy) void install();
              }}
              className={`${INPUT} font-mono text-[13px]`}
            />
            <span className="text-[12px] text-ink-4">{VERSION_HINT[kind]}</span>
          </label>
        )}
      </div>
      {installing ? (
        <div className="grid gap-2">
          <RuntimeMark runtime={installing.kind} version={installing.version} />
          {progress ? <ProgressLine progress={progress} /> : null}
        </div>
      ) : null}
      {error ? <p className="text-[12.5px] text-fail">{error}</p> : null}
      <div className="flex gap-2">
        <Button variant="primary" onClick={install} disabled={!wanted || busy}>
          {busy ? "Installing…" : "Install"}
        </Button>
        <Button variant="ghost" onClick={onClose} disabled={busy}>
          Cancel
        </Button>
      </div>
    </div>
  );
}
