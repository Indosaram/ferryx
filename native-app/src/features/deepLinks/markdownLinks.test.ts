import {
  MAX_LINE_U32,
  classifyMarkdownHref,
  parseFileLinkHref,
  resolveMarkdownLinkAction,
} from "./markdownLinks";

describe("markdownLinks parsing and classification", () => {
  test("parses relative, absolute, Windows drive, file://, and Korean paths", () => {
    expect(parseFileLinkHref("src/app/index.ts:42:7")).toEqual({
      path: "src/app/index.ts",
      line: 42,
    });
    expect(parseFileLinkHref("file:///Users/dev/app.ts#L10C2-L15C9")).toEqual({
      path: "/Users/dev/app.ts",
      line: 10,
    });
    expect(parseFileLinkHref("file://localhost/C:/repo/main.ts:9")).toEqual({
      path: "C:/repo/main.ts",
      line: 9,
    });
    expect(parseFileLinkHref("C:\\repo\\main.ts:12")).toEqual({
      path: "C:\\repo\\main.ts",
      line: 12,
    });
    expect(parseFileLinkHref("문서/%ED%95%9C%EA%B8%80.md:5")).toEqual({
      path: "문서/한글.md",
      line: 5,
    });
    expect(parseFileLinkHref(".한글설정:3")).toEqual({
      path: ".한글설정",
      line: 3,
    });
  });

  test("colon line overrides hash line and enforces MAX_LINE_U32", () => {
    expect(parseFileLinkHref("src/a.ts:12#L99")).toEqual({
      path: "src/a.ts",
      line: 12,
    });
    expect(parseFileLinkHref(`src/a.ts:${MAX_LINE_U32}`)).toEqual({
      path: "src/a.ts",
      line: MAX_LINE_U32,
    });
    expect(parseFileLinkHref(`src/a.ts:${MAX_LINE_U32 + 1}`)).toBeNull();
    expect(parseFileLinkHref("src/a.ts:0")).toBeNull();
  });

  test("allows bare filenames with .io/.dev/.kr/.app extensions while rejecting host:port", () => {
    expect(parseFileLinkHref("socket.io:15")).toEqual({ path: "socket.io", line: 15 });
    expect(parseFileLinkHref("config.dev:4")).toEqual({ path: "config.dev", line: 4 });
    expect(parseFileLinkHref("Makefile:10")).toEqual({ path: "Makefile", line: 10 });
    expect(parseFileLinkHref("example.com:8080")).toBeNull();
    expect(parseFileLinkHref("127.0.0.1:8080")).toBeNull();
  });

  test("rejects bare hostnames, IP addresses, and non-file words without path separators", () => {
    expect(parseFileLinkHref("example.com")).toBeNull();
    expect(parseFileLinkHref("127.0.0.1")).toBeNull();
    expect(parseFileLinkHref("hello")).toBeNull();
    expect(classifyMarkdownHref("example.com").kind).toBe("invalid");
    expect(parseFileLinkHref("Makefile")).toEqual({ path: "Makefile" });
  });

  test("rejects UNC paths, remote file:// hosts, queries, anchors, and control chars", () => {
    expect(parseFileLinkHref("//server/share/a.ts")).toBeNull();
    expect(parseFileLinkHref("\\\\server\\share\\a.ts")).toBeNull();
    expect(parseFileLinkHref("file://remote-host/a.ts")).toBeNull();
    expect(parseFileLinkHref("file:/missing-slashes.ts")).toBeNull();
    expect(parseFileLinkHref("src/a.ts?foo=1")).toBeNull();
    expect(parseFileLinkHref("#section")).toBeNull();
    expect(parseFileLinkHref("src/\u0007a.ts")).toBeNull();
  });

  test("blocks unsafe schemes instead of falling through to external links", () => {
    expect(classifyMarkdownHref("javascript:alert(1)").kind).toBe("unsafe");
    expect(classifyMarkdownHref("vbscript:msgbox(1)").kind).toBe("unsafe");
    expect(classifyMarkdownHref("data:text/html,<script>").kind).toBe("unsafe");
    expect(classifyMarkdownHref("https://example.com").kind).toBe("external");
    expect(classifyMarkdownHref("mailto:test@example.com").kind).toBe("external");
  });

  test("resolveMarkdownLinkAction marks file link non-interactive when onOpenFile is absent", () => {
    const disabled = resolveMarkdownLinkAction("src/a.ts:10", {});
    expect(disabled.interactive).toBe(false);
    expect(disabled.trigger).toBeNull();

    const calls: Array<[string, number | undefined]> = [];
    const enabled = resolveMarkdownLinkAction("src/a.ts:10", {
      onOpenFile: (p, l) => calls.push([p, l]),
    });
    expect(enabled.interactive).toBe(true);
    enabled.trigger?.();
    expect(calls).toEqual([["src/a.ts", 10]]);
  });
});
