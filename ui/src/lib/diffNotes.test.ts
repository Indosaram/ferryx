import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  addNote,
  clearNotes,
  deleteNote,
  formatDiffNotes,
  getNotes,
  subscribeNotes,
  updateNoteBody,
  type DiffNote,
} from "./diffNotes";

const WT = "/repo/wt/notes";

function note(overrides: Partial<DiffNote>): DiffNote {
  return { id: "n", filePath: "src/a.ts", side: "new", startLine: 3, endLine: 3, lineText: "+const a = 1;", body: "check", ...overrides };
}

describe("formatDiffNotes", () => {
  it("formats a single new-side line", () => {
    expect(formatDiffNotes([note({ body: "rename this" })])).toBe(
      ["File: src/a.ts", "Line: 3", "Side: new", "Excerpt:", "> +const a = 1;", 'User comment: "rename this"'].join("\n"),
    );
  });

  it("formats a range and separates notes with a blank line", () => {
    const range = note({ startLine: 4, endLine: 6, lineText: " a\n+b\n+c", body: "split these" });
    const old = note({ filePath: "README.md", side: "old", startLine: 2, endLine: 2, lineText: "-old line", body: "keep it" });
    expect(formatDiffNotes([range, old])).toBe(
      [
        "File: src/a.ts",
        "Lines: 4-6",
        "Side: new",
        "Excerpt:",
        ">  a",
        "> +b",
        "> +c",
        'User comment: "split these"',
        "",
        "File: README.md",
        "Line: 2",
        "Side: old",
        "Excerpt:",
        "> -old line",
        'User comment: "keep it"',
      ].join("\n"),
    );
  });

  it("escapes quotes, backslashes and newlines in the body", () => {
    const text = formatDiffNotes([note({ body: 'say "hi"\nthen C:\\tmp\r' })]);
    expect(text.split("\n").at(-1)).toBe('User comment: "say \\"hi\\"\\nthen C:\\\\tmp\\r"');
  });
});

describe("diff notes store", () => {
  beforeEach(() => {
    clearNotes(WT);
    window.sessionStorage.clear();
  });

  afterEach(() => {
    clearNotes(WT);
  });

  it("adds, edits, deletes and clears notes in sessionStorage under ferryx.diffNotes.<path>", () => {
    const listener = vi.fn();
    const unsubscribe = subscribeNotes(WT, listener);
    const first = addNote(WT, { filePath: "a.ts", side: "new", startLine: 1, endLine: 1, lineText: "+x", body: "one" });
    addNote(WT, { filePath: "b.ts", side: "old", startLine: 2, endLine: 3, lineText: "-y\n-z", body: "two" });
    expect(getNotes(WT).map((n) => n.body)).toEqual(["one", "two"]);
    expect(JSON.parse(window.sessionStorage.getItem(`ferryx.diffNotes.${WT}`)!)).toHaveLength(2);
    expect(window.localStorage.getItem(`ferryx.diffNotes.${WT}`)).toBeNull();

    updateNoteBody(WT, first.id, "uno");
    expect(getNotes(WT)[0].body).toBe("uno");
    deleteNote(WT, first.id);
    expect(getNotes(WT).map((n) => n.body)).toEqual(["two"]);
    clearNotes(WT);
    expect(getNotes(WT)).toEqual([]);
    expect(window.sessionStorage.getItem(`ferryx.diffNotes.${WT}`)).toBeNull();
    expect(listener).toHaveBeenCalledTimes(5);
    unsubscribe();
  });
});
