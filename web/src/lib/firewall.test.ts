import { describe, expect, test } from "bun:test";
import type { FirewallRule } from "@/types/api";
import { removeQuestion } from "./firewall";

const turn: FirewallRule = {
  port: "3478",
  protocol: "udp",
  destination: null,
  from: "Anywhere",
  action: "allow",
  direction: "in",
  ip: "both",
  note: "coturn",
  protected: false,
};

describe("removeQuestion", () => {
  test("an inbound allow names its port, protocol and source and says connections will be refused", () => {
    expect(removeQuestion(turn)).toBe(
      "Remove 3478/udp from Anywhere? Connections to it will be refused from now on.",
    );
  });

  test("a deny names its action and says ufw stops applying it", () => {
    expect(removeQuestion({ ...turn, action: "deny", from: "203.0.113.5", ip: "v4" })).toBe(
      "Remove deny 3478/udp from 203.0.113.5? ufw stops applying it from now on.",
    );
  });

  test("an outbound rule says out, and a destination is named as the row shows it", () => {
    expect(removeQuestion({ ...turn, port: "25", protocol: "tcp", direction: "out" })).toBe(
      "Remove allow out 25/tcp from Anywhere? ufw stops applying it from now on.",
    );
    expect(removeQuestion({ ...turn, destination: "10.0.0.5", protocol: null })).toBe(
      "Remove 3478 to 10.0.0.5 from Anywhere? Connections to it will be refused from now on.",
    );
  });
});
