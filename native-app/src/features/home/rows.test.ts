import type { Machine } from "../machines/machine";
import type { Section } from "../worktrees/fleet";
import { parseSessionsPayload, type ProjectNode } from "../worktrees/shared";
import { project, session, type SessionRow, worktree } from "../worktrees/testing";
import { type HomeRow, homeRows } from "./rows";
import { EVERYTHING, parseView } from "./view";

function section(name: string, projects: ProjectNode[], sessions: SessionRow[] = [], more: Partial<Section> = {}): Section {
  const parsed = parseSessionsPayload(name, { completeness: "complete", sessions }, 0);
  if (!parsed.ok) throw new Error(parsed.error);
  return { key: name, machineId: name, name, machine: { name } as Machine, state: "ok", model: { source: "desktop", projects, emptyState: null }, sessions: { ...parsed.inventory, entries: parsed.inventory.entries.map((entry) => ({ ...entry, activityState: STATES.get(entry.sessionId) ?? null })) }, capabilities: [], ...more };
}
const STATES = new Map<string, "working" | "waiting">([["asks", "waiting"], ["busy", "working"]]);
const agent = (id: string, slug: string) => session(id, "app", slug, { agentType: "claude", title: id });
const text = (row: HomeRow): string => {
  switch (row.kind) {
    case "computer":
    case "stale": return `${row.kind} ${row.section.name}`;
    case "project": return `project ${row.name}${row.collapsed ? " closed" : ""}`;
    case "worktree": return row.place.label;
    case "session": return `${row.place.label}: ${row.session.sessionId}`;
    case "more": return `${row.terminals} terminals`;
    case "away": return `${row.count} away`;
    case "empty":
    case "unsynced": return row.kind;
  }
};
const shown = (...args: Parameters<typeof homeRows>) => homeRows(...args).map(text);

describe("the rows of home", () => {
  it("names the computers only where there is more than one", () => {
    const studio = section("studio", [project("app", ["login"])]);
    expect(shown([studio], EVERYTHING)).toEqual(["project app", "main", "login"]);
    expect(shown([studio, section("laptop", [project("site", [])])], EVERYTHING)).toEqual(["computer studio", "project app", "main", "login", "computer laptop", "project site", "main"]);
  });

  it("says when the order is not the desktop app's", () => {
    const own = section("studio", [project("app", ["login"])], [], { model: { source: "inventory", projects: [project("app", ["login"])], emptyState: null } });
    expect(shown([own], EVERYTHING)).toContain("unsynced");
    expect(shown([own], EVERYTHING, { query: "login" })).not.toContain("unsynced");
    expect(shown([section("studio", [project("app", ["login"])])], EVERYTHING)).not.toContain("unsynced");
  });

  it("lists the agents of a worktree by need, and its terminals below them", () => {
    const sessions = [agent("idle", "login"), agent("busy", "login"), agent("asks", "login"), session("shell", "app", "login")];
    expect(shown([section("studio", [project("app", ["login"])], sessions)], EVERYTHING)).toEqual(["project app", "main", "login: asks", "login: busy", "login: idle", "1 terminals"]);
  });

  it("keeps what was put away out of the list, in its own filter and in reach of the search", () => {
    const projects = [project("app", [worktree("app", "old", { lifecycle: "archived" }), worktree("app", "late", { lifecycle: "snoozed" }), "login"])];
    const studio = section("studio", projects);
    expect(shown([studio], EVERYTHING)).toEqual(["project app", "main", "login"]);
    expect(shown([studio], { ...EVERYTHING, show: "putAway" })).toEqual(["project app", "old", "late"]);
    expect(shown([studio], EVERYTHING, { query: "old" })).toEqual(["project app", "old"]);
  });

  it("shows only worktrees that need the person, and leaves out projects without one", () => {
    const studio = section("studio", [project("app", ["login", "search"]), project("site", ["new"])], [agent("asks", "search"), agent("busy", "login")]);
    expect(shown([studio], { ...EVERYTHING, show: "waiting" })).toEqual(["project app", "search: asks"]);
  });

  it("closes a project, and a search opens it", () => {
    const studio = section("studio", [project("app", ["login"])]);
    const view = { ...EVERYTHING, collapsed: ["studio/group-app"] };
    expect(shown([studio], view)).toEqual(["project app closed"]);
    expect(shown([studio], view, { query: "login" })).toEqual(["project app", "login"]);
  });

  it("sorts by name with numbers in their order, and puts pins first in the computer's order", () => {
    const studio = section("studio", [project("app", ["fix-10", "fix-2", worktree("app", "pinned", { lifecycle: "pinned" })])]);
    expect(shown([studio], { ...EVERYTHING, order: "name" })).toEqual(["project app", "fix-2", "fix-10", "main", "pinned"]);
    expect(shown([studio], EVERYTHING)).toEqual(["project app", "pinned", "main", "fix-10", "fix-2"]);
  });

  it("gathers computers that are away at the end, closed, unless one of them was chosen", () => {
    const [studio, attic] = [section("studio", [project("app", [])]), section("attic", [project("old", [])], [], { state: "away" })];
    expect(shown([attic, studio], EVERYTHING)).toEqual(["computer studio", "project app", "main", "1 away"]);
    expect(shown([attic, studio], EVERYTHING, { awayOpen: true })).toEqual(["computer studio", "project app", "main", "1 away", "stale attic", "project old", "main"]);
    expect(shown([attic, studio], { ...EVERYTHING, computer: "attic" })).toEqual(["stale attic", "project old", "main"]);
  });

  it("shows the last lists at once when every computer is away, until the person closes them", () => {
    const attic = section("attic", [project("old", [])], [], { state: "away" });
    expect(shown([attic], EVERYTHING)).toEqual(["1 away", "stale attic", "project old", "main"]);
    expect(shown([attic], EVERYTHING, { awayOpen: false })).toEqual(["1 away"]);
  });

  it("keeps the last list of a computer that stopped to answer", () => {
    expect(shown([section("studio", [project("app", [])], [], { state: "failed" })], EVERYTHING)).toEqual(["stale studio", "project app", "main"]);
    expect(shown([section("studio", [], [], { state: "failed", model: null })], EVERYTHING)).toEqual(["stale studio"]);
  });

  it("builds only the rows of the computer that changed", () => {
    const many = project("app", Array.from({ length: 500 }, (_, index) => `task-${index}`));
    const [studio, laptop] = [section("studio", [many]), section("laptop", [project("site", ["a"])])];
    const before = homeRows([studio, laptop], EVERYTHING);
    const after = homeRows([studio, section("laptop", [project("site", ["a", "b"])])], EVERYTHING);
    expect(before.filter(({ kind }) => kind === "worktree")).toHaveLength(503);
    const of = (rows: readonly HomeRow[]) => rows.filter((row) => row.kind === "worktree" && row.place.section.name === "studio");
    expect(of(after).every((row, index) => row === of(before)[index])).toBe(true);
    expect(new Set(after.map(({ key }) => key)).size).toBe(after.length);
  });
});

describe("the stored view", () => {
  beforeEach(() => void jest.spyOn(console, "warn").mockImplementation(() => undefined));
  afterEach(() => jest.restoreAllMocks());

  it("comes back as it was written", () => {
    const view = { computer: "studio", show: "putAway", order: "name", collapsed: ["studio/a"] } as const;
    expect(parseView(JSON.stringify(view))).toEqual(view);
  });

  it.each([null, "{", "[]", "7", '{"show":"all","order":1,"computer":{},"collapsed":[1]}'])("shows everything for %s", (stored) => {
    expect(parseView(stored)).toEqual(EVERYTHING);
  });
});
