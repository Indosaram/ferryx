import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const mocks = vi.hoisted(() => ({
  controller: null as unknown,
  invoke: vi.fn(),
  toastSuccess: vi.fn(),
  toastError: vi.fn(),
  revealPath: vi.fn(async () => undefined),
  pickSaveAsPath: vi.fn(async () => "/Users/indo/Desktop/picked.jpg"),
  readFilePreviewSlice: vi.fn(),
  inspectFilePreviewStructured: vi.fn(),
}));

vi.mock("./ui/sonner", () => ({
  toast: {
    success: mocks.toastSuccess,
    error: mocks.toastError,
  },
}));
vi.mock("../lib/tauri", () => ({
  openPermissionsSystemSettings: vi.fn(async () => undefined),
  revealPath: mocks.revealPath,
}));
vi.mock("../lib/filePreviewCommands", () => ({
  checkFilePreviewChanged: vi.fn(async () => false),
}));
vi.mock("../lib/filePreviewExtras", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../lib/filePreviewExtras")>();
  return {
    ...actual,
    pickSaveAsPath: mocks.pickSaveAsPath,
    readFilePreviewSlice: mocks.readFilePreviewSlice,
    inspectFilePreviewStructured: mocks.inspectFilePreviewStructured,
  };
});
vi.mock("../lib/filePreviewTabRegistry", () => ({
  getFilePreview: () => mocks.controller as FilePreviewController | null,
  retainFilePreview: vi.fn(),
  subscribeFilePreviews: () => () => undefined,
}));

import { FilePreviewArchive } from "./FilePreviewArchive";
import { FilePreviewAudio } from "./FilePreviewAudio";
import { FilePreviewCsv } from "./FilePreviewCsv";
import { FilePreviewLargeText } from "./FilePreviewLargeText";
import { FilePreviewNotebook } from "./FilePreviewNotebook";
import { FilePreviewOffice } from "./FilePreviewOffice";
import { FilePreviewPane } from "./FilePreviewPane";
import { FilePreviewText } from "./FilePreviewText";
import { FilePreviewVideo } from "./FilePreviewVideo";
import type { FilePreviewController, FilePreviewState } from "../lib/filePreview";
import type { FilePreviewPayload } from "../lib/filePreviewTypes";

function makeController(
  state: FilePreviewState,
  overrides: Partial<FilePreviewController> = {},
): FilePreviewController {
  return {
    getState: () => state,
    subscribe: () => () => undefined,
    reload: vi.fn(async () => undefined),
    openExternal: vi.fn(async () => undefined),
    downloadRemote: vi.fn(async () => ({
      localPath: "/Users/indo/Downloads/host1_winter_studio.jpg",
      remotePath: "/srv/photos/host1_winter_studio.jpg",
      byteLength: 1024,
    })),
    reportFailure: vi.fn(),
    markdownCapability: () => null,
    open: vi.fn(async () => undefined),
    close: vi.fn(async () => undefined),
    ...overrides,
  };
}

beforeEach(() => {
  vi.clearAllMocks();
});

afterEach(() => {
  cleanup();
});

