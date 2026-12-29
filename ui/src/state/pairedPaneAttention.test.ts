import { expect, it } from "vitest";

import { groupOf } from "../lib/supervisorPanel/sessionAttention";
import type { FleetSession } from "../lib/supervisorPanel/contract";
import { emptyPanelSnapshot } from "../lib/supervisorPanel/emptySnapshot";
import type { SessionStatusSnapshot } from "../lib/sessionStatusStore";
import type { RegisteredProject } from "../lib/types";
import { attentionBySessionIdFor, selectSessionActivity, type WorkspaceState } from "./workspaceStore";

const HOST = "https://relay.example/host/machine-1";
const WORKSPACE = "daemon:hashed-target";

/** A pane of a paired host holds a proxy id; its daemon reports the session by the owner's id. */
it("a paired pane is working while its daemon says so, whatever this device last read", () => {
  const reported = {
    sessionRef: `${HOST}:owner-session`,
    hostId: HOST,
    state: "working",
    updatedAtMs: 1,
    stale: false,
    attention: {
      group: "working",
      axes: { demand: "none", activity: "working", completion: "none", ownership: "owner", read: "read" },
    },
  } as unknown as FleetSession;
  const status = { ...emptyPanelSnapshot(), sessions: [reported] } as unknown as SessionStatusSnapshot;
  const project = { workspaceId: WORKSPACE, repoRoot: "/repo", target: { kind: "daemon", hostId: HOST } } as unknown as RegisteredProject;
  const pane = "layout-sync:owner-session";
  const state = {
    workspaceId: WORKSPACE,
    sessions: { [pane]: { id: pane, workspaceId: WORKSPACE, backendSessionId: "daemon-session:proxy" } },
    activityBySessionId: { [pane]: { state: "done", title: "maho", isAgent: true, source: "screen", seen: true } },
  } as unknown as WorkspaceState;

  const activity = selectSessionActivity(state, pane, attentionBySessionIdFor(status, [project]));

  expect(activity && groupOf(activity)).toBe("working");
});
