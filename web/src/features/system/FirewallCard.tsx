import { useEnableFirewall } from "@/lib/api";
import type { FirewallRule, IpVersion, JobStatus, Security } from "@/types/api";
import { EnableButton, enableFailure } from "@/components/EnableButton";
import { Card, CardBody, CardHeader } from "@/components/ui/Card";
import { Badge } from "@/components/ui/Badge";
import { Code } from "@/components/ui/Code";
import { Row } from "@/components/ui/Row";

const IP_VERSION: Record<IpVersion, string> = {
  both: "v4 + v6",
  v4: "v4 only",
  v6: "v6 only",
};

const ruleKey = (r: FirewallRule) =>
  [r.port, r.protocol, r.destination, r.from, r.action, r.direction].join("|");

export function FirewallCard({ firewall, job }: { firewall: Security["firewall"]; job: JobStatus }) {
  const enable = useEnableFirewall();
  const failed = enableFailure(job, enable);
  return (
    <Card className="h-full">
      <CardHeader
        title="Firewall"
        hint={firewall.enabled ? "Default deny inbound, allow outbound" : "Not enabled"}
        action={
          firewall.enabled ? (
            <Badge tone="ok">Enabled</Badge>
          ) : (
            <EnableButton label="Enable firewall" job={job} mutation={enable} />
          )
        }
      />
      <CardBody>
        {!firewall.enabled ? (
          <p className="text-[13px] text-ink-2 leading-relaxed">
            SSH on <Code>{firewall.ssh_port}</Code>, 80 and 443 stay open; everything else is denied.
          </p>
        ) : firewall.rules.length ? (
          <dl>
            {firewall.rules.map((r) => (
              <RuleRow key={ruleKey(r)} rule={r} />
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
    </Card>
  );
}

function RuleRow({ rule }: { rule: FirewallRule }) {
  return (
    <Row
      label={
        <>
          <Code>{rule.protocol ? `${rule.port}/${rule.protocol}` : rule.port}</Code>
          {rule.destination ? <span className="ml-1.5">to {rule.destination}</span> : null}
        </>
      }
      hint={rule.note ? `from ${rule.from} · ${rule.note}` : `from ${rule.from}`}
    >
      <span className="inline-flex items-center gap-1.5">
        <Badge tone={rule.action === "allow" ? "ok" : "neutral"}>{rule.action}</Badge>
        <Badge>{IP_VERSION[rule.ip]}</Badge>
        {rule.direction === "out" ? <Badge tone="hold">out</Badge> : null}
      </span>
    </Row>
  );
}
