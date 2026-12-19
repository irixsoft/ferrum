import { useState, type ReactNode } from "react";
import { ShieldOff } from "lucide-react";
import {
  ApiError,
  useAllowlist,
  useEnableFail2ban,
  useRemoveAllowlistEntry,
  useSaveFail2banSettings,
  useUnban,
} from "@/lib/api";
import { ruleLine } from "@/lib/bans";
import type { BanWindow, Bans, Fail2banSettings, FirstBan, JobStatus } from "@/types/api";
import { EnableButton, enableFailure } from "@/components/EnableButton";
import { Card, CardBody, CardHeader } from "@/components/ui/Card";
import { Button } from "@/components/ui/Button";
import { Badge } from "@/components/ui/Badge";
import { Segmented } from "@/components/ui/Segmented";
import { ago } from "@/lib/utils";

const INPUT =
  "h-9 px-3 bg-inset border border-line-strong rounded-control text-sm text-ink placeholder:text-ink-4 w-full";

const FAILURES = Array.from({ length: 20 }, (_, i) => i + 1);

const WINDOWS: Array<{ value: BanWindow; label: string }> = [
  { value: "5m", label: "5 min" },
  { value: "10m", label: "10 min" },
  { value: "1h", label: "1 hour" },
  { value: "1d", label: "1 day" },
];

const FIRST_BANS: Array<{ value: FirstBan; label: string }> = [
  { value: "10m", label: "10 min" },
  { value: "1h", label: "1 hour" },
  { value: "1d", label: "1 day" },
  { value: "1w", label: "1 week" },
];

const REPEAT: Array<{ value: "on" | "off"; label: string }> = [
  { value: "on", label: "On" },
  { value: "off", label: "Off" },
];

const message = (e: unknown) => (e instanceof ApiError ? e.message : e ? String(e) : null);

export function BansCard({ bans, job }: { bans: Bans; job: JobStatus }) {
  const enable = useEnableFail2ban();
  const unban = useUnban();
  const [adding, setAdding] = useState(false);
  const [editing, setEditing] = useState(false);
  const failed = enableFailure(job, enable);

  return (
    <Card className="h-full">
      <CardHeader
        title="Banned addresses"
        hint={
          bans.on
            ? `${bans.banned.length} currently banned across ${bans.jails.length} jails`
            : "fail2ban is not enabled"
        }
        action={
          <>
            {adding ? null : (
              <Button size="sm" variant="ghost" onClick={() => setAdding(true)}>
                Allowlist an IP
              </Button>
            )}
            {!bans.on ? (
              <EnableButton label="Enable fail2ban" job={job} mutation={enable} />
            ) : editing ? null : (
              <Button size="sm" variant="ghost" onClick={() => setEditing(true)}>
                Settings
              </Button>
            )}
          </>
        }
      />
      <CardBody className="pb-3">
        {bans.on ? (
          <p className="text-[13px] text-ink-2 leading-relaxed mb-3">{ruleLine(bans.settings)}</p>
        ) : (
          <p className="text-[13px] text-ink-2 leading-relaxed mb-3">
            Jails for sshd and three nginx patterns, banning for an hour after three failures in ten
            minutes, longer for repeat offenders.
          </p>
        )}
        {bans.on && editing ? <SettingsForm stored={bans.settings} onClose={() => setEditing(false)} /> : null}
        {adding ? <AddEntry onClose={() => setAdding(false)} /> : null}
        {failed ? <p className="text-[12.5px] text-fail mb-3">{failed}</p> : null}
        {!bans.on ? null : bans.banned.length === 0 ? (
          <p className="text-[13px] text-ink-4">Nothing is banned right now.</p>
        ) : (
          <ul>
            {bans.banned.map((b) => (
              <li
                key={`${b.jail}-${b.ip}`}
                className="flex items-center gap-x-3 gap-y-1 flex-wrap py-2.5 border-b border-line last:border-0"
              >
                <span className="font-mono text-[13px] text-ink">{b.ip}</span>
                <Badge>{b.jail}</Badge>
                <Button
                  size="sm"
                  variant="ghost"
                  className="ml-auto order-last sm:order-none"
                  disabled={unban.isPending}
                  onClick={() => unban.mutate(b.ip)}
                >
                  <ShieldOff size={13} />
                  Unban
                </Button>
                {b.banned_at ? (
                  <span className="text-[12.5px] text-ink-4 basis-full sm:basis-auto sm:order-none">
                    banned {ago(b.banned_at)}
                  </span>
                ) : null}
              </li>
            ))}
          </ul>
        )}
        {bans.allowlist.length ? <NeverBanned entries={bans.allowlist} /> : null}
      </CardBody>
    </Card>
  );
}

