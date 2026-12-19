import { describe, expect, test } from "bun:test";
import type { Fail2banSettings } from "@/types/api";
import { ruleLine } from "./bans";

const defaults: Fail2banSettings = { failures: 3, window: "10m", first_ban: "1h", repeat_offenders: true };

describe("ruleLine", () => {
  test("the defaults read as an hour's ban after 3 failures in 10 minutes, longer for repeat offenders", () => {
    expect(ruleLine(defaults)).toBe(
      "Bans for 1 hour after 3 failures in 10 minutes; repeat offenders longer each time, up to a week.",
    );
  });

  test("with repeat offenders off the part after the semicolon is left out", () => {
    expect(ruleLine({ failures: 5, window: "1h", first_ban: "1d", repeat_offenders: false })).toBe(
      "Bans for 1 day after 5 failures in 1 hour.",
    );
  });

  test("one failure is singular", () => {
    expect(ruleLine({ ...defaults, failures: 1 })).toContain("after 1 failure in 10 minutes");
  });
});
