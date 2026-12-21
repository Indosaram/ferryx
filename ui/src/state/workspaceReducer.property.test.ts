import * as fc from "fast-check";
import { describe, expect, it } from "vitest";

import { isTerminalTab, type LayoutState, type TerminalSession, type TerminalTab, type Worktree } from "../lib/types";
import { collectLeafIds, MAX_PANE_RATIO, MIN_PANE_RATIO, type PaneDirection, type PaneNode } from "./paneTree";
import {
  createInitialState,
  isSessionBackendDead,
  workspaceReducer,
  type WorkspaceState,
} from "./workspaceStore";

const fcSeed = process.env.FC_SEED ? Number(process.env.FC_SEED) : undefined;
const fcOptions = (numRuns: number): fc.Parameters<unknown> =>
  fcSeed !== undefined && Number.isFinite(fcSeed) ? { seed: fcSeed, numRuns } : { numRuns };

const WORKTREES: Worktree[] = [
  { path: "/repo/main", branch: "refs/heads/main", head: "", bare: false, detached: false, locked: null, prunable: null },
  { path: "/repo/wt-a", branch: "refs/heads/feat-a", head: "", bare: false, detached: false, locked: null, prunable: null },
];

type TabMeta = {
  id: string;
  worktreePath: string;
  isTerminal: boolean;
  leafIds: string[];
  splitPaths: string[];
  sessionIds: string[];
};

type Model = {
  nextId: number;
  tabs: TabMeta[];
};

type Real = {
  state: WorkspaceState;
};

function collectSplitPaths(node: PaneNode): string[] {
  const paths: string[] = [];
  const visit = (current: PaneNode, path: string) => {
    if (current.type === "leaf") return;
    paths.push(path);
    visit(current.first, path ? `${path}.first` : "first");
    visit(current.second, path ? `${path}.second` : "second");
  };
  visit(node, "");
  return paths;
}

function syncModelFromState(model: Model, state: WorkspaceState): void {
  model.tabs = state.layout.tabs.map((tab) => {
    const paneLayout = state.layout.layoutsByTabId[tab.id];
    const leafIds = paneLayout ? collectLeafIds(paneLayout.root) : [];
    const splitPaths = paneLayout ? collectSplitPaths(paneLayout.root) : [];
    const isTerm = isTerminalTab(tab);
    const sessionIds = isTerm
      ? paneLayout
        ? leafIds
            .map((leafId) => paneLayout.sessionIdsByLeafId[leafId])
            .filter((s): s is string => typeof s === "string" && s.length > 0)
        : [tab.sessionId]
      : [];
    const primarySessionId = sessionIds[0];
    const worktreePath =
      (primarySessionId ? state.sessions[primarySessionId]?.worktreePath : undefined) ??
      WORKTREES[0].path;
    return {
      id: tab.id,
      worktreePath,
      isTerminal: isTerm,
      leafIds,
      splitPaths,
      sessionIds,
    };
  });
}

function makeSession(id: string, worktree: Worktree, backendId: string | null): TerminalSession {
  return {
    id,
    cwd: worktree.path,
    worktreePath: worktree.path,
    workspaceId: "ws-prop",
    // Unmanaged checkouts: only .ferryx-worktrees/<ws-id>/<slug> paths carry an identity.
    worktree: null,
    backendSessionId: backendId,
    lifecycle: backendId === null ? "exited" : "working",
  };
}

