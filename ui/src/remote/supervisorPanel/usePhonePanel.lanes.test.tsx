import { act, cleanup, renderHook, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";

import { panelSnapshotFixture } from "../../lib/supervisorPanel/fixtures";
import { createSupervisorFrameBus } from "../home/machineSupervisorSources";
import type { SupervisorFetch, SupervisorHttpResponse } from "../remoteSupervisor";
import { usePhonePanel } from "./usePhonePanel";

afterEach(() => cleanup());

// Deleting this test permits the new sibling frame to invalidate an unrelated initial fleet
// snapshot request, leaving the phone stuck loading even though the sidebar consumed the frame.
it("does not cancel the initial fleet-panel read when a lifecycle frame arrives", async () => {
  const bus = createSupervisorFrameBus();
  let answer!: (response: SupervisorHttpResponse) => void;
  const panel = new Promise<SupervisorHttpResponse>((resolve) => { answer = resolve; });
  const fetchLike = vi.fn<SupervisorFetch>((path) => {
    if (path === "/api/v1/supervisor/panel") return panel;
    if (path === "/api/v1/supervisor/prs") return Promise.resolve({ status: 200, body: JSON.stringify({ prs: [], outage: null, refreshedAtMs: 1 }) });
    if (path.startsWith("/api/v1/supervisor/transcript")) return Promise.resolve({ status: 200, body: JSON.stringify({ messages: [], nextCursor: 0, hasMore: false }) });
    throw new Error(`Unexpected route ${path}`);
  });
  const fetchFor = () => fetchLike;
  const { result } = renderHook(() => usePhonePanel({ hostId: "owner", fetchFor, bus, enabled: true }));
  act(() => bus.emit("owner", { type: "panel.lanes", model: { sections: [], revision: 0 } }));
  await act(async () => { answer({ status: 200, body: JSON.stringify(panelSnapshotFixture) }); await panel; });
  expect(result.current.state.kind).toBe("ready");
  expect(fetchLike.mock.calls.filter(([path]) => path === "/api/v1/supervisor/panel")).toHaveLength(1);
});

// A restart boundary reopens the socket at the persisted head, which a mounted panel may already
// have seen. The reason is the only signal, and one boundary costs exactly one refetch on top of
// the mount read.
it("refetches the panel once on the restart boundary, and never mistook the mount read for one", async () => {
  const bus = createSupervisorFrameBus();
  let reads = 0;
  let firstRead!: (response: SupervisorHttpResponse) => void;
  const pending = new Promise<SupervisorHttpResponse>((resolve) => { firstRead = resolve; });
  const fetchLike = vi.fn<SupervisorFetch>((path) => {
    if (path === "/api/v1/supervisor/panel") {
      reads += 1;
      return reads === 1
        ? pending
        : Promise.resolve({ status: 200, body: JSON.stringify({ ...panelSnapshotFixture, paused: true }) });
    }
    if (path === "/api/v1/supervisor/prs") return Promise.resolve({ status: 200, body: JSON.stringify({ prs: [], outage: null, refreshedAtMs: 1 }) });
    if (path.startsWith("/api/v1/supervisor/transcript")) return Promise.resolve({ status: 200, body: JSON.stringify({ messages: [], nextCursor: 0, hasMore: false }) });
    throw new Error(`Unexpected route ${path}`);
  });
  const fetchFor = () => fetchLike;
  const { result } = renderHook(() => usePhonePanel({ hostId: "owner", fetchFor, bus, enabled: true }));
  await waitFor(() => expect(reads).toBe(1));

  act(() => bus.emit("owner", { type: "inventoryInvalidated", reason: "restart", sequence: "1", revision: "1", payload: {} }));

  await waitFor(() => expect(result.current.state).toMatchObject({ kind: "ready", snapshot: { paused: true } }));
  expect(reads).toBe(2);

  // The pre-restart mount read lands last and must not put the stale fleet back on screen.
  await act(async () => { firstRead({ status: 200, body: JSON.stringify(panelSnapshotFixture) }); await pending; });
  expect(result.current.state).toMatchObject({ kind: "ready", snapshot: { paused: true } });
  expect(reads).toBe(2);
});

// A busy computer sends session frames faster than the first read answers. Dropping that read
// left the phone without the panel until it happened to go quiet.
it("keeps the initial read when a session changes meanwhile, and shows the newer session", async () => {
  const bus = createSupervisorFrameBus();
  let answer!: (response: SupervisorHttpResponse) => void;
  const panel = new Promise<SupervisorHttpResponse>((resolve) => { answer = resolve; });
  const fetchLike = vi.fn<SupervisorFetch>((path) => {
    if (path === "/api/v1/supervisor/panel") return panel;
    if (path === "/api/v1/supervisor/prs") return Promise.resolve({ status: 200, body: JSON.stringify({ prs: [], outage: null, refreshedAtMs: 1 }) });
    if (path.startsWith("/api/v1/supervisor/transcript")) return Promise.resolve({ status: 200, body: JSON.stringify({ messages: [], nextCursor: 0, hasMore: false }) });
    throw new Error(`Unexpected route ${path}`);
  });
  const fetchFor = () => fetchLike;
  const { result } = renderHook(() => usePhonePanel({ hostId: "owner", fetchFor, bus, enabled: true }));
  const read = panelSnapshotFixture.sessions[0];
  const newer = { ...read, updatedAtMs: read.updatedAtMs + 1 };
  act(() => bus.emit("owner", { type: "panel.session", session: newer }));
  await act(async () => { answer({ status: 200, body: JSON.stringify(panelSnapshotFixture) }); await panel; });
  const state = result.current.state;
  if (state.kind !== "ready") throw new Error(`panel is ${state.kind}`);
  expect(state.snapshot.sessions.find((session) => session.sessionRef === read.sessionRef)?.updatedAtMs).toBe(newer.updatedAtMs);
});
