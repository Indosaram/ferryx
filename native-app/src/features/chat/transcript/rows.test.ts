import type { Entry } from "./entries";
import { documentLink } from "./links";
import { highlight } from "./markdown/highlight";
import { sectionsOf } from "./markdown/parse";
import { splitMarkdown } from "./markdown/split";
import { writeTable } from "./markdown/table";
import { createRowMaker, isRunning, type RowOptions } from "./rows";
import { createRowStore } from "./rowStore";
import { segmentsOf } from "./search/requests";
import { announcementsOf } from "./useAnnouncer";
import { createVisit } from "./visit";

const user = (id: string, text = id): Entry => ({ id, role: "user", parts: [{ kind: "text", text }], startedAt: "2027-01-01T10:00:00Z" });
const agent = (id: string, parts: Entry["parts"], more: Partial<Entry> = {}): Entry => ({ id, role: "assistant", parts, startedAt: "2027-01-01T10:00:01Z", endedAt: "2027-01-01T10:00:31Z", ...more });
const call = (name: string, more: object = {}) => ({ kind: "tool", name, summary: "", input: "", output: "", status: "completed", ...more }) as Entry["parts"][number];
const OPTIONS: RowOptions = { visibility: "all", unfolded: new Set(), finding: false, running: false, waiting: false, unread: null };
const kinds = (entries: readonly Entry[], options: Partial<RowOptions> = {}) => createRowMaker()(entries, { ...OPTIONS, ...options }).map(({ kind }) => kind);

it("keeps the rows of a turn that did not change", () => {
  const make = createRowMaker();
  const first = agent("a1", [{ kind: "text", text: "one" }]);
  const before = make([user("u1"), first, user("u2")], OPTIONS);
  const after = make([user("u1"), first, user("u2"), agent("a2", [{ kind: "text", text: "two" }])], OPTIONS);
  expect(after.slice(1, 3)).toEqual(before.slice(1, 3));
  expect(after[1]).toBe(before[1]);
});

it("the list hears only of rows that come and go, a row of its own words", () => {
  const store = createRowStore();
  const make = createRowMaker();
  const at = (text: string) => make([agent("a1", [{ kind: "text", text }])], { ...OPTIONS, running: true });
  store.set(at("one"));
  const [list, row] = [jest.fn(), jest.fn()];
  const stop = store.subscribeKeys(list);
  store.subscribeRow(store.keys()[0]!, row);
  store.set(at("one two"));
  expect([list.mock.calls.length, row.mock.calls.length]).toEqual([0, 1]);
  store.set([]);
  expect(list).toHaveBeenCalledTimes(1);
  stop();
});

it("each mode of tool calls leaves errors and the last answer", () => {
  const turns = [
    user("u1"),
    agent("a1", [{ kind: "text", text: "let me look" }, call("read"), call("bash", { status: "failed" })]),
    agent("a2", [{ kind: "thinking", text: "hm" }, call("read"), { kind: "text", text: "the answer" }]),
  ];
  const shown = (visibility: RowOptions["visibility"]) => createRowMaker()(turns, { ...OPTIONS, visibility, unfolded: new Set(["a1", "a2"]) });
  const steps = (visibility: RowOptions["visibility"]) => shown(visibility).flatMap((row) => (row.kind === "work" ? row.steps.map((step) => (step.kind === "tool" ? step.part.name : "")) : []));
  expect(steps("all")).toEqual(["read", "bash", "read"]);
  expect(steps("hide-successful")).toEqual(["bash"]);
  expect(steps("hide-all")).toEqual(["bash"]);
  const zen = shown("zen").flatMap((row) => (row.kind === "prose" ? [row.text] : row.kind === "thinking" ? ["thought"] : []));
  expect(zen).toEqual(["the answer"]);
  expect(shown("hide-all").some(({ kind }) => kind === "thinking")).toBe(true);
});

it("finding shows what is folded or hidden", () => {
  const turns = [user("u1"), agent("a1", [call("read"), { kind: "text", text: "done" }])];
  expect(kinds(turns, { visibility: "hide-all" })).not.toContain("work");
  expect(kinds(turns, { visibility: "hide-all", finding: true })).toContain("work");
});

it("a session works while it says so, or while its newest call has no result", () => {
  const open = [agent("a1", [call("bash", { status: "running" })], { endedAt: null })];
  expect(isRunning(open, null)).toBe(true);
  expect(isRunning(open, "done")).toBe(false);
  expect(isRunning([user("u1")], "waiting")).toBe(true);
  expect(isRunning([user("u1")], null)).toBe(false);
});

