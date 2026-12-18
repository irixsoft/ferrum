import { useState, type ReactNode } from "react";
import { useAddFirewallRule, useEnableFirewall, useRemoveFirewallRule } from "@/lib/api";
import { removeQuestion, rulePort } from "@/lib/firewall";
import type { Firewall, FirewallRule, IpVersion, JobStatus, NewFirewallRule } from "@/types/api";
import { EnableButton, enableFailure } from "@/components/EnableButton";
import { Card, CardBody, CardHeader } from "@/components/ui/Card";
import { Badge } from "@/components/ui/Badge";
import { Button } from "@/components/ui/Button";
import { Code } from "@/components/ui/Code";
import { Row } from "@/components/ui/Row";
import { Segmented } from "@/components/ui/Segmented";
import { Sheet } from "@/components/ui/Sheet";

const INPUT =
  "h-9 px-3 bg-inset border border-line-strong rounded-control text-sm text-ink placeholder:text-ink-4 w-full";

const PROTOCOLS: Array<{ value: NewFirewallRule["protocol"]; label: string }> = [
  { value: "tcp", label: "TCP" },
  { value: "udp", label: "UDP" },
  { value: "both", label: "Both" },
];

const IP_VERSION: Record<IpVersion, string> = {
  both: "v4 + v6",
  v4: "v4 only",
  v6: "v6 only",
};

const ruleKey = (r: FirewallRule) =>
  [r.port, r.protocol, r.destination, r.from, r.action, r.direction].join("|");

export function FirewallCard({ firewall, job }: { firewall: Firewall; job: JobStatus }) {
  const enable = useEnableFirewall();
  const failed = enableFailure(job, enable);
  const [adding, setAdding] = useState(false);
  const [removing, setRemoving] = useState<FirewallRule | null>(null);
  return (
    <Card className="h-full">
      <CardHeader
        title="Firewall"
        hint={firewall.enabled ? "Default deny inbound, allow outbound" : "Not enabled"}
        action={
          firewall.enabled ? (
            <>
              {adding ? null : (
                <Button size="sm" variant="ghost" onClick={() => setAdding(true)}>
                  Add rule
                </Button>
              )}
              <Badge tone="ok">Enabled</Badge>
            </>
          ) : (
            <EnableButton label="Enable firewall" job={job} mutation={enable} />
          )
        }
      />
      <CardBody>
        {firewall.enabled && adding ? <AddRule onClose={() => setAdding(false)} /> : null}
        {!firewall.enabled ? (
          <p className="text-[13px] text-ink-2 leading-relaxed">
            SSH on <Code>{firewall.ssh_port}</Code>, 80 and 443 stay open; everything else is denied.
          </p>
        ) : firewall.rules.length ? (
          <dl>
            {firewall.rules.map((r) => (
              <RuleRow key={ruleKey(r)} rule={r} onRemove={() => setRemoving(r)} />
            ))}
          </dl>
        ) : (
          <p className="text-[13px] text-ink-3">No rules.</p>
        )}
        {firewall.persisted ? (
          <p className="text-[12.5px] text-ink-4 mt-3 leading-relaxed">
            This host keeps its own rules in <Code>/etc/iptables/rules.v4</Code>; SSH, 80 and 443 are
            open there too. Once the firewall is enabled, the image's rule restore is switched off
            so ufw is the only owner at boot.
          </p>
        ) : null}
        {failed ? <p className="text-[12.5px] text-fail mt-3">{failed}</p> : null}
      </CardBody>
      <RemoveRule rule={firewall.enabled ? removing : null} onClose={() => setRemoving(null)} />
    </Card>
  );
}

function RuleRow({ rule, onRemove }: { rule: FirewallRule; onRemove: () => void }) {
  return (
    <Row
      label={
        <>
          <Code>{rulePort(rule)}</Code>
          {rule.destination ? <span className="ml-1.5">to {rule.destination}</span> : null}
        </>
      }
      hint={rule.note ? `from ${rule.from} · ${rule.note}` : `from ${rule.from}`}
    >
      <span className="inline-flex items-center gap-1.5">
        <Badge tone={rule.action === "allow" ? "ok" : "neutral"}>{rule.action}</Badge>
        <Badge>{IP_VERSION[rule.ip]}</Badge>
        {rule.direction === "out" ? <Badge tone="hold">out</Badge> : null}
        {rule.protected ? (
          <span className="text-[12px] text-ink-4 ml-1">Protected</span>
        ) : (
          <Button size="sm" variant="ghost" onClick={onRemove}>
            Remove
          </Button>
        )}
      </span>
    </Row>
  );
}

function RemoveRule({ rule, onClose }: { rule: FirewallRule | null; onClose: () => void }) {
  const remove = useRemoveFirewallRule();
  const close = () => {
    remove.reset();
    onClose();
  };
  return (
    <Sheet
      open={rule !== null}
      onClose={close}
      title="Remove rule"
      side="center"
      footer={
        <div className="flex justify-end gap-2">
          <Button variant="ghost" onClick={close}>
            Cancel
          </Button>
          <Button
            variant="danger"
            disabled={!rule || remove.isPending}
            onClick={() => rule && remove.mutate(rule, { onSuccess: close })}
          >
            Remove
          </Button>
        </div>
      }
    >
      {rule ? <p className="text-[13px] text-ink-2 leading-relaxed">{removeQuestion(rule)}</p> : null}
      {remove.error ? <p className="text-[12.5px] text-fail mt-2">{remove.error.message}</p> : null}
    </Sheet>
  );
}

function AddRule({ onClose }: { onClose: () => void }) {
  const add = useAddFirewallRule();
  const [rule, setRule] = useState<NewFirewallRule>({ port: "", protocol: "tcp", from: "", note: "" });
  const set = (change: Partial<NewFirewallRule>) => setRule({ ...rule, ...change });

  return (
    <div className="grid gap-3 mb-4 pb-4 border-b border-line">
      <div className="grid gap-3 sm:grid-cols-2">
        <Field label="Port">
          <input
            autoFocus
            value={rule.port}
            onChange={(e) => set({ port: e.target.value })}
            placeholder="3478 or 49160:49200"
            className={`${INPUT} font-mono text-[13px]`}
          />
        </Field>
        <div className="grid gap-1.5 content-start">
          <span className="text-[13px] text-ink-3">Protocol</span>
          <Segmented
            className="justify-self-start"
            options={PROTOCOLS}
            value={rule.protocol}
            onChange={(protocol) => set({ protocol })}
          />
        </div>
        <Field label="From">
          <input
            value={rule.from}
            onChange={(e) => set({ from: e.target.value })}
            placeholder="Anywhere, or 203.0.113.0/24"
            className={`${INPUT} font-mono text-[13px]`}
          />
        </Field>
        <Field label="Note">
          <input
            value={rule.note}
            maxLength={40}
            onChange={(e) => set({ note: e.target.value })}
            placeholder="coturn"
            className={INPUT}
          />
        </Field>
      </div>
      {add.error ? <p className="text-[12.5px] text-fail">{add.error.message}</p> : null}
      <div className="flex gap-2">
        <Button
          variant="primary"
          onClick={() => add.mutate(rule, { onSuccess: onClose })}
          disabled={!rule.port.trim() || add.isPending}
        >
          Save
        </Button>
        <Button variant="ghost" onClick={onClose}>
          Cancel
        </Button>
      </div>
    </div>
  );
}

function Field({ label, children }: { label: string; children: ReactNode }) {
  return (
    <label className="grid gap-1.5 content-start">
      <span className="text-[13px] text-ink-3">{label}</span>
      {children}
    </label>
  );
}
