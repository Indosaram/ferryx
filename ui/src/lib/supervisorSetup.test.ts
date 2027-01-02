import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  actionFor,
  adoptAll,
  adoptSummary,
  dismissSetupKind,
  getSetupStatus,
  loadDismissedSetupKinds,
  normalizeSetupStatus,
  parseAdoptAll,
  readiness,
  runSetup,
  SETUP_NEXT_ACTIONS,
  setupChecklist,
  setupErrorText,
  setupFinished,
  setupNeedsAttention,
  setupProjectsFrom,
  type SetupChecklistRowId,
  type SetupNextAction,
  type SetupStatus,
} from "./supervisorSetup";
import { normalizeSnapshot } from "./supervisorModel";
import { SUPERVISOR_SETUP_BANNER_DISMISSED_STORAGE_KEY } from "./storageKeys";

const ipc = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({ isTauri: () => false, invoke: ipc.invoke }));

function wireStatus(nextAction: string, over: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    core: { harness: "codex", available: true, reason: null, fallback: null },
    coreModel: null,
    modelRequired: false,
    signInRequired: false,
    fault: null,
    owner: { supervisorId: "sup-1", ownerPrincipal: "local:me" },
    projects: 2,
    intake: { unifiedOpen: true, legacy: "stopped", origin: "cutover", legacyHistory: true },
    autoCutover: true,
    memoryImport: { enabled: true, sessions: 4, turns: 20, lastAt: "2026-11-01T00:00:00Z" },
    adoptable: 0,
    nextAction,
    ...over,
  };
}

function status(nextAction: SetupNextAction, over: Record<string, unknown> = {}): SetupStatus {
  return normalizeSetupStatus(wireStatus(nextAction, over))!;
}

beforeEach(() => {
  ipc.invoke.mockReset();
  localStorage.clear();
});
afterEach(() => localStorage.clear());

describe("normalizeSetupStatus", () => {
  it("reads the full contract", () => {
    expect(normalizeSetupStatus(wireStatus("none"))).toEqual({
      core: { harness: "codex", available: true, reason: null, fallback: null },
      coreModel: null,
      modelRequired: false,
      signInRequired: false,
      fault: null,
      supervisorHealthy: true,
      owner: { supervisorId: "sup-1", ownerPrincipal: "local:me" },
      projects: 2,
      intake: { unifiedOpen: true, legacy: "stopped", origin: "cutover", legacyHistory: true },
      autoCutover: true,
      memoryImport: { enabled: true, sessions: 4, turns: 20, lastAt: "2026-11-01T00:00:00Z" },
      adoptable: 0,
      nextAction: "none",
    });
  });

  it.each([
    ["absent", undefined],
    ["null", null],
    ["an array", []],
    ["a string", "none"],
    ["no nextAction", { modelRequired: true }],
    ["an unknown nextAction", wireStatus("launch_rockets")],
  ])("is null (unknown) for %s", (_label, raw) => {
    expect(normalizeSetupStatus(raw)).toBeNull();
  });

  it("tolerates malformed fields without throwing", () => {
    const parsed = normalizeSetupStatus({
      nextAction: "fix_core",
      fault: { code: 7 },
      owner: { supervisorId: "" },
      projects: -4,
      adoptable: "9",
      memoryImport: null,
      intake: "open",
    })!;
    expect(parsed.core).toEqual({ harness: null, available: false, reason: null, fallback: null });
    expect(parsed.fault).toEqual({ code: "", message: "" });
    // An older daemon that does not report it reads as healthy: unknown never nags.
    expect(parsed.supervisorHealthy).toBe(true);
    expect(normalizeSetupStatus({ ...wireStatus("none"), supervisorHealthy: false })!.supervisorHealthy).toBe(false);
    expect(parsed.owner).toBeNull();
    expect(parsed.projects).toBe(0);
    expect(parsed.adoptable).toBe(0);
    expect(parsed.memoryImport).toEqual({ enabled: false, sessions: 0, turns: 0, lastAt: null });
    expect(parsed.intake).toEqual({ unifiedOpen: false, legacy: "", origin: "", legacyHistory: false });
  });

  it("rides the supervisor snapshot and stays absent for an older daemon", () => {
    const base = { hub: { available: true, running: true } };
    expect(normalizeSnapshot({ ...base, setup: wireStatus("create_owner") }).setup?.nextAction).toBe("create_owner");
    expect(normalizeSnapshot(base).setup).toBeUndefined();
    expect(normalizeSnapshot({ ...base, setup: { bogus: true } }).setup).toBeUndefined();
  });
});

