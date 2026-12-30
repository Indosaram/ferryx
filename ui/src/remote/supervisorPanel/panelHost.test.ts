import { describe, expect, it } from "vitest";

import type { UnifiedHostView } from "../home/usePhoneSupervisor";
import type { SupervisorFetch } from "../remoteSupervisor";
import { panelSnapshotFixture } from "../../lib/supervisorPanel/fixtures";
import { DECISION_REPLY_CAPABILITY, effectivePanelState, panelSessionTarget, pinPanelHost, readPanelHost } from "./panelHost";

function host(machineId: string, over: Partial<UnifiedHostView> = {}): UnifiedHostView {
  return {
    machineId,
    label: machineId,
    connection: "live",
    error: null,
    view: { identity: { supervisorId: "s", ownerPrincipal: "o" }, projects: [], goals: [], error: null },
    client: null,
    ...over,
  };
}

describe("pinPanelHost", () => {
  it("pins the single live host that names a supervisor", () => {
    expect(pinPanelHost([host("a", { connection: "disconnected" }), host("b")])).toBe("b");
  });

  it("pins nothing for zero or several live claimants", () => {
    expect(pinPanelHost([])).toBeNull();
    expect(pinPanelHost([host("a", { connection: "unavailable" })])).toBeNull();
    expect(pinPanelHost([host("a"), host("b")])).toBeNull();
  });

  it("does not pin a live host whose snapshot names no identity", () => {
    const view = { identity: null, projects: [], goals: [], error: null };
    expect(pinPanelHost([host("a", { view })])).toBeNull();
  });
});

describe("panelSessionTarget", () => {
  const pinned = { machineId: "machine-uuid-1", referenceHostId: "mac-studio" };

  it("maps a ref whose host part is the pinned machine's reference host id", () => {
    expect(panelSessionTarget("mac-studio:sess-9", pinned)).toEqual({ machineId: "machine-uuid-1", sessionId: "sess-9" });
  });

  it("keeps colons inside the backend session id", () => {
    expect(panelSessionTarget("mac-studio:a:b", pinned)?.sessionId).toBe("a:b");
  });

  it("never treats the account machineId as the host part", () => {
    expect(panelSessionTarget("machine-uuid-1:sess-9", pinned)).toBeNull();
  });

  it("resolves nothing before the reference host id is known or for another host", () => {
    expect(panelSessionTarget("mac-studio:sess-9", { machineId: "m", referenceHostId: null })).toBeNull();
    expect(panelSessionTarget("mac-studio:sess-9", null)).toBeNull();
    expect(panelSessionTarget("win:sess-9", pinned)).toBeNull();
    expect(panelSessionTarget("nocolon", pinned)).toBeNull();
    expect(panelSessionTarget("mac-studio:", pinned)).toBeNull();
  });
});

describe("readPanelHost", () => {
  const reply = (status: number, body: unknown): SupervisorFetch => async () => ({ status, body: JSON.stringify(body) });
  const hostId = async (fetchLike: SupervisorFetch) => (await readPanelHost(fetchLike)).referenceHostId;

  it("reads referenceHostId from capabilities", async () => {
    expect(await hostId(reply(200, { machineId: "m", referenceHostId: " local " }))).toBe("local");
  });

  it("is null when absent, blank, not ok, or unreachable", async () => {
    expect(await hostId(reply(200, { machineId: "m" }))).toBeNull();
    expect(await hostId(reply(200, { referenceHostId: " " }))).toBeNull();
    expect(await hostId(reply(500, {}))).toBeNull();
    expect(await hostId(async () => { throw new Error("offline"); })).toBeNull();
  });

  it("takes decision replies only from an owner that advertises them", async () => {
    const takes = async (body: unknown) => (await readPanelHost(reply(200, body))).decisionReply;
    expect(await takes({ referenceHostId: "local", capabilities: [DECISION_REPLY_CAPABILITY] })).toBe(true);
    // An older owner lists no such capability: the card shows no reply field.
    expect(await takes({ referenceHostId: "local", capabilities: ["sendQueueV1"] })).toBe(false);
    expect(await takes({ referenceHostId: "local" })).toBe(false);
  });
});

describe("effectivePanelState", () => {
  it("names the supervisor's own computer instead of repeating its This computer", () => {
    const [first, second] = panelSnapshotFixture.sessions;
    const snapshot = { ...panelSnapshotFixture, sessions: [{ ...first, hostLabel: "This computer" }, { ...second, hostLabel: "Studio" }] };
    const state = effectivePanelState("mach-1", { kind: "ready", snapshot }, false, "MacBook Pro");
    expect(state.kind === "ready" && state.snapshot.sessions.map((session) => session.hostLabel)).toEqual(["MacBook Pro", "Studio"]);
  });

  it("names an untitled agent session by its agent, not by its folder", () => {
    const [first] = panelSnapshotFixture.sessions;
    const snapshot = { ...panelSnapshotFixture, sessions: [{ ...first, title: "indo", cwd: "/Users/indo", agent: "antigravity" }] };
    const state = effectivePanelState("mach-1", { kind: "ready", snapshot }, false);
    expect(state.kind === "ready" && state.snapshot.sessions[0]?.title).toBe("Antigravity");
  });

  it("names a session by its own title over the folder name the host falls back to", () => {
    const [first, second] = panelSnapshotFixture.sessions;
    const snapshot = {
      ...panelSnapshotFixture,
      sessions: [{ ...first, sessionRef: "mac:s-1" as typeof first.sessionRef, title: "indo" }, { ...second, sessionRef: "mac:s-2" as typeof first.sessionRef, title: "indo" }],
    };
    const state = effectivePanelState("mach-1", { kind: "ready", snapshot }, false, undefined, new Map([["s-1", "Fix the relay"]]));
    expect(state.kind === "ready" && state.snapshot.sessions.map((session) => session.title)).toEqual(["Fix the relay", "indo"]);
  });
});
