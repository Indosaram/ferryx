import { beforeEach, describe, expect, it } from "vitest";

import {
  hideRolePane,
  parseRolePane,
  readHiddenRolePanes,
  rememberRolePaneTitles,
  resetRolePaneTitlesForTest,
  rolePaneKey,
  rolePaneLabel,
  rolePanesBlockDelete,
  rolePanesKeepWorking,
  showRolePane,
} from "./rolePanes";
import { ROLE_PANES_HIDDEN_STORAGE_KEY } from "./storageKeys";

describe("parseRolePane", () => {
  it("reads the wire role and trims its name", () => {
    expect(parseRolePane({ role: "worker", name: "  fix login " })).toEqual({ role: "worker", name: "fix login" });
    expect(parseRolePane({ role: "supervisor", name: "" })).toEqual({ role: "supervisor" });
  });

  it("is none for an older host, an unknown role or a malformed value", () => {
    expect(parseRolePane(undefined)).toBeNull();
    expect(parseRolePane(null)).toBeNull();
    expect(parseRolePane({ role: "janitor" })).toBeNull();
    expect(parseRolePane([{ role: "worker" }])).toBeNull();
    expect(parseRolePane({ name: "x" })).toBeNull();
  });
});

describe("rolePaneLabel", () => {
  it("labels the supervisor Supervisor whatever it was launched with", () => {
    expect(rolePaneLabel({ role: "supervisor", name: "omon" })).toBe("Supervisor");
  });

  it("labels a channel pane with its channel and other panes with their name", () => {
    expect(rolePaneLabel({ role: "channel", name: "slack:#ops" })).toBe("slack:#ops");
    expect(rolePaneLabel({ role: "job", name: "nightly digest" })).toBe("nightly digest");
    expect(rolePaneLabel({ role: "worker" })).toBe("Worker");
  });

  it("names the computer of a pane another computer runs", () => {
    expect(rolePaneLabel({ role: "supervisor" }, "maho-mac")).toBe("Supervisor · maho-mac");
    expect(rolePaneLabel({ role: "worker", name: "w" }, "  ")).toBe("w");
  });
});

describe("rolePaneKey", () => {
  it("keeps one key for the supervisor however often it restarts, and one per named pane", () => {
    expect(rolePaneKey({ role: "supervisor", name: "a" })).toBe(rolePaneKey({ role: "supervisor", name: "b" }));
    expect(rolePaneKey({ role: "channel", name: "a" })).not.toBe(rolePaneKey({ role: "channel", name: "b" }));
    expect(rolePaneKey({ role: "worker", name: "a" })).not.toBe(rolePaneKey({ role: "job", name: "a" }));
  });
});

describe("hidden role panes", () => {
  beforeEach(() => window.localStorage.removeItem(ROLE_PANES_HIDDEN_STORAGE_KEY));

  it("stays hidden after a close until it is shown again", () => {
    hideRolePane({ role: "supervisor" });
    hideRolePane({ role: "channel", name: "slack:#ops" });
    expect(readHiddenRolePanes()).toEqual(new Set(["supervisor", "channel:slack:#ops"]));
    showRolePane({ role: "supervisor" });
    expect(readHiddenRolePanes()).toEqual(new Set(["channel:slack:#ops"]));
  });

  it("reads a damaged store as nothing hidden", () => {
    window.localStorage.setItem(ROLE_PANES_HIDDEN_STORAGE_KEY, "{not json");
    expect(readHiddenRolePanes().size).toBe(0);
    window.localStorage.setItem(ROLE_PANES_HIDDEN_STORAGE_KEY, JSON.stringify(["supervisor", 3]));
    expect(readHiddenRolePanes()).toEqual(new Set(["supervisor"]));
  });
});

describe("role panes in a worktree that is filed away or deleted", () => {
  it("says nothing without role panes", () => {
    expect(rolePanesKeepWorking([])).toBeNull();
    expect(rolePanesBlockDelete([])).toBeNull();
  });

  it("names every running role pane, so the work is never lost silently", () => {
    expect(rolePanesKeepWorking(["Worker: fix login"])).toContain("Worker: fix login is still working");
    expect(rolePanesKeepWorking(["Worker: a", "Job: b"])).toContain("Worker: a, Job: b are still working");
    expect(rolePanesBlockDelete(["Worker: fix login"])).toContain("Worker: fix login is still working in this worktree");
  });

  it("says it in Korean in a Korean app", () => {
    expect(rolePanesKeepWorking(["Worker: a"], "ko")).toContain("계속 실행됩니다");
    expect(rolePanesBlockDelete(["Worker: a"], "ko")).toContain("작업이 끝난 뒤 삭제하세요");
    expect(rolePaneLabel({ role: "supervisor" }, null, "ko")).toBe("수퍼바이저");
    expect(rolePaneLabel({ role: "worker" }, "Studio", "ko")).toBe("워커 · Studio");
  });
});

describe("readable channel names", () => {
  beforeEach(() => resetRolePaneTitlesForTest());

  it("names a channel pane by the title the hub's session list gives its address", () => {
    expect(rolePaneLabel({ role: "channel", name: "slack:#eng" })).toBe("slack:#eng");
    rememberRolePaneTitles([{ session: "eng", address: "slack:#eng", title: "#eng · Engineering" }]);
    expect(rolePaneLabel({ role: "channel", name: "slack:#eng" })).toBe("#eng · Engineering");
    expect(rolePaneLabel({ role: "supervisor" })).not.toBe("#eng · Engineering");
  });
});
