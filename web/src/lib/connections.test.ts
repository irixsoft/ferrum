import { describe, expect, test } from "bun:test";
import type { RoleConnections } from "@/types/api";
import { busiest } from "./connections";

const role = (name: string, owner: boolean, busy: number, idle: number): RoleConnections => ({
  role: name,
  owner,
  limit: 20,
  now: { busy, idle },
  points: [],
});

describe("busiest", () => {
  test("opens on the role with the most busy + idle connections now", () => {
    expect(
      busiest([
        role("aiosh_web_prod", true, 4, 0),
        role("aiosh_web_prod_app", false, 1, 19),
        role("aiosh_web_prod_jobs", false, 3, 2),
      ]),
    ).toBe("aiosh_web_prod_app");
  });

  test("keeps the owner when the counts tie", () => {
    expect(busiest([role("ledger_prod", true, 0, 0), role("ledger_prod_app", false, 0, 0)])).toBe("ledger_prod");
  });
});