describe("readiness and actionFor", () => {
  const table: Array<[SetupNextAction, string, string, "run_setup" | "adopt" | null]> = [
    ["unsupported_platform", "blocked", "The supervisor can't run on this computer", null],
    ["wait_core", "working", "Starting the supervisor core", null],
    ["sign_in", "needs_setup", "Sign in to codex", null],
    ["fix_core", "blocked", "The supervisor core can't run", null],
    ["choose_model", "needs_setup", "Choose a model for codex", null],
    ["create_owner", "needs_setup", "Finish supervisor setup", "run_setup"],
    ["map_projects", "needs_setup", "Finish supervisor setup", "run_setup"],
    ["cutover", "needs_setup", "Finish supervisor setup", "run_setup"],
    ["import_memory", "working", "Learning from your recent sessions", null],
    ["adopt", "needs_setup", "3 earlier jobs can be handed to the supervisor", "adopt"],
    ["none", "ready", "Supervisor is running on its own", null],
  ];

  it("covers every nextAction", () => {
    expect(table.map(([kind]) => kind)).toEqual([...SETUP_NEXT_ACTIONS]);
  });

  it.each(table)("%s reads %s with label %s and primary %s", (kind, state, label, primary) => {
    const current = status(kind, { adoptable: 3 });
    expect(readiness(current)).toBe(state);
    const action = actionFor(current);
    expect(action).toMatchObject({ kind, label, primary });
    expect(action.description.length).toBeGreaterThan(0);
  });

  it("does not declare the supervisor macOS-or-Linux-only on legacy unsupported_platform status", () => {
    const action = actionFor(status("unsupported_platform"));
    expect(action.description).not.toMatch(/macOS or Linux/i);
    expect(action.description).toContain("Update Ferryx");
  });

  it("is unknown without a status and never asks", () => {
    expect(readiness(null)).toBe("unknown");
    expect(setupNeedsAttention(null)).toBe(false);
    expect(setupFinished(null)).toBe(false);
  });

  it("needs attention only for needs_setup and blocked", () => {
    const asks = SETUP_NEXT_ACTIONS.filter((kind) => setupNeedsAttention(status(kind)));
    expect(asks).toEqual(["unsupported_platform", "sign_in", "fix_core", "choose_model", "create_owner", "map_projects", "cutover", "adopt"]);
  });

  it("counts setup finished once the supervisor runs on its own, adoption offers included", () => {
    expect(SETUP_NEXT_ACTIONS.filter((kind) => setupFinished(status(kind)))).toEqual(["adopt", "none"]);
  });

  it("names one earlier job in the singular", () => {
    expect(actionFor(status("adopt", { adoptable: 1 })).label).toBe("1 earlier job can be handed to the supervisor");
  });

  // The hub answers "none" after a rollback; an older daemon still says "cutover". Neither may nag.
  it.each<SetupNextAction>(["none", "cutover"])("treats a rollback with nextAction %s as ready and offers nothing", (kind) => {
    const current = status(kind, { intake: { unifiedOpen: false, legacy: "open", origin: "rollback", legacyHistory: true } });
    expect(readiness(current)).toBe("ready");
    expect(setupNeedsAttention(current)).toBe(false);
    expect(setupFinished(current)).toBe(true);
    const action = actionFor(current);
    expect(action.primary).toBeNull();
    expect(action.label).toBe("Supervisor is rolled back");
    expect(action.description).toContain("ferryx hub cutover");
  });

  it("explains a core that cannot run in plain language without leaking raw reason or fault code", () => {
    const description = actionFor(
      status("fix_core", {
        core: { harness: "codex", available: false, reason: "binary not found" },
        fault: { code: "GOAL_LAUNCH_FAILED", message: "1 goal(s) failed to launch." },
      }),
    ).description;
    expect(description).toBe("Nothing is decided automatically until it is fixed. Something went wrong. Try again.");
    expect(description).not.toContain("binary not found");
    expect(description).not.toContain("GOAL_LAUNCH_FAILED");
  });

  it("turns setup errors into plain sentences without leaking raw codes", () => {
    const forbidden = setupErrorText({ code: "FORBIDDEN", message: "view device" });
    expect(forbidden).toBe(
      "Couldn't update supervisor setup. This account can't open that. Check you're signed in with the right account.",
    );
    expect(forbidden).not.toContain("FORBIDDEN");
    expect(forbidden).not.toContain("view device");

    const unknown = setupErrorText({ code: "GOAL_LAUNCH_FAILED", message: "internal failure" });
    expect(unknown).toBe("Couldn't update supervisor setup. Something went wrong. Try again.");
    expect(unknown).not.toContain("GOAL_LAUNCH_FAILED");
    expect(unknown).not.toContain("internal failure");
  });

  it.each<SetupNextAction>(["none", "adopt", "cutover"])("blocks nextAction %s while the core's recorded calls are failing", (kind) => {
    const current = status(kind, {
      supervisorHealthy: false,
      fault: { code: "MHC_PROVIDER", message: "4 of the last 6 supervisor core calls failed (MHC_PROVIDER)" },
    });
    expect(readiness(current)).toBe("blocked");
    expect(setupNeedsAttention(current)).toBe(true);
    expect(setupFinished(current)).toBe(false);
    const action = actionFor(current);
    expect(action.label).toBe("The supervisor is failing");
    expect(action.description).toBe("Nothing is decided automatically until it is fixed. Something went wrong. Try again.");
    expect(action.description).not.toContain("MHC_PROVIDER");
    expect(action.primary).toBeNull();
    expect(row(current, "core")).toMatchObject({ state: "blocked", detail: "Failing" });
    expect(row(current, "core")?.detail).not.toContain("MHC_PROVIDER");
  });

  it("leaves a healthy core's setup order alone", () => {
    expect(readiness(status("adopt", { supervisorHealthy: true }))).toBe("needs_setup");
    expect(actionFor(status("adopt", { supervisorHealthy: true })).kind).toBe("adopt");
    expect(row(status("adopt", { supervisorHealthy: true }), "core")).toMatchObject({ state: "done", detail: "codex" });
  });
});

