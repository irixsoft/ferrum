import { useState } from "react";
import { Link } from "@tanstack/react-router";
import { ApiError, useEnableUpdates, useHideUpgradeNotice, useHost, useMetrics, useSecurity } from "@/lib/api";
import type { JobStatus, Security } from "@/types/api";
import { PageTitle } from "@/components/PageTitle";
import { EnableButton, enableFailure } from "@/components/EnableButton";
import { ChartKey, MetricChart, type Band } from "@/components/MetricChart";
import { Card, CardBody, CardHeader } from "@/components/ui/Card";
import { Badge } from "@/components/ui/Badge";
import { Button } from "@/components/ui/Button";
import { Meter } from "@/components/ui/Meter";
import { Segmented } from "@/components/ui/Segmented";
import { pct, uptime } from "@/lib/utils";
import { useRange } from "@/lib/range";
import { BansCard } from "./BansCard";
import { FirewallCard } from "./FirewallCard";
import { RuntimesCard } from "./RuntimesCard";
import { SshCard } from "./SshCard";

const BANDS: Record<"cpu" | "memory", Band[]> = {
  cpu: [{ key: "cpu", label: "CPU", varName: "--c-accent", fill: true }],
  memory: [{ key: "memory", label: "Memory", varName: "--c-hold", fill: true }],
};

const message = (e: unknown) => (e instanceof ApiError ? e.message : e ? String(e) : null);
const failure = enableFailure;

export function SystemPage() {
  const { data: host } = useHost();
  const { range } = useRange();
  const { data: metrics } = useMetrics("host", range);
  const { data: security, error: securityError } = useSecurity();
  const [band, setBand] = useState<"cpu" | "memory">("cpu");

  if (!host) return null;

  const mem = pct(host.memory_used_mb, host.memory_total_mb);
  const disk = pct(host.disk_used_gb, host.disk_total_gb);
  const swap = pct(host.swap_used_mb, host.swap_total_mb);

  return (
    <>
      <PageTitle above={`${host.os} · ${host.arch} · up ${uptime(host.uptime_secs)}`} title="System" />

      <div className="grid gap-4 lg:grid-cols-12">
        {host.release.upgrade_notice ? (
          <div className="lg:col-span-12 min-w-0">
            <UpgradeNotice />
          </div>
        ) : null}

        <div className="lg:col-span-8 min-w-0">
          <Card>
            <CardHeader
              title="Load"
              hint="From /proc, sampled into a ring buffer every 10 seconds"
              action={
                <Segmented
                  value={band}
                  onChange={setBand}
                  options={[
                    { value: "cpu", label: "CPU" },
                    { value: "memory", label: "Memory" },
                  ]}
                />
              }
            />
            <CardBody>
              {metrics ? (
                <>
                  <MetricChart {...metrics} bands={BANDS[band]} height={210} />
                  <div className="mt-3">
                    <ChartKey bands={BANDS[band]} />
                  </div>
                </>
              ) : null}
            </CardBody>
          </Card>
        </div>

        <div className="lg:col-span-4 min-w-0">
          <Card>
            <CardHeader title="Capacity" />
            <CardBody className="space-y-4">
              <Gauge
                label="Memory"
                value={mem}
                detail={`${(host.memory_used_mb / 1024).toFixed(1)} / ${(host.memory_total_mb / 1024).toFixed(1)} GB`}
              />
              <Gauge label="Swap" value={swap} detail={`${host.swap_used_mb} / ${host.swap_total_mb} MB`} />
              <Gauge label="Disk" value={disk} detail={`${host.disk_used_gb} / ${host.disk_total_gb} GB`} />
            </CardBody>
          </Card>
        </div>

        {security ? (
          <>
            <div className="lg:col-span-5 min-w-0">
              <FirewallCard firewall={security.firewall} job={security.jobs.firewall} />
            </div>

            <div className="lg:col-span-7 min-w-0">
              <BansCard bans={security.bans} job={security.jobs.fail2ban} />
            </div>

            <div className="lg:col-span-5 min-w-0">
              <Updates updates={security.updates} job={security.jobs.updates} />
            </div>

            <div className="lg:col-span-7 min-w-0">
              <SshCard ssh={security.ssh} hostname={host.hostname} />
            </div>
          </>
        ) : securityError ? (
          <div className="lg:col-span-12 min-w-0">
            <Card>
              <CardHeader title="Hardening" hint="The host did not answer" />
              <CardBody>
                <p className="text-[12.5px] text-fail">{message(securityError)}</p>
              </CardBody>
            </Card>
          </div>
        ) : null}

        <div className="lg:col-span-12 min-w-0">
          <RuntimesCard />
        </div>
      </div>
    </>
  );
}

function UpgradeNotice() {
  const hide = useHideUpgradeNotice();
  return (
    <Card>
      <CardBody className="pt-4 flex flex-wrap items-center gap-x-4 gap-y-3">
        <p className="min-w-0 flex-1 basis-64 text-[13.5px] text-ink-2 leading-relaxed">
          <span className="text-ink font-medium">Ubuntu 26.04 LTS is available.</span> Ferrum 0.2.6 supports
          it; see{" "}
          <Link to="/help/$topic" params={{ topic: "upgrading-ubuntu" }} className="text-accent hover:underline">
            Upgrading Ubuntu
          </Link>{" "}
          before you run <code className="font-mono text-[12.5px]">do-release-upgrade</code>.
        </p>
        {hide.error ? <p className="text-[12.5px] text-fail">{message(hide.error)}</p> : null}
        <Button size="sm" variant="ghost" disabled={hide.isPending} onClick={() => hide.mutate()}>
          Hide
        </Button>
      </CardBody>
    </Card>
  );
}

function Gauge({ label, value, detail }: { label: string; value: number; detail: string }) {
  return (
    <div>
      <div className="flex items-baseline justify-between mb-1.5">
        <span className="text-[13px] text-ink-3">{label}</span>
        <span className="font-mono text-[12.5px] text-ink-4 tnum">{detail}</span>
      </div>
      <Meter value={value} tone={value > 85 ? "fail" : value > 70 ? "run" : "neutral"} />
    </div>
  );
}

function Updates({ updates, job }: { updates: Security["updates"]; job: JobStatus }) {
  const enable = useEnableUpdates();
  return (
    <Card className="h-full">
      <CardHeader
        title="Security updates"
        hint={updates.enabled ? "Applied automatically by unattended-upgrades" : "Not enabled"}
        action={
          updates.enabled ? (
            <Badge tone="ok">Enabled</Badge>
          ) : (
            <EnableButton label="Enable updates" job={job} mutation={enable} />
          )
        }
      />
      <CardBody>
        <p className="text-[13px] text-ink-2 leading-relaxed">
          Ubuntu's security pocket, installed daily without asking.
        </p>
        {failure(job, enable) ? <p className="text-[12.5px] text-fail mt-3">{failure(job, enable)}</p> : null}
      </CardBody>
    </Card>
  );
}
