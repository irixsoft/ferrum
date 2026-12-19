import type { ConnectionPoint, MetricRange, RoleConnections } from "@/types/api";

/** The role the picker opens on: the most busy + idle connections now, the owner on a tie. */
export function busiest(roles: RoleConnections[]): string | undefined {
  let best: RoleConnections | undefined;
  for (const r of roles) {
    if (!best || r.now.busy + r.now.idle > best.now.busy + best.now.idle) best = r;
  }
  return best?.role;
}

export const roleLabel = (r: RoleConnections) => (r.owner ? `${r.role} · owner` : r.role);

const pad = (n: number) => String(n).padStart(2, "0");

export function pointText(point: ConnectionPoint, limit: number, range: MetricRange) {
  const at = new Date(point.at * 1000);
  const clock = `${pad(at.getHours())}:${pad(at.getMinutes())}`;
  const time =
    range === "7d" ? `${at.toLocaleDateString(undefined, { day: "numeric", month: "short" })} ${clock}` : clock;
  return `${time} · busy ${point.busy} · idle ${point.idle} · limit ${limit}`;
}