// Checklist cases build on a bare status: nothing done, no import chosen.
function bare(nextAction: SetupNextAction, over: Record<string, unknown> = {}): SetupStatus {
  return normalizeSetupStatus({
    nextAction,
    core: { harness: "codex", available: true, reason: null, fallback: null },
    owner: null,
    projects: 0,
    intake: { unifiedOpen: false, legacy: "open", origin: "upgrade", legacyHistory: true },
    autoCutover: false,
    memoryImport: { enabled: false },
    adoptable: 0,
    ...over,
  })!;
}

function row(status: SetupStatus, id: SetupChecklistRowId) {
  return setupChecklist(status).find((item) => item.id === id);
}

describe("setupChecklist", () => {
  it("lists the stages in order and hides memory when import was not chosen", () => {
    expect(setupChecklist(bare("create_owner")).map((item) => item.id)).toEqual([
      "core",
      "model",
      "owner",
      "projects",
      "cutover",
      "earlier_jobs",
    ]);
    expect(setupChecklist(bare("none", { memoryImport: { enabled: true } })).map((item) => item.id)).toContain("memory");
  });

  it.each<[string, Record<string, unknown>, SetupNextAction, string, string]>([
    ["ready", {}, "none", "done", "codex"],
    ["starting", { core: { available: false } }, "wait_core", "active", "Starting"],
    ["unsupported", { core: { available: false } }, "unsupported_platform", "blocked", "No supervisor core can run on this computer"],
    ["signed out", { core: { harness: "codex", available: false }, signInRequired: true }, "sign_in", "blocked", "Sign in to codex"],
    [
      "down with a fallback",
      { core: { harness: "codex", available: false, reason: "binary not found", fallback: "pi" } },
      "fix_core",
      "blocked",
      "Not available; pi answers meanwhile",
    ],
  ])("core: %s", (_label, over, next, state, detail) => {
    expect(row(bare(next, over), "core")).toMatchObject({ state, detail });
  });

  it("model: asks for a choice only when the harness refused without one", () => {
    expect(row(bare("choose_model", { modelRequired: true }), "model")).toMatchObject({ state: "blocked", detail: "Choose a model" });
    expect(row(bare("none", { coreModel: "a/b" }), "model")).toMatchObject({ state: "done", detail: "a/b" });
    expect(row(bare("none"), "model")).toMatchObject({ state: "done", detail: "The harness's default" });
  });

  it("owner: pending without one, done with the principal", () => {
    expect(row(bare("create_owner"), "owner")).toMatchObject({ state: "pending", detail: "Not set yet" });
    expect(row(bare("none", { owner: { supervisorId: "sup-1", ownerPrincipal: "slack:T1:U1" } }), "owner")).toMatchObject({
      state: "done",
      detail: "slack:T1:U1",
    });
    expect(row(bare("none", { owner: { supervisorId: "sup-1" } }), "owner")).toMatchObject({ state: "done", detail: "sup-1" });
  });

  it("projects: pending without any, done with the count", () => {
    expect(row(bare("map_projects"), "projects")).toMatchObject({ state: "pending", detail: "None connected yet" });
    expect(row(bare("none", { projects: 1 }), "projects")).toMatchObject({ state: "done", detail: "1 project" });
    expect(row(bare("none", { projects: 3 }), "projects")).toMatchObject({ state: "done", detail: "3 projects" });
  });

  it.each<[string, Record<string, unknown>, string, string]>([
    ["cut over after upgrade", { unifiedOpen: true, legacy: "stopped", origin: "cutover", legacyHistory: true }, "done", "Done"],
    ["fresh install taking requests", { unifiedOpen: true, legacy: "idle", origin: "fresh", legacyHistory: false }, "done", "Taking requests"],
    ["upgrade with the earlier runner still on", { unifiedOpen: true, legacy: "open", origin: "upgrade", legacyHistory: true }, "pending", "The earlier job runner is still on"],
    ["not yet", { unifiedOpen: false, legacy: "open", origin: "upgrade", legacyHistory: true }, "pending", "Not yet"],
    ["rolled back", { unifiedOpen: false, legacy: "open", origin: "rollback", legacyHistory: true }, "pending", "Rolled back; it will not cut over on its own"],
  ])("cutover: %s", (_label, intake, state, detail) => {
    expect(row(bare("cutover", { intake }), "cutover")).toMatchObject({ state, detail });
  });

  it("cutover: waits for the core when it cuts over automatically", () => {
    expect(row(bare("wait_core", { autoCutover: true }), "cutover")).toMatchObject({ state: "pending", detail: "waiting for the core" });
  });

  it.each<[string, Record<string, unknown>, SetupNextAction, string, string]>([
    ["imported", { enabled: true, sessions: 42, turns: 318, lastAt: "2026-11-01T09:00:00Z" }, "none", "done", "42 sessions, 318 notes"],
    ["imported one", { enabled: true, sessions: 1, turns: 1, lastAt: "2026-11-01T09:00:00Z" }, "none", "done", "1 session, 1 note"],
    ["importing now", { enabled: true }, "import_memory", "active", "Reading what you typed"],
    ["not yet", { enabled: true }, "cutover", "pending", "Not yet"],
  ])("memory: %s", (_label, memoryImport, next, state, detail) => {
    expect(row(bare(next, { memoryImport }), "memory")).toMatchObject({ state, detail });
  });

  it("earlier jobs: pending with a count, done with none", () => {
    expect(row(bare("adopt", { adoptable: 3 }), "earlier_jobs")).toMatchObject({ state: "pending", detail: "3 can be handed over" });
    expect(row(bare("none"), "earlier_jobs")).toMatchObject({ state: "done", detail: "None waiting" });
  });

  it("has at most one active row: the stage in progress", () => {
    for (const next of SETUP_NEXT_ACTIONS) {
      const status = bare(next, { memoryImport: { enabled: true } });
      expect(setupChecklist(status).filter((item) => item.state === "active").length).toBeLessThanOrEqual(1);
    }
  });

  it("is all done after an upgrade that cut over, imported and has nothing to adopt", () => {
    const done = bare("none", {
      owner: { supervisorId: "sup-1", ownerPrincipal: "local:me" },
      projects: 2,
      intake: { unifiedOpen: true, legacy: "stopped", origin: "cutover", legacyHistory: true },
      autoCutover: true,
      memoryImport: { enabled: true, sessions: 4, turns: 20, lastAt: "2026-11-01T00:00:00Z" },
    });
    expect(setupChecklist(done).every((item) => item.state === "done")).toBe(true);
  });
});