function assertLayoutInvariants(layout: LayoutState, sessions: Record<string, TerminalSession>): void {
  // Zero duplicate tab IDs inside a layout.
  const tabIds = layout.tabs.map((t) => t.id);
  expect(new Set(tabIds).size).toBe(tabIds.length);

  for (const tab of layout.tabs) {
    const paneLayout = layout.layoutsByTabId[tab.id];
    if (!paneLayout) continue;

    // Unique leafIds in every tab's pane tree and finite bounded ratios.
    const leafIds = collectLeafIds(paneLayout.root);
    expect(leafIds.length).toBeGreaterThan(0);
    expect(new Set(leafIds).size).toBe(leafIds.length);

    const checkRatios = (node: PaneNode) => {
      if (node.type === "leaf") return;
      expect(Number.isFinite(node.ratio)).toBe(true);
      expect(node.ratio).toBeGreaterThanOrEqual(MIN_PANE_RATIO);
      expect(node.ratio).toBeLessThanOrEqual(MAX_PANE_RATIO);
      checkRatios(node.first);
      checkRatios(node.second);
    };
    checkRatios(paneLayout.root);

    // leafId -> sessionId -> backendSessionId triad consistency for terminal tabs.
    if (isTerminalTab(tab)) {
      for (const leafId of leafIds) {
        const sessionId = paneLayout.sessionIdsByLeafId[leafId];
        expect(typeof sessionId).toBe("string");
        if (sessionId) {
          const session = sessions[sessionId];
          expect(session).toBeDefined();
          expect(session.id).toBe(sessionId);
          expect(session.backendSessionId === null || typeof session.backendSessionId === "string").toBe(true);
        }
      }
    }
  }
}

function assertWorkspaceInvariants(state: WorkspaceState): void {
  // Active + parked layouts must have globally unique tab IDs.
  const allTabs = [
    ...state.layout.tabs,
    ...Object.values(state.worktreeLayouts ?? {}).flatMap((l) => l.tabs),
  ];
  const allTabIds = allTabs.map((t) => t.id);
  expect(new Set(allTabIds).size).toBe(allTabIds.length);

  assertLayoutInvariants(state.layout, state.sessions);
  for (const parked of Object.values(state.worktreeLayouts ?? {})) {
    assertLayoutInvariants(parked, state.sessions);
  }
}

const malformedRatioArb = fc.oneof(
  fc.double({ min: -5, max: 5, noNaN: false, noDefaultInfinity: false }),
  fc.constant(Number.NaN),
  fc.constant(Number.POSITIVE_INFINITY),
);
const directionArb = fc.constantFrom<PaneDirection>("horizontal", "vertical");
const positionArb = fc.constantFrom<"first" | "second">("first", "second");
const worktreeIdxArb = fc.nat(WORKTREES.length - 1);

class AddTabCommand implements fc.Command<Model, Real> {
  constructor(readonly wtIdx: number, readonly isLive: boolean) {}
  check(): boolean {
    return true;
  }
  run(model: Model, real: Real): void {
    const seq = model.nextId++;
    const wt = WORKTREES[this.wtIdx % WORKTREES.length];
    const sessionId = `s-${seq}`;
    const tabId = `t-${seq}`;
    const backendId = this.isLive ? `b-${seq}` : null;
    const session = makeSession(sessionId, wt, backendId);
    const tab: TerminalTab = { id: tabId, label: `Tab ${seq}`, sessionId };
    real.state = workspaceReducer(real.state, {
      type: "ADD_TAB_WITH_SESSION",
      tab,
      session,
      targetWorktreePath: wt.path,
    });
    assertWorkspaceInvariants(real.state);
    syncModelFromState(model, real.state);
  }
  toString(): string {
    return `AddTab(wt=${this.wtIdx}, live=${this.isLive})`;
  }
}

class SplitPaneCommand implements fc.Command<Model, Real> {
  constructor(
    readonly tabIdx: number,
    readonly direction: PaneDirection,
    readonly position: "first" | "second",
  ) {}
  check(model: Readonly<Model>): boolean {
    return model.tabs.some((t) => t.isTerminal);
  }
  run(model: Model, real: Real): void {
    const termTabs = model.tabs.filter((t) => t.isTerminal);
    const targetTab = termTabs[this.tabIdx % termTabs.length];
    const seq = model.nextId++;
    const wt = WORKTREES.find((w) => w.path === targetTab.worktreePath) ?? WORKTREES[0];
    const session = makeSession(`s-${seq}`, wt, `b-${seq}`);
    real.state = workspaceReducer(real.state, {
      type: "SPLIT_PANE",
      tabId: targetTab.id,
      direction: this.direction,
      position: this.position,
      newLeafId: `leaf-${seq}`,
      session,
    });
    assertWorkspaceInvariants(real.state);
    syncModelFromState(model, real.state);
  }
  toString(): string {
    return `SplitPane(tabIdx=${this.tabIdx}, dir=${this.direction}, pos=${this.position})`;
  }
}

