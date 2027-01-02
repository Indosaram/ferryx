import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { describe, expect, it } from "vitest";
import { QUEUE_REASONS, queueReasonHold, queueReasonPill } from "./queueReasons";
import table from "./queueReasons.json";

const crate = resolve(import.meta.dirname, "../../../crates/ferryx-agent-control/src");

/** The wire values `QueueReason::wire` returns, read from the daemon's source. */
function daemonQueueReasons(): string[] {
  const sendQueue = readFileSync(resolve(crate, "send_queue.rs"), "utf8");
  const delivery = readFileSync(resolve(crate, "delivery.rs"), "utf8");
  const body = sendQueue.slice(sendQueue.indexOf("pub fn wire(self)"));
  const arms = body.slice(0, body.indexOf("\n    }\n")).matchAll(/Self::\w+ => (?:"([A-Z_]+)"|(?:delivery::)?([A-Z_]+))/g);
  return [...arms].map(([, literal, constant]) => {
    if (literal) return literal;
    const value = new RegExp(`pub const ${constant}: &str = "([A-Z_]+)";`).exec(sendQueue + delivery)?.[1];
    if (!value) throw new Error(`${constant} not found`);
    return value;
  });
}

describe("queue reasons", () => {
  it("has words for every reason the daemon can name", () => {
    const daemon = daemonQueueReasons();
    expect(daemon.length).toBeGreaterThan(10);
    expect([...QUEUE_REASONS].sort()).toEqual([...daemon].sort());
  });

  it("words every reason in both languages in the file the hub reads too", () => {
    for (const language of ["en", "ko"] as const) {
      const words = table.words[language] as Record<string, { pill: string; hold: string | null }>;
      expect(Object.keys(words).sort()).toEqual([...QUEUE_REASONS].sort());
      for (const reason of QUEUE_REASONS) expect(words[reason].pill).toBeTruthy();
    }
  });

  it("never shows an unknown code, in either language", () => {
    for (const language of ["en", "ko"] as const) {
      expect(queueReasonPill("SOME_NEW_REASON", language)).not.toMatch(/some|SOME|_/);
      expect(queueReasonHold("SOME_NEW_REASON", language)).toBeTruthy();
      expect(queueReasonHold("SOME_NEW_REASON", language)).not.toMatch(/SOME|_/);
    }
  });
});