describe("setupProjectsFrom", () => {
  it("keeps local projects once per path, named by folder", () => {
    expect(
      setupProjectsFrom([
        { repoRoot: "/code/ferryx" },
        { repoRoot: "/code/ferryx", target: { kind: "local" } },
        { repoRoot: "C:\\code\\mhc\\", target: { kind: "local" } },
        { repoRoot: "/remote/x", target: { kind: "ssh" } },
      ]),
    ).toEqual([
      { name: "ferryx", path: "/code/ferryx" },
      { name: "mhc", path: "C:\\code\\mhc\\" },
    ]);
  });
});

describe("adopt-all parsing", () => {
  it("parses adopted and refused lanes and summarises them", () => {
    const result = parseAdoptAll({ adopted: ["a", "b"], refused: [{ lane: "c", code: "LEGACY_GOAL_OFF", message: "off" }, { nope: 1 }] });
    expect(result).toEqual({ kind: "ok", adopted: ["a", "b"], refused: [{ lane: "c", code: "LEGACY_GOAL_OFF", message: "off" }] });
    const summary = adoptSummary(result as Extract<typeof result, { kind: "ok" }>);
    expect(summary).toBe("Handed 2 jobs to the supervisor. 1 could not be handed over.");
    expect(summary).not.toContain("LEGACY_GOAL_OFF");
  });

  it("rejects an answer without an adopted list", () => {
    expect(parseAdoptAll({ refused: [] })).toMatchObject({ kind: "error", code: "INVALID_RESPONSE" });
  });
});