class CloseTabCommand implements fc.Command<Model, Real> {
  constructor(readonly tabIdx: number) {}
  check(model: Readonly<Model>): boolean {
    return model.tabs.length > 0;
  }
  run(model: Model, real: Real): void {
    const tab = model.tabs[this.tabIdx % model.tabs.length];
    real.state = workspaceReducer(real.state, { type: "CLOSE_TAB", tabId: tab.id });
    assertWorkspaceInvariants(real.state);
    syncModelFromState(model, real.state);
  }
  toString(): string {
    return `CloseTab(tabIdx=${this.tabIdx})`;
  }
}

class ClosePaneCommand implements fc.Command<Model, Real> {
  constructor(readonly tabIdx: number, readonly leafIdx: number) {}
  check(model: Readonly<Model>): boolean {
    return model.tabs.some((t) => t.isTerminal && t.leafIds.length > 0);
  }
  run(model: Model, real: Real): void {
    const termTabs = model.tabs.filter((t) => t.isTerminal && t.leafIds.length > 0);
    const tab = termTabs[this.tabIdx % termTabs.length];
    const leafId = tab.leafIds[this.leafIdx % tab.leafIds.length];
    real.state = workspaceReducer(real.state, { type: "CLOSE_PANE", tabId: tab.id, leafId });
    assertWorkspaceInvariants(real.state);
    syncModelFromState(model, real.state);
  }
  toString(): string {
    return `ClosePane(tabIdx=${this.tabIdx}, leafIdx=${this.leafIdx})`;
  }
}

class SetPaneRatioCommand implements fc.Command<Model, Real> {
  constructor(
    readonly tabIdx: number,
    readonly splitIdx: number,
    readonly ratio: number,
  ) {}
  check(model: Readonly<Model>): boolean {
    return model.tabs.some((t) => t.splitPaths.length > 0);
  }
  run(model: Model, real: Real): void {
    const splitTabs = model.tabs.filter((t) => t.splitPaths.length > 0);
    const tab = splitTabs[this.tabIdx % splitTabs.length];
    const path = tab.splitPaths[this.splitIdx % tab.splitPaths.length];
    real.state = workspaceReducer(real.state, {
      type: "SET_PANE_RATIO",
      tabId: tab.id,
      path,
      ratio: this.ratio,
      isolated: true,
    });
    assertWorkspaceInvariants(real.state);
    syncModelFromState(model, real.state);
  }
  toString(): string {
    return `SetPaneRatio(tabIdx=${this.tabIdx}, splitIdx=${this.splitIdx}, ratio=${this.ratio})`;
  }
}

class MoveTabToPaneSplitCommand implements fc.Command<Model, Real> {
  constructor(
    readonly srcIdx: number,
    readonly dstOffset: number,
    readonly leafIdx: number,
    readonly direction: PaneDirection,
    readonly position: "first" | "second",
  ) {}
  check(model: Readonly<Model>): boolean {
    return model.tabs.length >= 2 && model.tabs.every((t) => t.leafIds.length > 0);
  }
  run(model: Model, real: Real): void {
    const tabs = model.tabs;
    const sIdx = this.srcIdx % tabs.length;
    const dIdx = (sIdx + 1 + (this.dstOffset % (tabs.length - 1))) % tabs.length;
    const srcTab = tabs[sIdx];
    const dstTab = tabs[dIdx];
    const targetLeafId = dstTab.leafIds[this.leafIdx % dstTab.leafIds.length];
    real.state = workspaceReducer(real.state, {
      type: "MOVE_TAB_TO_PANE_SPLIT",
      sourceTabId: srcTab.id,
      targetTabId: dstTab.id,
      targetLeafId,
      direction: this.direction,
      position: this.position,
    });
    assertWorkspaceInvariants(real.state);
    syncModelFromState(model, real.state);
  }
  toString(): string {
    return `MoveTabToPaneSplit(src=${this.srcIdx}, dstOff=${this.dstOffset}, leaf=${this.leafIdx})`;
  }
}

