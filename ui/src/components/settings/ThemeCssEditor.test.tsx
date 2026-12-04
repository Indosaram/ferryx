import { useState } from "react";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { parseT3ThemeFile, THEME_CSS_MAX_LENGTH } from "../../lib/themePalettes";
import { ThemeCssEditor } from "./ThemeCssEditor";

afterEach(cleanup);

function mount(initial = "") {
  const change = vi.fn();
  function Editor() {
    const [value, setValue] = useState(initial);
    return <ThemeCssEditor value={value} onChange={(next) => { change(next); setValue(next); }} />;
  }
  render(<Editor />);
  return { editor: screen.getByRole("textbox", { name: "Theme custom CSS" }) as HTMLTextAreaElement, change };
}

describe("ThemeCssEditor", () => {
  it("indents at the caret and unindents with Shift+Tab", () => {
    const { editor, change } = mount("a {}");
    editor.focus();
    editor.setSelectionRange(0, 0);
    expect(fireEvent.keyDown(editor, { key: "Tab" })).toBe(false);
    expect(editor.value).toBe("  a {}");
    expect(editor.selectionStart).toBe(2);
    expect(fireEvent.keyDown(editor, { key: "Tab", shiftKey: true })).toBe(false);
    expect(editor.value).toBe("a {}");
    expect(change).toHaveBeenLastCalledWith("a {}");
  });

  it("indents and unindents all selected lines without consuming the trailing newline", () => {
    const { editor } = mount("a\nb\nc");
    editor.focus();
    editor.setSelectionRange(0, 4);
    fireEvent.keyDown(editor, { key: "Tab" });
    expect(editor.value).toBe("  a\n  b\nc");
    fireEvent.keyDown(editor, { key: "Tab", shiftKey: true });
    expect(editor.value).toBe("a\nb\nc");
  });

  it("releases Tab to native focus navigation after Escape and re-arms on focus", () => {
    const { editor, change } = mount();
    editor.focus();
    expect(fireEvent.keyDown(editor, { key: "Escape" })).toBe(false);
    expect(fireEvent.keyDown(editor, { key: "Tab" })).toBe(true);
    expect(change).not.toHaveBeenCalled();
    fireEvent.blur(editor);
    fireEvent.focus(editor);
    expect(fireEvent.keyDown(editor, { key: "Tab" })).toBe(false);
    expect(change).toHaveBeenLastCalledWith("  ");
  });

  it("accepts exactly 100,000 UTF-16 units and flags overflow rejected by ThemeFile validation", () => {
    const boundary = "😀".repeat(50_000);
    expect(boundary.length).toBe(THEME_CSS_MAX_LENGTH);
    const { editor } = mount(boundary);
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    const theme = { version: 1, id: "boundary", name: "Boundary", appearance: "dark", colors: { canvas: "#121212" } };
    expect(parseT3ThemeFile({ ...theme, css: boundary }).ok).toBe(true);
    fireEvent.change(editor, { target: { value: boundary + "x" } });
    expect(screen.getByRole("alert")).toBeVisible();
    const rejected = parseT3ThemeFile({ ...theme, css: editor.value });
    expect(rejected.ok).toBe(false);
    if (!rejected.ok) expect(rejected.errors.map((error) => error.path)).toContain("css");
    fireEvent.change(editor, { target: { value: boundary } });
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it.each(['@import "https://evil.test/a.css";', 'x { background: url("https://evil.test/a.png"); }', 'x { background: image-set("https://evil.test/a.png" 1x); }'])("warns about fetching CSS without warning for local data", (value) => {
    const { editor } = mount(value);
    expect(screen.getByRole("alert")).toBeVisible();
    fireEvent.change(editor, { target: { value: 'x { background: url("data:image/svg+xml,%3Csvg/%3E"); }' } });
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });
});
