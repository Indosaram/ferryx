import { cleanup, renderHook } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";

import { createSupervisorFrameBus } from "../home/machineSupervisorSources";
import type { SupervisorFetch } from "../remoteSupervisor";
import { usePhonePanel } from "./usePhonePanel";

afterEach(() => cleanup());

const decision = { sessionRef: "local:pane-1", promptId: "p1", screenRevision: "rev-3" };

function owner() {
  const posted: { path: string; body: unknown }[] = [];
  const fetchLike = vi.fn<SupervisorFetch>(async (path, init) => {
    if (init?.method === "POST") {
      posted.push({ path, body: JSON.parse(String(init.body)) });
      return { status: 200, body: "{}" };
    }
    // Reads the hook makes on its own; they leave the panel loading, which this test ignores.
    return { status: 503, body: "{}" };
  });
  return { posted, fetchFor: () => fetchLike };
}

it("sends a written reply through the fenced decision answer when the owner takes one", async () => {
  const { posted, fetchFor } = owner();
  const bus = createSupervisorFrameBus();
  const { result } = renderHook(() =>
    usePhonePanel({ hostId: "owner", fetchFor, bus, enabled: true, decisionReply: true }),
  );

  const reply = result.current.actions.reply;
  expect(reply).toBeDefined();
  await reply!(decision, "use the staging bucket");

  expect(posted).toEqual([
    {
      path: "/api/v1/supervisor/decisions/local%3Apane-1/answer",
      body: { promptId: "p1", screenRevision: "rev-3", customText: "use the staging bucket" },
    },
  ]);
});

it("offers no reply to an owner that cannot take one, so the card shows no reply field", () => {
  const { fetchFor } = owner();
  const bus = createSupervisorFrameBus();
  const { result } = renderHook(() => usePhonePanel({ hostId: "owner", fetchFor, bus, enabled: true }));
  expect(result.current.actions.reply).toBeUndefined();
});
