import { cleanup, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";

import type { AccountSidebarSyncStatus } from "../../lib/accountSidebarSync";
import type { PairedHostReachabilityView } from "../../lib/pairedHostReachability";
import type { RegisteredProject } from "../../lib/tauri";
import { remoteHostStore } from "../../state/remoteHostStore";
import { buildSidebarModel, sidebarLiveState, type SidebarModel } from "./sidebarModel";
import { isSidebarSyncStatus, sidebarSyncStatus, sidebarSyncText, type SidebarSyncStatus } from "./sidebarSyncStatus";
import { SidebarView } from "./SidebarView";

const ferryx: RegisteredProject = { workspaceId: "ferryx", repoRoot: "/code/ferryx", gitRoot: "/code/ferryx" };
const unsupported: PairedHostReachabilityView = { supported: false, entry: null };

function model(options: { syncStatus?: SidebarSyncStatus; listingFailures?: Record<string, string> } = {}): SidebarModel {
  return buildSidebarModel({
    source: "desktop", generatedAt: "", projects: [ferryx], activeProjectId: "ferryx",
    worktrees: [{ path: "/code/ferryx", head: "abc", branch: "main", bare: false, detached: false, locked: null, prunable: null }],
    inactiveProjectWorktrees: {}, hosts: [], remoteState: remoteHostStore.getState(), reachability: () => unsupported,
    worktreeOrder: {}, collapsedGroupIds: new Set(), advancedFeatures: true, listingFailures: options.listingFailures ?? {},
    ...(options.syncStatus ? { syncStatus: options.syncStatus } : {}),
  });
}

function renderSidebar(shown: SidebarModel) {
  return render(
    <SidebarView
      model={shown}
      live={sidebarLiveState(shown, {}, "")}
      filter={{ query: "", onChange: () => undefined }}
      actions={{ selectWorktree: () => undefined, toggleGroup: () => undefined }}
    />,
  );
}

const account = (status: AccountSidebarSyncStatus, reason: "rejected" | null = null) => ({ status, reason });

afterEach(() => cleanup());

describe("sidebar sync status", () => {
  it.each([
    ["the account server refused this session (401)", { account: account("unauthorized") }, "signedOut", "Not synced: signed out"],
    ["the account server is too old", { account: account("unsupported") }, "accountTooOld", "Not synced: account server too old"],
    ["the account server is unreachable", { account: account("offline") }, "accountUnreachable", "Not synced: account server unreachable"],
    ["the lane holder is unreachable", { laneHolderUnreachable: true }, "holderUnreachable", "Not synced: supervisor unreachable"],
    [
      "this machine's daemon or the lane holder predates the account sidebar",
      { account: account("synced"), serviceTooOld: true },
      "serviceTooOld",
      "Not synced: background service needs an update",
    ],
    ["the server rejected a document write", { account: account("synced", "rejected") }, "rejected", "Not synced: a change was refused"],
  ] as const)("names the reason when %s", (_label, input, reason, text) => {
    const status = sidebarSyncStatus(input);
    expect(status).toEqual({ reason });
    renderSidebar(model({ syncStatus: status! }));
    const line = screen.getByTestId("sidebar-sync-status");
    expect(line.getAttribute("role")).toBe("status");
    expect(line.dataset.reason).toBe(reason);
    expect(line.textContent).toBe(text);
  });

  it.each(["synced", "connecting", "conflictRetrying", "signedOut"] as const)(
    "shows nothing while the account store is %s and the holder answers", (status) => {
      expect(sidebarSyncStatus({ account: account(status), laneHolderUnreachable: false })).toBeUndefined();
    },
  );

  it("shows nothing when synced: no line, and the snapshot carries no syncStatus", () => {
    const synced = model();
    expect(sidebarSyncStatus({})).toBeUndefined();
    expect("syncStatus" in synced).toBe(false);
    renderSidebar(synced);
    expect(screen.queryByTestId("sidebar-sync-status")).toBeNull();
    expect(document.querySelector('[data-slot="sidebar-footer"]')).toBeNull();
  });

  it("keeps an older background service quiet while no account is in use", () => {
    expect(sidebarSyncStatus({ serviceTooOld: true })).toBeUndefined();
    expect(sidebarSyncStatus({ account: null, serviceTooOld: true })).toBeUndefined();
    expect(sidebarSyncStatus({ account: account("signedOut"), serviceTooOld: true })).toBeUndefined();
    expect(sidebarSyncStatus({ account: account("connecting"), serviceTooOld: true })).toEqual({ reason: "serviceTooOld" });
  });

  it("names one reason, the one affecting the most rows first", () => {
    expect(sidebarSyncStatus({ account: account("synced", "rejected"), serviceTooOld: true })).toEqual({ reason: "serviceTooOld" });
    expect(sidebarSyncStatus({ account: account("synced"), laneHolderUnreachable: true, serviceTooOld: true })).toEqual({ reason: "holderUnreachable" });
    expect(sidebarSyncStatus({ account: account("offline", "rejected"), laneHolderUnreachable: true })).toEqual({ reason: "accountUnreachable" });
    expect(sidebarSyncStatus({ account: account("synced", "rejected"), laneHolderUnreachable: true })).toEqual({ reason: "holderUnreachable" });
  });

  it("shows a placeholder machine offline on its own row, not as the footer line", () => {
    const offline = model({ listingFailures: { ferryx: "Pro is offline" } });
    expect(offline.syncStatus).toBeUndefined();
    expect(offline.projects[0]?.worktrees[0]?.listingFailure).toBe("Pro is offline");
    expect(offline.projects[0]?.status).not.toBeNull();
    renderSidebar(offline);
    expect(screen.queryByTestId("sidebar-sync-status")).toBeNull();
  });

  it("reads an unknown reason from a newer desktop as plain Not synced, and refuses a malformed one", () => {
    const newer = { reason: "somethingNew" } as unknown as SidebarSyncStatus;
    expect(isSidebarSyncStatus(newer)).toBe(true);
    expect(sidebarSyncText(newer)).toBe("Not synced");
    expect(isSidebarSyncStatus({ reason: 3 })).toBe(false);
    expect(isSidebarSyncStatus("holderUnreachable")).toBe(false);
  });
});
