import type { BanWindow, Fail2banSettings, FirstBan } from "@/types/api";

const SPOKEN: Record<BanWindow | FirstBan, string> = {
  "5m": "5 minutes",
  "10m": "10 minutes",
  "1h": "1 hour",
  "1d": "1 day",
  "1w": "1 week",
};

/** The Banned addresses card's sentence for the ban rules in force. */
export function ruleLine(settings: Fail2banSettings) {
  const failures = settings.failures === 1 ? "1 failure" : `${settings.failures} failures`;
  const line = `Bans for ${SPOKEN[settings.first_ban]} after ${failures} in ${SPOKEN[settings.window]}`;
  return settings.repeat_offenders ? `${line}; repeat offenders longer each time, up to a week.` : `${line}.`;
}