function NeverBanned({ entries }: { entries: string[] }) {
  const remove = useRemoveAllowlistEntry();
  return (
    <div className="mt-4">
      <p className="text-[12.5px] text-ink-3">Never banned</p>
      <ul>
        {entries.map((entry) => (
          <li key={entry} className="flex items-center gap-3 py-2 border-b border-line last:border-0">
            <span className="font-mono text-[13px] text-ink">{entry}</span>
            <Button
              size="sm"
              variant="ghost"
              className="ml-auto"
              disabled={remove.isPending}
              onClick={() => remove.mutate(entry)}
            >
              Remove
            </Button>
          </li>
        ))}
      </ul>
      {remove.error ? <p className="text-[12.5px] text-fail mt-2">{message(remove.error)}</p> : null}
    </div>
  );
}

function AddEntry({ onClose }: { onClose: () => void }) {
  const allow = useAllowlist();
  const [entry, setEntry] = useState("");
  const submit = () => {
    if (entry.trim()) allow.mutate(entry.trim(), { onSuccess: onClose });
  };
  return (
    <div className="mb-3">
      <div className="flex gap-2">
        <input
          autoFocus
          value={entry}
          onChange={(e) => setEntry(e.target.value)}
          onKeyDown={(e) => e.key === "Enter" && submit()}
          placeholder="203.0.113.9 or 203.0.113.0/24"
          className={`${INPUT} flex-1 font-mono`}
        />
        <Button variant="primary" onClick={submit} disabled={!entry.trim() || allow.isPending}>
          Never ban
        </Button>
        <Button variant="ghost" onClick={onClose}>
          Cancel
        </Button>
      </div>
      {allow.error ? <p className="text-[12.5px] text-fail mt-2">{message(allow.error)}</p> : null}
    </div>
  );
}

function SettingsForm({ stored, onClose }: { stored: Fail2banSettings; onClose: () => void }) {
  const save = useSaveFail2banSettings();
  const [draft, setDraft] = useState(stored);
  const set = (change: Partial<Fail2banSettings>) => setDraft({ ...draft, ...change });

  return (
    <div className="grid gap-3 mb-4 pb-4 border-b border-line">
      <Field label="Failures before a ban">
        <select
          aria-label="Failures before a ban"
          value={draft.failures}
          onChange={(e) => set({ failures: Number(e.target.value) })}
          className={`${INPUT} sm:w-24`}
        >
          {FAILURES.map((n) => (
            <option key={n} value={n}>
              {n}
            </option>
          ))}
        </select>
      </Field>
      <Field label="Within">
        <Segmented
          className="justify-self-start"
          options={WINDOWS}
          value={draft.window}
          onChange={(window) => set({ window })}
        />
      </Field>
      <Field label="First ban lasts">
        <Segmented
          className="justify-self-start"
          options={FIRST_BANS}
          value={draft.first_ban}
          onChange={(first_ban) => set({ first_ban })}
        />
      </Field>
      <Field label="Repeat offenders" hint="Each new ban of the same address lasts twice the last, up to 1 week.">
        <Segmented
          className="justify-self-start"
          options={REPEAT}
          value={draft.repeat_offenders ? "on" : "off"}
          onChange={(v) => set({ repeat_offenders: v === "on" })}
        />
      </Field>
      {save.error ? <p className="text-[12.5px] text-fail">{message(save.error)}</p> : null}
      <div className="flex gap-2">
        <Button variant="primary" onClick={() => save.mutate(draft, { onSuccess: onClose })} disabled={save.isPending}>
          Save
        </Button>
        <Button variant="ghost" onClick={onClose}>
          Cancel
        </Button>
      </div>
    </div>
  );
}

function Field({ label, hint, children }: { label: string; hint?: string; children: ReactNode }) {
  return (
    <div className="grid gap-1.5 content-start">
      <span className="text-[13px] text-ink-3">{label}</span>
      {children}
      {hint ? <span className="text-[12px] text-ink-4">{hint}</span> : null}
    </div>
  );
}