describe("desktop IPC wrappers", () => {
  it("runs setup with the options and refetches the snapshot", async () => {
    ipc.invoke.mockImplementation(async (command: string) =>
      command === "cmd_supervisor_setup_run" ? wireStatus("wait_core") : { hub: { available: true, running: true }, setup: wireStatus("wait_core") },
    );
    const result = await runSetup({ importMemory: false, projects: [{ name: "ferryx", path: "/code/ferryx" }] });
    expect(result).toMatchObject({ kind: "ok", status: { nextAction: "wait_core" } });
    expect(ipc.invoke.mock.calls).toEqual([
      ["cmd_supervisor_setup_run", { importMemory: false, projects: [{ name: "ferryx", path: "/code/ferryx" }] }],
      ["cmd_supervisor_snapshot"],
    ]);
  });

  it("keeps a structured IPC refusal's code", async () => {
    ipc.invoke.mockImplementation(async (command: string) => {
      if (command === "cmd_supervisor_setup_status") throw { code: "UNKNOWN_COMMAND", message: "no such command", details: null };
      return {};
    });
    await expect(getSetupStatus()).resolves.toEqual({ kind: "error", code: "UNKNOWN_COMMAND", message: "no such command" });
  });

  it("maps an unparseable status to INVALID_RESPONSE", async () => {
    ipc.invoke.mockResolvedValue({ modelRequired: true });
    await expect(getSetupStatus()).resolves.toMatchObject({ kind: "error", code: "INVALID_RESPONSE" });
  });

  it("adopts all and refetches", async () => {
    ipc.invoke.mockImplementation(async (command: string) => (command === "cmd_supervisor_adopt_all" ? { adopted: ["x"], refused: [] } : {}));
    await expect(adoptAll()).resolves.toEqual({ kind: "ok", adopted: ["x"], refused: [] });
    expect(ipc.invoke.mock.calls.map(([command]) => command)).toEqual(["cmd_supervisor_adopt_all", "cmd_supervisor_snapshot"]);
  });
});

describe("banner dismissal storage", () => {
  it("remembers dismissed kinds once each under the ferryx key", () => {
    dismissSetupKind("create_owner");
    dismissSetupKind("create_owner");
    dismissSetupKind("adopt");
    expect(loadDismissedSetupKinds()).toEqual(["create_owner", "adopt"]);
    expect(SUPERVISOR_SETUP_BANNER_DISMISSED_STORAGE_KEY.startsWith("ferryx.")).toBe(true);
  });

  it("ignores malformed stored values", () => {
    localStorage.setItem(SUPERVISOR_SETUP_BANNER_DISMISSED_STORAGE_KEY, "{not json");
    expect(loadDismissedSetupKinds()).toEqual([]);
    localStorage.setItem(SUPERVISOR_SETUP_BANNER_DISMISSED_STORAGE_KEY, JSON.stringify(["adopt", "bogus", 4]));
    expect(loadDismissedSetupKinds()).toEqual(["adopt"]);
  });
});
