import { cleanup, renderHook } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";

import { createSupervisorFrameBus } from "../home/machineSupervisorSources";
import type { SupervisorFetch } from "../remoteSupervisor";
import { HANDOVER_RETRY_ATTEMPTS, usePhonePanel } from "./usePhonePanel";

afterEach(() => cleanup());

type Answer = { status: number; body: string } | "unreachable";

const refusal = (code: string, detailsCode?: string) =>
  JSON.stringify({ error: { code, message: "raw backend text", ...(detailsCode ? { details: { code: detailsCode } } : {}) } });

/** The owner's computer answering each POST with the next scripted answer; reads stay loading. */
function owner(answers: Answer[]) {
  const posted: { path: string; body: Record<string, unknown> }[] = [];
  const fetchLike = vi.fn<SupervisorFetch>(async (path, init) => {
    if (init?.method !== "POST") return { status: 503, body: "{}" };
    posted.push({ path, body: JSON.parse(String(init.body)) });
    const next = answers.shift() ?? { status: 200, body: "{}" };
    if (next === "unreachable") throw new Error("connection reset");
    return next;
  });
  return { posted, fetchFor: () => fetchLike };
}

function panel(answers: Answer[]) {
  const { posted, fetchFor } = owner(answers);
  const waits: number[] = [];
  const { result } = renderHook(() =>
    usePhonePanel({
      hostId: "owner",
      fetchFor,
      bus: createSupervisorFrameBus(),
      enabled: true,
      decisionReply: true,
      handoverWait: async (attempt) => {
        waits.push(attempt);
      },
    }),
  );
  return { posted, waits, actions: () => result.current.actions };
}

it("asks again with the same request id when an update ends the reply wait, and gets the one reply", async () => {
  const { posted, waits, actions } = panel([
    { status: 503, body: refusal("SUPERVISOR_REPLY_HANDED_OVER") },
    "unreachable",
    { status: 200, body: JSON.stringify({ reply: { text: "Done.", evidence: [] } }) },
  ]);

  const sent = await actions().converse("how is it going", []);

  expect(sent).toEqual({ ok: true, reply: { text: "Done.", evidence: [] } });
  expect(posted).toHaveLength(3);
  const ids = new Set(posted.map(({ body }) => body.requestId));
  expect(ids.size).toBe(1);
  expect(posted.every(({ path }) => path === "/api/v1/supervisor/converse")).toBe(true);
  expect(waits).toEqual([1, 2]);
});

// sps b-m2: for about a second after a handover commit the successor answers MHC_NOT_RUNNING
// until its hub is up (measured live). On 44433dd01 the phone stopped there with that refusal.
it("rides out the successor's start after a hand-over, but not a supervisor that is simply off", async () => {
  const { posted, actions } = panel([
    { status: 503, body: refusal("SUPERVISOR_REPLY_HANDED_OVER") },
    { status: 503, body: refusal("MHC_NOT_RUNNING") },
    { status: 200, body: JSON.stringify({ reply: { text: "Done.", evidence: [] } }) },
  ]);
  await expect(actions().converse("how is it going", [])).resolves.toEqual({ ok: true, reply: { text: "Done.", evidence: [] } });
  expect(new Set(posted.map(({ body }) => body.requestId)).size).toBe(1);

  const off = panel([{ status: 503, body: refusal("MHC_NOT_RUNNING") }]);
  const refused = await off.actions().converse("hello", []);
  expect(refused.ok).toBe(false);
  expect(off.posted).toHaveLength(1);
});

// sps b-m2: the holder kept the message each time; only the reply wait ended. Reported failed
// (as on 44433dd01), the composer offered a resend under a new request id: a second turn.
it("reports a message the holder kept as sent when the reply waits run out", async () => {
  const busy = { status: 503, body: refusal("SUPERVISOR_REPLY_HANDED_OVER") };
  const { posted, actions } = panel(Array.from({ length: HANDOVER_RETRY_ATTEMPTS + 2 }, () => busy));

  const sent = await actions().converse("still there?", []);

  expect(posted).toHaveLength(HANDOVER_RETRY_ATTEMPTS);
  expect(sent).toEqual({ ok: true });
  expect(new Set(posted.map(({ body }) => body.requestId)).size).toBe(1);
});

it("stops after the bounded tries with a plain update message, never the backend's text", async () => {
  const busy = { status: 503, body: refusal("HANDOVER_BUSY") };
  const { posted, actions } = panel(Array.from({ length: HANDOVER_RETRY_ATTEMPTS + 2 }, () => busy));

  const sent = await actions().converse("still there?", []);

  expect(posted).toHaveLength(HANDOVER_RETRY_ATTEMPTS);
  expect(sent.ok).toBe(false);
  if (!sent.ok) expect(sent.message).not.toContain("raw backend text");
});

it("sends a decision answer refused HANDOVER_BUSY again, unchanged, instead of dropping it", async () => {
  const { posted, actions } = panel([{ status: 503, body: refusal("INVENTORY_INCOMPLETE", "HANDOVER_BUSY") }]);
  const decision = { sessionRef: "local:pane-1", promptId: "p1", screenRevision: "rev-3" };

  const sent = await actions().answer(decision, 2);

  expect(sent).toEqual({ ok: true });
  expect(posted).toHaveLength(2);
  expect(posted[1]).toEqual(posted[0]);
});

it("never sends a decision answer twice when the computer drops the connection", async () => {
  const { posted, actions } = panel(["unreachable"]);
  const decision = { sessionRef: "local:pane-1", promptId: "p1", screenRevision: "rev-3" };

  const sent = await actions().answer(decision, 2);

  expect(sent).toEqual({ ok: false, stale: false, message: "This computer is not reachable right now." });
  expect(posted).toHaveLength(1);
});