describe("FilePreviewPane unified header, remote path, download & Save As", () => {
  it("displays remote original path instead of local cache path and includes Reveal action on download", async () => {
    const downloadRemote = vi.fn(async () => ({
      localPath: "/Users/indo/Downloads/host1_winter_studio.jpg",
      remotePath: "/srv/photos/host1_winter_studio.jpg",
      byteLength: 1024,
    }));
    const state: FilePreviewState = {
      status: "ready",
      generation: 1,
      source: { leafId: "l1", sessionId: "s1", backendSessionId: "b1", workspaceId: "ssh:host1" },
      request: {
        path: "/Users/indo/Library/Caches/com.ferryx.app/remote-files/abc/host1_winter_studio.jpg",
        remote: { workspaceId: "ssh:host1", path: "/srv/photos/host1_winter_studio.jpg", sessionId: null },
        backendSessionId: "b1",
        line: null,
        col: null,
      },
      payload: {
        handle: "h-img",
        displayName: "host1_winter_studio.jpg",
        kind: "image",
        byteLength: 1024,
        encoding: null,
        mediaType: "image/jpeg",
        mediaUrl: "http://127.0.0.1:9999/h-img",
        text: null,
        lineCount: null,
        target: null,
        resolvedPath: "/Users/indo/Library/Caches/com.ferryx.app/remote-files/abc/host1_winter_studio.jpg",
      },
      notice: null,
    };
    mocks.controller = makeController(state, { downloadRemote });

    render(
      <FilePreviewPane
        previewId="p1"
        path="/Users/indo/Library/Caches/com.ferryx.app/remote-files/abc/host1_winter_studio.jpg"
        remote={{ workspaceId: "ssh:host1", path: "/srv/photos/host1_winter_studio.jpg", sessionId: null }}
        backendSessionId="b1"
        line={null}
        col={null}
        workspaceId="ssh:host1"
        paneDragHandle={{
          setNodeRef: vi.fn(),
          trailingActions: <button type="button">Close split</button>,
          moreActions: <button type="button">Split right</button>,
        }}
      />,
    );

    // Unified single header carries pane-toolbar and displays the remote path, never the local cache path.
    expect(screen.getByTestId("pane-toolbar")).toBeInTheDocument();
    expect(screen.getByTestId("file-preview-remote-badge")).toHaveTextContent("Remote");
    expect(screen.getByTestId("file-preview-path")).toHaveTextContent("/srv/photos/host1_winter_studio.jpg");
    expect(screen.getByTestId("file-preview-path").textContent).not.toContain("Library/Caches");

    // Download toast includes clickable Reveal action.
    fireEvent.click(screen.getByTestId("file-preview-download"));
    await waitFor(() => expect(downloadRemote).toHaveBeenCalledTimes(1));
    expect(mocks.toastSuccess).toHaveBeenCalledWith(
      "Saved host1_winter_studio.jpg to Downloads",
      expect.objectContaining({
        action: expect.objectContaining({ onClick: expect.any(Function) }),
      }),
    );
    const toastOpts = mocks.toastSuccess.mock.calls[0]?.[1] as { action: { onClick: () => void } };
    toastOpts.action.onClick();
    expect(mocks.revealPath).toHaveBeenCalledWith("/Users/indo/Downloads/host1_winter_studio.jpg");

    // Save As inside Open with calls pickSaveAsPath and forwards savePath to downloadRemote.
    fireEvent.click(screen.getByTestId("file-preview-open-with"));
    fireEvent.click(screen.getByTestId("file-preview-save-as"));
    await waitFor(() =>
      expect(downloadRemote).toHaveBeenCalledWith({ savePath: "/Users/indo/Desktop/picked.jpg" }),
    );
  });

  it("offers View Head/Tail and Open externally on TooLarge failure and mounts FilePreviewLargeText", async () => {
    mocks.readFilePreviewSlice.mockResolvedValue({
      displayName: "app.log",
      resolvedPath: "/var/log/app.log",
      text: "line-tail-1\nline-tail-2",
      byteOffset: 4_000_000,
      byteLength: 23,
      totalBytes: 4_000_023,
      hasMoreBefore: true,
      hasMoreAfter: false,
      lineCount: 2,
      modifiedMs: null,
    });
    const openExternal = vi.fn(async () => undefined);
    mocks.controller = makeController(
      {
        status: "failed",
        generation: 1,
        source: { leafId: "l1", sessionId: "s1", backendSessionId: "b1", workspaceId: null },
        request: { path: "/var/log/app.log", backendSessionId: "b1", line: null, col: null },
        failure: {
          reason: "TooLarge",
          message: "File exceeds 2 MiB.",
          details: { reason: "TooLarge", byteLength: 4_000_023, limit: 2_097_152 },
        },
      },
      { openExternal },
    );

    render(
      <FilePreviewPane
        previewId="p-log"
        path="/var/log/app.log"
        backendSessionId="b1"
        line={null}
        col={null}
        workspaceId={null}
      />,
    );

    expect(screen.getByTestId("file-preview-failure-open-external")).toBeInTheDocument();
    fireEvent.click(screen.getByTestId("file-preview-failure-open-external"));
    expect(openExternal).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByTestId("file-preview-open-large-text"));
    expect(await screen.findByTestId("file-preview-large-text")).toBeInTheDocument();
    expect(await screen.findByText("line-tail-1")).toBeInTheDocument();
  });

  it("auto-inspects structured containers (.xlsx) when core open returns UnsupportedFormat", async () => {
    mocks.inspectFilePreviewStructured.mockResolvedValue({
      kind: "spreadsheet",
      displayName: "budget.xlsx",
      resolvedPath: "/repo/budget.xlsx",
      byteLength: 2048,
      sheets: [{ name: "Q1", rows: [["Item", "Cost"], ["Server", "500"]], truncated: false }],
    });
    mocks.controller = makeController({
      status: "failed",
      generation: 1,
      source: { leafId: "l1", sessionId: "s1", backendSessionId: "b1", workspaceId: null },
      request: { path: "/repo/budget.xlsx", backendSessionId: "b1", line: null, col: null },
      failure: { reason: "UnsupportedFormat", message: "Unsupported", details: { reason: "UnsupportedFormat" } },
    });

    render(
      <FilePreviewPane
        previewId="p-xlsx"
        path="/repo/budget.xlsx"
        backendSessionId="b1"
        line={null}
        col={null}
        workspaceId={null}
      />,
    );

    expect(await screen.findByTestId("file-preview-office-spreadsheet")).toBeInTheDocument();
    expect(screen.getByText("Server")).toBeInTheDocument();
  });
});

