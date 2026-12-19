import type { FirewallRule } from "@/types/api";

/** The port as the row shows it: `3478/udp`, or the port alone when the rule names no protocol. */
export const rulePort = (rule: FirewallRule) => (rule.protocol ? `${rule.port}/${rule.protocol}` : rule.port);

/** The question the Remove confirmation asks, naming the rule as its row shows it. */
export function removeQuestion(rule: FirewallRule) {
  const target = rule.destination ? `${rulePort(rule)} to ${rule.destination}` : rulePort(rule);
  if (rule.action === "allow" && rule.direction === "in") {
    return `Remove ${target} from ${rule.from}? Connections to it will be refused from now on.`;
  }
  const action = rule.direction === "out" ? `${rule.action} out` : rule.action;
  return `Remove ${action} ${target} from ${rule.from}? ufw stops applying it from now on.`;
}
