import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { FilePreviewHtml } from "./FilePreviewHtml";
import { HTML_RENDER_SANDBOX } from "../remote/chat/messages/htmlRenderFrame";
import type { FilePreviewHtmlProps, FilePreviewPayload } from "../lib/filePreviewTypes";

afterEach(() => {
  cleanup();
});

const PAGE = "<!doctype html><html><body><h1>hello</h1><script>1+1</script></body></html>";

function payloadOf(over: Partial<FilePreviewPayload> = {}): FilePreviewPayload {
  const text = over.text === undefined ? PAGE : over.text;
  return {
    handle: "h-html",
    displayName: "index.html",
    kind: "html",
    byteLength: text === null ? 0 : new TextEncoder().encode(text).length,
    encoding: text === null ? null : "utf-8",
    mediaType: null,
    mediaUrl: null,
    text,
    lineCount: text === null ? null : text.split("\n").length,
    target: null,
    resolvedPath: null,
    ...over,
  };
}

function propsOf(over: Partial<FilePreviewHtmlProps> = {}): FilePreviewHtmlProps {
  return {
    payload: payloadOf(),
    generation: 1,
    onReload: vi.fn(),
    onExternalOpen: vi.fn(),
    onFailure: vi.fn(),
    sourceMode: false,
    onSourceModeChange: vi.fn(),
    ...over,
  };
}

describe("FilePreviewHtml", () => {
  it("renders the decoded page into a sandboxed frame that never shares the app origin", () => {
    render(<FilePreviewHtml {...propsOf()} />);

    const frame = screen.getByTestId("file-preview-html-frame");
    expect(frame.tagName).toBe("IFRAME");
    expect(frame).toHaveAttribute("sandbox", HTML_RENDER_SANDBOX);
    expect(frame.getAttribute("sandbox")).not.toContain("allow-same-origin");
    expect(frame).toHaveAttribute("srcdoc", PAGE);
    expect(frame).toHaveAttribute("title", "index.html");
  });

  it("opens rendered by default and shows source only when the toggle asks for it", () => {
    const onSourceModeChange = vi.fn();
    render(<FilePreviewHtml {...propsOf({ onSourceModeChange })} />);

    expect(screen.getByTestId("file-preview-html-frame")).toBeInTheDocument();
    expect(screen.queryByTestId("file-preview-html-source")).toBeNull();

    fireEvent.click(screen.getByTestId("file-preview-html-source-toggle"));
    expect(onSourceModeChange).toHaveBeenCalledWith(true);
  });

  it("shows the literal source with line numbers in source mode and mounts no frame", () => {
    render(<FilePreviewHtml {...propsOf({ sourceMode: true })} />);

    expect(screen.queryByTestId("file-preview-html-frame")).toBeNull();
    const source = screen.getByTestId("file-preview-html-source");
    expect(source).toHaveAttribute("aria-readonly", "true");
    expect(screen.getByTestId("file-preview-html-line-1")).toHaveTextContent(PAGE);
  });

  it("reports a payload without decoded source instead of rendering an empty page", () => {
    render(<FilePreviewHtml {...propsOf({ payload: payloadOf({ text: null }) })} />);

    expect(screen.getByTestId("file-preview-html-missing")).toBeInTheDocument();
    expect(screen.queryByTestId("file-preview-html-frame")).toBeNull();
  });
});