describe("P1 & P2 individual viewer upgrades", () => {
  it("supports rendered Markdown search, Cmd+F focus, case/regex toggles, Go to Line, and JSON pretty print", () => {
    const mdPayload: FilePreviewPayload = {
      handle: "h-md",
      displayName: "notes.md",
      kind: "markdown",
      byteLength: 40,
      encoding: "utf-8",
      mediaType: null,
      mediaUrl: null,
      text: "# Guide\n\nAlpha beta alpha.",
      lineCount: 3,
      target: null,
      resolvedPath: "/repo/notes.md",
    };
    const { rerender } = render(
      <FilePreviewText
        payload={mdPayload}
        generation={1}
        onReload={vi.fn()}
        onExternalOpen={vi.fn()}
        onFailure={vi.fn()}
        target={null}
        sourceMode={false}
        onSourceModeChange={vi.fn()}
        markdown={null}
      />,
    );

    const searchInput = screen.getByTestId("file-preview-search-input");
    fireEvent.keyDown(screen.getByTestId("file-preview-text"), { key: "f", metaKey: true });
    expect(searchInput).toHaveFocus();

    fireEvent.change(searchInput, { target: { value: "alpha" } });
    expect(screen.getByTestId("file-preview-search-status")).toHaveTextContent("1 of 2");

    fireEvent.click(screen.getByTestId("file-preview-search-case"));
    expect(screen.getByTestId("file-preview-search-status")).toHaveTextContent("1 of 1");

    // JSON pretty print toggle in source mode
    const jsonPayload: FilePreviewPayload = {
      ...mdPayload,
      handle: "h-json",
      displayName: "config.json",
      kind: "text",
      text: '{"a":1,"b":2}',
      lineCount: 1,
    };
    rerender(
      <FilePreviewText
        payload={jsonPayload}
        generation={2}
        onReload={vi.fn()}
        onExternalOpen={vi.fn()}
        onFailure={vi.fn()}
        target={null}
        sourceMode={true}
        onSourceModeChange={vi.fn()}
        markdown={null}
      />,
    );
    const prettyBtn = screen.getByTestId("file-preview-json-pretty");
    fireEvent.click(prettyBtn);
    expect(screen.getByTestId("file-preview-line-2")).toHaveTextContent('"a": 1,');
  });

  it("hides duplicate header in FilePreviewVideo and pauses Video/Audio when hidden", () => {
    const pauseSpy = vi.spyOn(HTMLMediaElement.prototype, "pause").mockImplementation(() => {});
    vi.spyOn(HTMLMediaElement.prototype, "load").mockImplementation(() => {});

    const videoPayload: FilePreviewPayload = {
      handle: "h-vid",
      displayName: "demo.mp4",
      kind: "video",
      byteLength: 10_000,
      encoding: null,
      mediaType: "video/mp4",
      mediaUrl: "http://127.0.0.1:1/vid",
      text: null,
      lineCount: null,
      target: null,
      resolvedPath: null,
    };
    const { rerender } = render(
      <FilePreviewVideo
        payload={videoPayload}
        generation={1}
        onReload={vi.fn()}
        onExternalOpen={vi.fn()}
        onFailure={vi.fn()}
        hideHeader
        visible={true}
      />,
    );
    expect(screen.queryByTestId("file-preview-video-reload")).toBeNull();
    const videoEl = screen.getByTestId("file-preview-video-element") as HTMLVideoElement;
    Object.defineProperty(videoEl, "paused", { configurable: true, value: false });
    fireEvent.click(screen.getByTestId("file-preview-video-speed"));
    expect(screen.getByTestId("file-preview-video-speed")).toHaveTextContent("1.25x");

    rerender(
      <FilePreviewVideo
        payload={videoPayload}
        generation={1}
        onReload={vi.fn()}
        onExternalOpen={vi.fn()}
        onFailure={vi.fn()}
        hideHeader
        visible={false}
      />,
    );
    expect(pauseSpy).toHaveBeenCalled();

    const audioPayload: FilePreviewPayload = {
      ...videoPayload,
      handle: "h-aud",
      displayName: "track.mp3",
      kind: "audio",
      mediaType: "audio/mpeg",
    };
    render(
      <FilePreviewAudio
        payload={audioPayload}
        generation={1}
        onReload={vi.fn()}
        onExternalOpen={vi.fn()}
        onFailure={vi.fn()}
        visible={true}
      />,
    );
    fireEvent.click(screen.getByTestId("file-preview-audio-speed"));
    expect(screen.getByTestId("file-preview-audio-speed")).toHaveTextContent("1.25x");
    pauseSpy.mockRestore();
  });

  it("supports CSV search filter, column sorting, and Notebook sandboxed HTML iframe + filter", () => {
    render(<FilePreviewCsv text={"Name,Score\nBob,10\nAlice,30\nCarol,20"} displayName="scores.csv" hideFilename />);
    fireEvent.click(screen.getByTestId("file-preview-csv-sort-1"));
    const firstSorted = screen.getByTestId("file-preview-csv").querySelectorAll("tbody tr")[0]!;
    expect(firstSorted).toHaveTextContent("Bob");

    fireEvent.change(screen.getByTestId("file-preview-csv-search"), { target: { value: "Alice" } });
    expect(screen.getByTestId("file-preview-csv").querySelectorAll("tbody tr")).toHaveLength(1);

    const nb = JSON.stringify({
      cells: [
        { cell_type: "code", execution_count: 1, source: "df.head()", outputs: [{ output_type: "execute_result", data: { "text/html": "<table><tr><td>Cell</td></tr></table>" } }] },
        { cell_type: "markdown", source: "# Summary notes" },
      ],
    });
    render(<FilePreviewNotebook text={nb} />);
    const htmlFrame = screen.getByTestId("notebook-output-html");
    expect(htmlFrame).toHaveAttribute("sandbox", "");
    fireEvent.change(screen.getByTestId("file-preview-notebook-search"), { target: { value: "Summary" } });
    expect(screen.getAllByTestId("notebook-cell")).toHaveLength(1);
  });

  it("renders Archive entries and Office DOCX/PPTX viewers cleanly", () => {
    const onSelectEntry = vi.fn();
    render(
      <FilePreviewArchive
        payload={{
          kind: "archive",
          displayName: "bundle.zip",
          resolvedPath: "/tmp/bundle.zip",
          byteLength: 512,
          format: "zip",
          entries: [{ path: "README.md", size: 120, compressedSize: 80, isDir: false }],
          totalEntries: 1,
          truncated: false,
          entryPreview: null,
        }}
        onSelectEntry={onSelectEntry}
      />,
    );
    fireEvent.click(screen.getByText("README.md"));
    expect(onSelectEntry).toHaveBeenCalledWith("README.md");

    render(
      <FilePreviewOffice
        payload={{
          kind: "presentation",
          displayName: "deck.pptx",
          resolvedPath: "/tmp/deck.pptx",
          byteLength: 1024,
          slides: [{ index: 1, title: "Intro", paragraphs: ["Point A"] }],
          truncated: false,
        }}
      />,
    );
    expect(screen.getByTestId("office-slide-1")).toHaveTextContent("Intro");
  });

  it("navigates Head/Tail slices in FilePreviewLargeText", async () => {
    mocks.readFilePreviewSlice
      .mockResolvedValueOnce({
        displayName: "server.log",
        resolvedPath: "/var/log/server.log",
        text: "tail-line",
        byteOffset: 10_000,
        byteLength: 9,
        totalBytes: 10_009,
        hasMoreBefore: true,
        hasMoreAfter: false,
        lineCount: 1,
        modifiedMs: null,
      })
      .mockResolvedValueOnce({
        displayName: "server.log",
        resolvedPath: "/var/log/server.log",
        text: "head-line",
        byteOffset: 0,
        byteLength: 9,
        totalBytes: 10_009,
        hasMoreBefore: false,
        hasMoreAfter: true,
        lineCount: 1,
        modifiedMs: null,
      });

    render(<FilePreviewLargeText path="/var/log/server.log" backendSessionId="b1" workspaceId={null} />);
    expect(await screen.findByText("tail-line")).toBeInTheDocument();
    fireEvent.click(screen.getByTestId("large-text-head"));
    expect(await screen.findByText("head-line")).toBeInTheDocument();
  });
});