it("only the last piece of a growing text changes, and no piece ends inside of a block", () => {
  const paragraph = "word ".repeat(150);
  const text = [paragraph, paragraph, "- one\n\n- two", "```ts\n" + "const a = 1;\n\n".repeat(120) + "```", paragraph, "$$\na\n\nb\n$$", paragraph].join("\n\n");
  const before = splitMarkdown(text);
  const after = splitMarkdown(`${text} and more`);
  expect(before.length).toBeGreaterThan(3);
  expect(after.slice(0, before.length - 1)).toEqual(before.slice(0, -1));
  for (const piece of before) expect((piece.match(/```/g) ?? []).length % 2).toBe(0);
  for (const piece of before) expect((piece.match(/\$\$/g) ?? []).length % 2).toBe(0);
  expect(before.join("\n")).toBe(text);
  expect(splitMarkdown(`${text}\n\n[a]: https://a.test`)).toHaveLength(1);
});

it("formulas go to their page only when they are drawn", () => {
  const text = "plain\n\nso $a^2$ is\n\n$$\nb\n$$\n\nend";
  expect(sectionsOf(text, true).map((section) => (section.kind === "math" ? section.text : section.node.type))).toEqual(["paragraph", "so $a^2$ is\n\n$$\nb\n$$", "paragraph"]);
  expect(sectionsOf(text, false).every(({ kind }) => kind === "node")).toBe(true);
});

it("a table is written for other apps", () => {
  const [section] = sectionsOf('| a | b |\n| --- | --- |\n| x, "y" | **1** |\n| <i> |', false);
  const table = (section as unknown as { node: never }).node;
  expect(writeTable(table, "csv")).toBe('a,b\n"x, ""y""",1\n<i>,');
  expect(writeTable(table, "markdown")).toBe('| a | b |\n| --- | --- |\n| x, "y" | 1 |\n| <i> |  |');
  expect(writeTable(table, "html")).toContain("<td>&lt;i&gt;</td>");
});

it("code is colored by its language and never changed", () => {
  const code = "const a = 'b'; // c";
  const tokens = highlight(code, "ts");
  expect(tokens.map(({ text }) => text).join("")).toBe(code);
  expect(tokens.find(({ text }) => text === "const")?.color).toBe("link");
  expect(highlight(code, "nonsense")).toEqual([{ text: code, color: null }]);
});

it.each([
  ["src/a.ts:12:5", "src/a.ts#L12"], ["/code/b.rs:3", "/code/b.rs#L3"], ["a.ts:7", "a.ts#L7"], ["src/a.ts", "src/a.ts"],
  ["https://a.test:8080/x", "https://a.test:8080/x"], ["localhost:3000", "localhost:3000"], ["127.0.0.1:80", "127.0.0.1:80"],
])("the link %s is read as %s", (href, read) => expect(documentLink(href)).toBe(read));

it("the divider stands before the first message that was not seen, until the person writes", () => {
  const visit = createVisit("u1");
  expect(visit.look([user("u1"), user("u2"), user("u3")], true)).toEqual({ seen: "u3", unread: "u2" });
  expect(visit.look([user("u1"), user("u2"), user("u3"), user("u4")], true)).toEqual({ seen: "u4", unread: "u2" });
  visit.answered();
  expect(visit.look([user("u4")], true).unread).toBeNull();
  expect(visit.look([user("u4"), user("u5")], false)).toEqual({ seen: "u4", unread: "u5" });
  expect(createVisit(null).look([user("u1")], true)).toEqual({ seen: "u1", unread: null });
});

it("matches are counted in bytes", () => {
  expect(segmentsOf("한글 fix", [[7, 10]])).toEqual([{ text: "한글 ", match: false }, { text: "fix", match: true }]);
  expect(segmentsOf("abc", [[2, 9], "x"])).toEqual([{ text: "abc", match: false }]);
});

describe("what is read aloud", () => {
  const idle = { activity: null, entry: null, parts: 0 };
  const turn = agent("a1", [{ kind: "text", text: "I look" }, { kind: "thinking", text: "secret" }, call("read"), { kind: "text", text: "final" }]);
  const aloud = (level: "status-only" | "status-and-messages" | "everything") => announcementsOf(idle, [turn], "tool", level).say;
  it("follows the level, and is never a thought or the answer", () => {
    expect(aloud("status-only")).toEqual(["The agent is working."]);
    expect(aloud("status-and-messages")).toEqual(["The agent is working.", "The agent says: I look"]);
    expect(aloud("everything")).toHaveLength(3);
    expect(aloud("everything").join()).not.toMatch(/secret|final/);
  });
  it("is said once", () => {
    const { heard } = announcementsOf(idle, [turn], "tool", "everything");
    expect(announcementsOf(heard, [turn], "tool", "everything").say).toEqual([]);
    expect(announcementsOf(heard, [turn], "waiting", "everything").say).toEqual(["The agent needs your answer."]);
    expect(announcementsOf(heard, [turn], null, "everything").say).toEqual(["Done."]);
  });
});

it("a plan is shown however few calls are", () => {
  const plan = agent("a1", [call("ExitPlanMode", { input: '{"plan":"# Do it"}' }), { kind: "text", text: "done" }]);
  for (const visibility of ["hide-successful", "zen"] as const) expect(kinds([plan], { visibility })).toContain("plan");
});

it("a text that still grows is read and not kept", () => {
  expect((sectionsOf("still gro", false, false)[0] as { node: object }).node).not.toBe((sectionsOf("still gro", false, false)[0] as { node: object }).node);
  expect((sectionsOf("whole", false)[0] as { node: object }).node).toBe((sectionsOf("whole", false)[0] as { node: object }).node);
});