class ScreenActivityCommand implements fc.Command<Model, Real> {
  constructor(
    readonly tabIdx: number,
    readonly sessionIdx: number,
    readonly activityState: "working" | "blocked" | "idle",
  ) {}
  check(model: Readonly<Model>): boolean {
    return model.tabs.some((t) => t.isTerminal && t.sessionIds.length > 0);
  }
  run(model: Model, real: Real): void {
    const termTabs = model.tabs.filter((t) => t.isTerminal && t.sessionIds.length > 0);
    const tab = termTabs[this.tabIdx % termTabs.length];
    const sessionId = tab.sessionIds[this.sessionIdx % tab.sessionIds.length];
    const wasDead = isSessionBackendDead(real.state, sessionId);
    const prevActivity = real.state.activityBySessionId?.[sessionId]?.state;

    real.state = workspaceReducer(real.state, {
      type: "SESSION_SCREEN_ACTIVITY",
      tabId: tab.id,
      sessionId,
      state: this.activityState,
      ruleId: "prop-rule",
      observed: false,
    });

    // Dead sessions must never transition into working/waiting from screen activity.
    if (wasDead && (this.activityState === "working" || this.activityState === "blocked")) {
      expect(real.state.activityBySessionId?.[sessionId]?.state).toBe(prevActivity);
    }

    assertWorkspaceInvariants(real.state);
    syncModelFromState(model, real.state);
  }
  toString(): string {
    return `ScreenActivity(tabIdx=${this.tabIdx}, sessionIdx=${this.sessionIdx}, state=${this.activityState})`;
  }
}

class RestoreWorkspaceCommand implements fc.Command<Model, Real> {
  check(): boolean {
    return true;
  }
  run(model: Model, real: Real): void {
    const snapshot = structuredClone(real.state);
    real.state = workspaceReducer(real.state, { type: "RESTORE_WORKSPACE", state: snapshot });
    assertWorkspaceInvariants(real.state);
    syncModelFromState(model, real.state);
  }
  toString(): string {
    return "RestoreWorkspace()";
  }
}

describe("workspaceReducer property & model-based tests", () => {
  it("preserves zero duplicate tabs and leafId/sessionId/backendSessionId triad invariants across arbitrary action sequences", () => {
    const commandArb = fc.commands(
      [
        fc.tuple(worktreeIdxArb, fc.boolean()).map(([wt, live]) => new AddTabCommand(wt, live)),
        fc.tuple(fc.nat(16), directionArb, positionArb).map(
          ([idx, dir, pos]) => new SplitPaneCommand(idx, dir, pos),
        ),
        fc.nat(16).map((idx) => new CloseTabCommand(idx)),
        fc.tuple(fc.nat(16), fc.nat(16)).map(([tIdx, lIdx]) => new ClosePaneCommand(tIdx, lIdx)),
        fc.tuple(fc.nat(16), fc.nat(16), malformedRatioArb).map(
          ([tIdx, sIdx, ratio]) => new SetPaneRatioCommand(tIdx, sIdx, ratio),
        ),
        fc.tuple(fc.nat(16), fc.nat(16), fc.nat(16), directionArb, positionArb).map(
          ([s, dOff, lIdx, dir, pos]) => new MoveTabToPaneSplitCommand(s, dOff, lIdx, dir, pos),
        ),
        fc
          .tuple(
            fc.nat(16),
            fc.nat(16),
            fc.constantFrom<"working" | "blocked" | "idle">("working", "blocked", "idle"),
          )
          .map(([tIdx, sIdx, st]) => new ScreenActivityCommand(tIdx, sIdx, st)),
        fc.constant(new RestoreWorkspaceCommand()),
      ],
      { maxCommands: 35 },
    );

    return fc.assert(
      fc.property(commandArb, (cmds) => {
        const setup = () => {
          const state = createInitialState(WORKTREES, "ws-prop");
          const model: Model = { nextId: 1, tabs: [] };
          syncModelFromState(model, state);
          return { model, real: { state } };
        };
        fc.modelRun(setup, cmds);
      }),
      fcOptions(100),
    );
  });
});
