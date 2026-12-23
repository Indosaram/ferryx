import "@testing-library/jest-dom/vitest";
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { MobileChatMessage } from "../MobileChatMessage";
import { isExternalLinkHref, parseFileLinkHref } from "./markdownLinks";

afterEach(cleanup);

describe("markdown file links", () => {
  it("parses path, :line, and #L line forms, and rejects external URLs", () => {
    expect(parseFileLinkHref("src/app.ts")).toEqual({ path: "src/app.ts", line: undefined });
    expect(parseFileLinkHref("src/app.ts:42")).toEqual({ path: "src/app.ts", line: 42 });
    expect(parseFileLinkHref("src/app.ts#L7")).toEqual({ path: "src/app.ts", line: 7 });
    expect(parseFileLinkHref("https://example.com")).toBeNull();
    expect(parseFileLinkHref("")).toBeNull();
    expect(isExternalLinkHref("https://example.com")).toBe(true);
    expect(isExternalLinkHref("mailto:a@b.c")).toBe(true);
    expect(isExternalLinkHref("src/app.ts")).toBe(false);
  });

  it("does not read an in-page anchor, a query, or a protocol-relative URL as a file", () => {
    expect(parseFileLinkHref("#the-section")).toBeNull();
    expect(parseFileLinkHref("?q=1")).toBeNull();
    expect(parseFileLinkHref("//host/x")).toBeNull();
  });

  it("renders a local file link as a button that calls onOpenFile, never an anchor", () => {
    const onOpenFile = vi.fn();
    render(
      <MobileChatMessage
        id="m"
        role="assistant"
        content="See [the parser](src/app.ts:42) for details."
        onOpenFile={onOpenFile}
      />,
    );
    const link = screen.getByTestId("markdown-file-link");
    expect(link.tagName).toBe("BUTTON");
    expect(link).toHaveAttribute("data-path", "src/app.ts");
    expect(link).toHaveAttribute("data-line", "42");
    fireEvent.click(link);
    expect(onOpenFile).toHaveBeenCalledWith("src/app.ts", 42);
    expect(screen.queryByText("the parser", { selector: "a" })).not.toBeInTheDocument();
  });

  it("routes an external link through onOpenExternal instead of the browser default", () => {
    const onOpenExternal = vi.fn();
    render(
      <MobileChatMessage
        id="m"
        role="assistant"
        content="[docs](https://example.com/guide)"
        onOpenExternal={onOpenExternal}
      />,
    );
    const link = screen.getByTestId("markdown-external-link");
    fireEvent.click(link, { preventDefault: () => {} });
    expect(onOpenExternal).toHaveBeenCalledWith("https://example.com/guide");
  });

  it("parses :line:col, #L ranges, file:// URLs, percent-encoded spaces, and rejects dangerous schemes", () => {
    expect(parseFileLinkHref("src/app.ts:42:7")).toEqual({ path: "src/app.ts", line: 42 });
    expect(parseFileLinkHref("src/app.ts#L42-L55")).toEqual({ path: "src/app.ts", line: 42 });
    expect(parseFileLinkHref("src/app.ts#L42C5-L55C10")).toEqual({ path: "src/app.ts", line: 42 });
    expect(parseFileLinkHref("src/app.ts#l9")).toEqual({ path: "src/app.ts", line: 9 });
    expect(parseFileLinkHref("README.md:42")).toEqual({ path: "README.md", line: 42 });
    expect(parseFileLinkHref("Dockerfile:10")).toEqual({ path: "Dockerfile", line: 10 });
    expect(parseFileLinkHref(".zshrc:5")).toEqual({ path: ".zshrc", line: 5 });
    expect(parseFileLinkHref(".env:12")).toEqual({ path: ".env", line: 12 });
    expect(parseFileLinkHref(".gitignore:5")).toEqual({ path: ".gitignore", line: 5 });
    expect(parseFileLinkHref(".dockerignore:3")).toEqual({ path: ".dockerignore", line: 3 });
    expect(parseFileLinkHref(".editorconfig:8")).toEqual({ path: ".editorconfig", line: 8 });
    expect(parseFileLinkHref("C:\\repo\\src\\app.ts:42:3")).toEqual({ path: "C:\\repo\\src\\app.ts", line: 42 });
    expect(parseFileLinkHref("file:///Users/me/repo/src/app.ts#L42")).toEqual({ path: "/Users/me/repo/src/app.ts", line: 42 });
    expect(parseFileLinkHref("file://localhost/Users/me/repo/a.ts")).toEqual({ path: "/Users/me/repo/a.ts", line: undefined });
    expect(parseFileLinkHref("file:///C:/repo/a.ts:12")).toEqual({ path: "C:/repo/a.ts", line: 12 });
    expect(parseFileLinkHref("file:///C%3A/repo/a.ts#L12")).toEqual({ path: "C:/repo/a.ts", line: 12 });
    expect(parseFileLinkHref("file:///C%3A/repo/a.ts:12")).toEqual({ path: "C:/repo/a.ts", line: 12 });
    expect(parseFileLinkHref("docs/my%20file.md:10")).toEqual({ path: "docs/my file.md", line: 10 });
    expect(parseFileLinkHref("src/app.ts:99999999999")).toEqual({ path: "src/app.ts", line: undefined });

    for (const rejected of [
      "file://evil.example/share/a.ts",
      "file:////evil.example/share/a.ts",
      "file:///\\\\evil.example\\share\\a.ts",
      "\\\\evil.example\\share\\a.ts",
      "file:42",
      "file:README.md",
      "localhost:3000",
      "localhost:3000/api",
      "127.0.0.1:8080",
      "127.0.0.1:8080/health",
      "example.com:8080",
      "db.internal:5432",
      "callto:12345",
      "sip:100",
      "C:42",
      "javascript:alert(1)",
      "javascript:123",
      "vbscript:msgbox(1)",
      "data:text/html,<script>alert(1)</script>",
      "blob:https://example.com/1",
      "vscode://file/tmp/a.ts",
      "docs/a%00b.md",
      "src/app.ts?raw=1",
    ]) {
      expect(parseFileLinkHref(rejected), rejected).toBeNull();
    }
  });

  it("preserves root-level file:line, Windows drive, and file:// links through react-markdown urlTransform", () => {
    const onOpenFile = vi.fn();
    render(
      <MobileChatMessage
        id="m-transform"
        role="assistant"
        content={[
          "[readme](README.md:42)",
          "[win](C:/repo/src/app.ts:15:4)",
          "[fileurl](file:///Users/me/repo/src/app.ts#L20-L25)",
          "[bad](javascript:alert(1))",
        ].join(" ")}
        onOpenFile={onOpenFile}
      />,
    );
    const links = screen.getAllByTestId("markdown-file-link");
    expect(links).toHaveLength(3);
    fireEvent.click(links[0]!);
    expect(onOpenFile).toHaveBeenLastCalledWith("README.md", 42);
    fireEvent.click(links[1]!);
    expect(onOpenFile).toHaveBeenLastCalledWith("C:/repo/src/app.ts", 15);
    fireEvent.click(links[2]!);
    expect(onOpenFile).toHaveBeenLastCalledWith("/Users/me/repo/src/app.ts", 20);
  });
});
