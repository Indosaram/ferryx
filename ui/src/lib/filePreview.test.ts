import { beforeEach, describe, expect, it, vi } from "vitest";

import {
  createFilePreviewController,
  toFilePreviewFailure,
  type FilePreviewDeps,
  type FilePreviewExternalRequest,
} from "./filePreview";
import {
  FILE_PREVIEW_COMMANDS,
  FILE_PREVIEW_LIMITS,
  type FilePreviewOpenRequest,
  type FilePreviewPayload,
  type FilePreviewSource,
} from "./filePreviewTypes";

type Deferred<T> = {
  readonly promise: Promise<T>;
  readonly resolve: (value: T) => void;
  readonly reject: (error: unknown) => void;
};

/** Deterministic completion control: every async edge is resolved by the test, never by time. */
function deferred<T>(): Deferred<T> {
  let resolve!: (value: T) => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

const SOURCE: FilePreviewSource = {
  leafId: "leaf-1",
  sessionId: "frontend-session-1",
  backendSessionId: "backend-session-1",
  workspaceId: "workspace-1",
};

const REQUEST: FilePreviewOpenRequest = {
  path: "/tmp/notes.txt",
  backendSessionId: "backend-session-1",
  line: 12,
  col: 3,
};

function textPayload(handle: string): FilePreviewPayload {
  return {
    handle,
    displayName: `${handle}.txt`,
    kind: "text",
    byteLength: 42,
    encoding: "utf-8",
    mediaType: null,
    mediaUrl: null,
    text: "hello",
    lineCount: 1,
    target: { line: 1, col: null },
    resolvedPath: null,
  };
}

function markdownPayload(handle: string): FilePreviewPayload {
  return {
    ...textPayload(handle),
    displayName: `${handle}.md`,
    kind: "markdown",
  };
}

type Harness = {
  readonly controller: ReturnType<typeof createFilePreviewController>;
  readonly invoke: ReturnType<typeof vi.fn>;
  readonly openExternalFile: ReturnType<typeof vi.fn>;
  readonly openExternalUrl: ReturnType<typeof vi.fn>;
  readonly closedHandles: () => readonly string[];
};

function harness(overrides: Partial<FilePreviewDeps> = {}): Harness {
  const invoke = vi.fn(async (command: string, _args: Record<string, unknown> = {}) => {
    if (command === FILE_PREVIEW_COMMANDS.close) return null;
    throw new Error(`unexpected command ${command}`);
  });
  // Released handles are read from the recorded close calls, so a test that
  // supplies its own implementation cannot silently lose the receipt.
  const closed = () =>
    invoke.mock.calls
      .filter((call) => call[0] === FILE_PREVIEW_COMMANDS.close)
      .map((call) => String((call[1] ?? {}).handle));
  const openExternalFile = vi.fn(async (_request: FilePreviewExternalRequest) => {});
  const openExternalUrl = vi.fn(async (_url: string) => {});
  const controller = createFilePreviewController({
    invoke: invoke as unknown as FilePreviewDeps["invoke"],
    openExternalFile,
    openExternalUrl,
    ...overrides,
  });
  return { controller, invoke, openExternalFile, openExternalUrl, closedHandles: closed };
}

describe("filePreview controller", () => {
  it("consumes a fresh remote snapshot once and fetches again on reload", async () => {
    const h = harness();
    const remote = { workspaceId: "ssh:host", path: "/srv/file.txt", sessionId: null };
    h.invoke.mockImplementation(async (command: string) => {
      if (command === FILE_PREVIEW_COMMANDS.open) return textPayload("snapshot");
      throw new Error("offline");
    });
    await h.controller.open(SOURCE, { ...REQUEST, remote, freshRemoteSnapshot: true });
    expect(h.invoke).toHaveBeenCalledTimes(1);
    expect(h.invoke).toHaveBeenCalledWith(FILE_PREVIEW_COMMANDS.open, expect.objectContaining({ path: REQUEST.path }));
    expect(h.controller.getState()).toMatchObject({ status: "ready", request: { remote } });
    const state = h.controller.getState();
    if (state.status !== "ready") throw new Error("missing preview");
    expect(state.request).not.toHaveProperty("freshRemoteSnapshot");
    await h.controller.reload();
    expect(h.invoke).toHaveBeenCalledWith("cmd_remote_file_fetch", {
      workspaceId: remote.workspaceId, path: remote.path, cwd: null, sessionId: null,
    });
    const afterReload = h.controller.getState();
    expect(afterReload).toMatchObject({
      status: "ready",
      payload: { handle: "snapshot" },
      refreshFailure: { reason: null },
      refreshErrorDetail: "offline",
    });
    if (afterReload.status !== "ready" || !afterReload.refreshFailure) throw new Error("expected refreshFailure");
    expect(afterReload.refreshFailure.message).toContain("The remote file could not be refreshed.");
    expect(afterReload.refreshFailure.message).not.toContain("offline");
  });

  it("retains the ready payload and capabilities when remote refresh fails", async () => {
    const h = harness();
    const request = { ...REQUEST, remote: { workspaceId: "daemon:host", path: "/srv/readme.md", sessionId: "remote-session" } };
    const refresh = deferred<{ localPath: string; remotePath: string }>();
    let fetches = 0;
    h.invoke.mockImplementation(async (command: string) => {
      if (command === "cmd_paired_file_fetch") {
        if (++fetches > 1) return refresh.promise;
        return { localPath: "/cache/one.md", remotePath: request.remote.path };
      }
      if (command === FILE_PREVIEW_COMMANDS.open) return markdownPayload("original");
      return null;
    });
    await h.controller.open(SOURCE, request);
    const capability = h.controller.markdownCapability();
    const pending = h.controller.reload();
    expect(h.controller.getState()).toMatchObject({ status: "ready", refreshing: true, payload: { handle: "original" } });
    expect(h.closedHandles()).toEqual([]);
    refresh.reject(new Error("offline"));
    await pending;
    const afterRefresh = h.controller.getState();
    expect(afterRefresh).toMatchObject({
      status: "ready",
      refreshing: false,
      refreshFailure: { reason: null },
      refreshErrorDetail: "offline",
    });
    if (afterRefresh.status !== "ready" || !afterRefresh.refreshFailure) throw new Error("expected refreshFailure");
    expect(afterRefresh.refreshFailure.message).toContain("The remote file could not be refreshed.");
    expect(afterRefresh.refreshFailure.message).not.toContain("offline");
    const opened = vi.fn();
    window.addEventListener("ferryx:open-file-preview", opened, { once: true });
    capability?.requestDocument("next.md");
    expect(opened).toHaveBeenCalledTimes(1);
    expect(h.closedHandles()).toEqual([]);
  });

  it("discards an older remote fetch after a newer refresh commits", async () => {
    const h = harness();
    const request = { ...REQUEST, remote: { workspaceId: "ssh:host", path: "/srv/file.txt", sessionId: null } };
    const oldFetch = deferred<{ localPath: string; remotePath: string }>();
    let fetches = 0;
    h.invoke.mockImplementation(async (command: string, args: Record<string, unknown> = {}) => {
      if (command === "cmd_remote_file_fetch") {
        if (++fetches === 2) return oldFetch.promise;
        return { localPath: `/cache/${fetches}.txt`, remotePath: request.remote.path };
      }
      if (command === FILE_PREVIEW_COMMANDS.open) return textPayload(String(args.path));
      return null;
    });
    await h.controller.open(SOURCE, request);
    const older = h.controller.reload();
    await h.controller.reload();
    oldFetch.resolve({ localPath: "/cache/stale.txt", remotePath: request.remote.path });
    await older;
    expect(h.controller.getState()).toMatchObject({ status: "ready", payload: { handle: "/cache/3.txt" } });
    expect(h.invoke.mock.calls.filter(([command]) => command === FILE_PREVIEW_COMMANDS.open)).toHaveLength(2);
    expect(h.closedHandles()).toEqual(["/cache/1.txt"]);
  });

  beforeEach(() => {
    vi.clearAllMocks();
  });

  it("isolates staged backend owners and releases late opens without replacing the winner", async () => {
    const h = harness();
    const request = { ...REQUEST, remote: { workspaceId: "ssh:host", path: "/srv/file.txt", sessionId: null } };
    const staged = deferred<FilePreviewPayload>();
    const entered = deferred<void>();
    let opens = 0;
    const owners: unknown[] = [];
    h.invoke.mockImplementation(async (command: string, args: Record<string, unknown> = {}) => {
      if (command === "cmd_remote_file_fetch") return { localPath: "/cache/new.txt", remotePath: request.remote.path };
      if (command === FILE_PREVIEW_COMMANDS.open) {
        owners.push(args.ownerId);
        if (++opens === 2) { entered.resolve(); return staged.promise; }
        return textPayload(`handle-${opens}`);
      }
      return null;
    });
    await h.controller.open(SOURCE, request);
    const older = h.controller.reload();
    await entered.promise;
    expect(h.closedHandles()).toEqual([]);
    await h.controller.reload();
    staged.resolve(textPayload("stale"));
    await older;
    expect(new Set(owners).size).toBe(3);
    expect(owners.every((owner) => typeof owner === "string")).toBe(true);
    expect(h.controller.getState()).toMatchObject({ status: "ready", payload: { handle: "handle-3" } });
    expect(h.closedHandles()).toEqual(["handle-1", "stale"]);
  });

  it("keeps the previous remote preview when opening fetched bytes fails", async () => {
    const h = harness();
    const request = { ...REQUEST, remote: { workspaceId: "ssh:host", path: "/srv/file.txt", sessionId: null } };
    let opens = 0;
    h.invoke.mockImplementation(async (command: string) => {
      if (command === "cmd_remote_file_fetch") return { localPath: "/cache/new.txt", remotePath: request.remote.path };
      if (command === FILE_PREVIEW_COMMANDS.open) {
        if (++opens > 1) throw new Error("unreadable");
        return textPayload("original");
      }
      return null;
    });
    await h.controller.open(SOURCE, request);
    await h.controller.reload();
    const afterOpenFail = h.controller.getState();
    expect(afterOpenFail).toMatchObject({
      status: "ready",
      payload: { handle: "original" },
      refreshFailure: { reason: null },
      refreshErrorDetail: "unreadable",
    });
    if (afterOpenFail.status !== "ready" || !afterOpenFail.refreshFailure) throw new Error("expected refreshFailure");
    expect(afterOpenFail.refreshFailure.message).toContain("The remote file could not be refreshed.");
    expect(afterOpenFail.refreshFailure.message).not.toContain("unreadable");
    expect(h.closedHandles()).toEqual([]);
  });

  it("does not reopen a closed preview when its remote fetch completes", async () => {
    const h = harness();
    const fetched = deferred<{ localPath: string; remotePath: string }>();
    h.invoke.mockImplementation(async () => fetched.promise);
    const pending = h.controller.open(SOURCE, { ...REQUEST, remote: { workspaceId: "ssh:host", path: "/srv/file.txt", sessionId: null } });
    await h.controller.close();
    fetched.resolve({ localPath: "/cache/late.txt", remotePath: "/srv/file.txt" });
    await pending;
    expect(h.controller.getState()).toEqual({ status: "closed" });
    expect(h.invoke.mock.calls.filter(([command]) => command === FILE_PREVIEW_COMMANDS.open)).toHaveLength(0);
  });

  it("starts closed and reports a ready payload after open resolves", async () => {
    const h = harness();
    const open = deferred<FilePreviewPayload>();
    h.invoke.mockImplementation(async (command: string) => {
      if (command === FILE_PREVIEW_COMMANDS.open) return open.promise;
      return null;
    });

    expect(h.controller.getState().status).toBe("closed");
    const pending = h.controller.open(SOURCE, REQUEST);
    expect(h.controller.getState().status).toBe("loading");

    open.resolve(textPayload("handle-a"));
    await pending;

    const state = h.controller.getState();
    expect(state.status).toBe("ready");
    if (state.status !== "ready") throw new Error("expected ready");
    expect(state.payload.handle).toBe("handle-a");
    expect(state.source).toEqual(SOURCE);
    expect(h.invoke).toHaveBeenCalledWith(FILE_PREVIEW_COMMANDS.open, {
      path: REQUEST.path,
      backendSessionId: REQUEST.backendSessionId,
      workspaceId: SOURCE.workspaceId,
      line: REQUEST.line,
      col: REQUEST.col,
    });
  });

  it("keeps the newer request when an older open resolves late and revokes the stale handle", async () => {
    const h = harness();
    const first = deferred<FilePreviewPayload>();
    const second = deferred<FilePreviewPayload>();
    const opens = [first, second];
    let index = 0;
    h.invoke.mockImplementation(async (command: string, args: Record<string, unknown>) => {
      if (command === FILE_PREVIEW_COMMANDS.open) return opens[index++]!.promise;
      if (command === FILE_PREVIEW_COMMANDS.close) return null;
      throw new Error(`unexpected ${command} ${JSON.stringify(args)}`);
    });

    const pendingA = h.controller.open(SOURCE, REQUEST);
    const pendingB = h.controller.open(SOURCE, { ...REQUEST, path: "/tmp/second.txt" });

    second.resolve(textPayload("handle-b"));
    await pendingB;
    first.resolve(textPayload("handle-a"));
    await pendingA;

    const state = h.controller.getState();
    if (state.status !== "ready") throw new Error("expected ready");
    expect(state.payload.handle).toBe("handle-b");
    expect(state.request.path).toBe("/tmp/second.txt");
    // The superseded capability is released exactly once and never displayed.
    expect(h.closedHandles()).toEqual(["handle-a"]);
  });

  it("closes a handle that resolves after the modal was closed and stays closed", async () => {
    const h = harness();
    const open = deferred<FilePreviewPayload>();
    h.invoke.mockImplementation(async (command: string, args: Record<string, unknown>) => {
      if (command === FILE_PREVIEW_COMMANDS.open) return open.promise;
      if (command === FILE_PREVIEW_COMMANDS.close) return null;
      throw new Error(`unexpected ${command} ${JSON.stringify(args)}`);
    });

    const pending = h.controller.open(SOURCE, REQUEST);
    await h.controller.close();
    open.resolve(textPayload("handle-late"));
    await pending;

    expect(h.controller.getState().status).toBe("closed");
    expect(h.closedHandles()).toEqual(["handle-late"]);
  });

  it("closes each acquired handle exactly once across repeated close calls", async () => {
    const h = harness();
    h.invoke.mockImplementation(async (command: string) => {
      if (command === FILE_PREVIEW_COMMANDS.open) return textPayload("handle-once");
      return null;
    });

    await h.controller.open(SOURCE, REQUEST);
    await h.controller.close();
    await h.controller.close();

    expect(h.closedHandles()).toEqual(["handle-once"]);
  });

  it("reload releases the previous handle once and reacquires the original request", async () => {
    const h = harness();
    const handles = ["handle-1", "handle-2"];
    let index = 0;
    h.invoke.mockImplementation(async (command: string) => {
      if (command === FILE_PREVIEW_COMMANDS.open) return textPayload(handles[index++]!);
      return null;
    });

    await h.controller.open(SOURCE, REQUEST);
    const opened = h.controller.getState();
    if (opened.status !== "ready") throw new Error("expected ready");
    const generationBefore = opened.generation;
    await h.controller.reload();

    const state = h.controller.getState();
    if (state.status !== "ready") throw new Error("expected ready");
    expect(state.payload.handle).toBe("handle-2");
    expect(state.request).toEqual(REQUEST);
    expect(state.generation).toBeGreaterThan(generationBefore);
    expect(h.closedHandles()).toEqual(["handle-1"]);
  });

  it("shows restart copy when the preview service is unavailable", async () => {
    const h = harness();
    h.invoke.mockImplementation(async (command: string) => {
      if (command === FILE_PREVIEW_COMMANDS.open) {
        throw { code: "UNSUPPORTED", message: "backend prose", details: { reason: "previewServiceUnavailable" } };
      }
      return null;
    });

    await h.controller.open(SOURCE, REQUEST);

    const state = h.controller.getState();
    if (state.status !== "failed") throw new Error("expected failed");
    expect(state.failure.reason).toBeNull();
    expect(state.failure.message).toBe(
      "File previews are unavailable because the preview service could not start. Restart Ferryx to try again.",
    );
  });

  it("surfaces the machine failure reason without parsing prose", async () => {
    const h = harness();
    h.invoke.mockImplementation(async (command: string) => {
      if (command === FILE_PREVIEW_COMMANDS.open) {
        throw {
          code: "UNSUPPORTED",
          message: "file is larger than the preview limit",
          details: { reason: "TooLarge", byteLength: 3_000_000, limit: FILE_PREVIEW_LIMITS.textMaxBytes },
        };
      }
      return null;
    });

    await h.controller.open(SOURCE, REQUEST);

    const state = h.controller.getState();
    if (state.status !== "failed") throw new Error("expected failed");
    expect(state.failure.reason).toBe("TooLarge");
    expect(state.failure.details?.limit).toBe(FILE_PREVIEW_LIMITS.textMaxBytes);
    expect(state.failure.message).toBe("This file is too large to preview.");
    expect(state.errorDetail).toBe("UNSUPPORTED: file is larger than the preview limit");
  });

  it("opens the external editor with the original path, session and caret, never the preview handle", async () => {
    const h = harness();
    h.invoke.mockImplementation(async (command: string) => {
      if (command === FILE_PREVIEW_COMMANDS.open) {
        return { ...textPayload("handle-x"), target: { line: 1, col: null } };
      }
      return null;
    });

    await h.controller.open(SOURCE, REQUEST);
    const openCallsBefore = h.invoke.mock.calls.filter((call) => call[0] === FILE_PREVIEW_COMMANDS.open).length;
    await h.controller.openExternal();

    expect(h.openExternalFile).toHaveBeenCalledWith({
      path: REQUEST.path,
      backendSessionId: SOURCE.backendSessionId,
      workspaceId: SOURCE.workspaceId,
      line: REQUEST.line,
      col: REQUEST.col,
    });
    // External opening must never recurse into another preview request.
    const openCallsAfter = h.invoke.mock.calls.filter((call) => call[0] === FILE_PREVIEW_COMMANDS.open).length;
    expect(openCallsAfter).toBe(openCallsBefore);
  });

  it("offers a Markdown capability only for markdown payloads", async () => {
    const h = harness();
    h.invoke.mockImplementation(async (command: string) => {
      if (command === FILE_PREVIEW_COMMANDS.open) return textPayload("handle-text");
      return null;
    });
    await h.controller.open(SOURCE, REQUEST);
    expect(h.controller.markdownCapability()).toBeNull();

    const md = harness();
    md.invoke.mockImplementation(async (command: string) => {
      if (command === FILE_PREVIEW_COMMANDS.open) return markdownPayload("handle-md");
      return null;
    });
    await md.controller.open(SOURCE, { ...REQUEST, path: "/tmp/readme.md" });
    const capability = md.controller.markdownCapability();
    expect(capability).not.toBeNull();
  });

  it("reports the missing child-document command instead of opening an unbounded path", async () => {
    const h = harness();
    h.invoke.mockImplementation(async (command: string) => {
      if (command === FILE_PREVIEW_COMMANDS.open) return markdownPayload("handle-md");
      return null;
    });
    await h.controller.open(SOURCE, { ...REQUEST, path: "/tmp/readme.md" });
    const openCallsBefore = h.invoke.mock.calls.filter((call) => call[0] === FILE_PREVIEW_COMMANDS.open).length;

    h.controller.markdownCapability()!.requestDocument("./nested/guide.md");

    const state = h.controller.getState();
    if (state.status !== "ready") throw new Error("expected ready");
    expect(state.notice).toEqual({ kind: "child-document-unsupported", relativePath: "./nested/guide.md" });
    const openCallsAfter = h.invoke.mock.calls.filter((call) => call[0] === FILE_PREVIEW_COMMANDS.open).length;
    expect(openCallsAfter).toBe(openCallsBefore);
  });

  it("only forwards http(s) anchors to the external browser", async () => {
    const h = harness();
    h.invoke.mockImplementation(async (command: string) => {
      if (command === FILE_PREVIEW_COMMANDS.open) return markdownPayload("handle-md");
      return null;
    });
    await h.controller.open(SOURCE, { ...REQUEST, path: "/tmp/readme.md" });

    h.controller.markdownCapability()!.openExternalUrl("https://example.com/doc");
    expect(h.openExternalUrl).toHaveBeenCalledWith("https://example.com/doc");

    h.openExternalUrl.mockClear();
    for (const hostile of ["javascript:alert(1)", "data:text/html,<script>", "file:///etc/passwd", "ferryx://x"]) {
      h.controller.markdownCapability()!.openExternalUrl(hostile);
    }
    expect(h.openExternalUrl).not.toHaveBeenCalled();
  });

  it("ignores renderer failures reported from a superseded generation", async () => {
    const h = harness();
    const handles = ["handle-1", "handle-2"];
    let index = 0;
    h.invoke.mockImplementation(async (command: string) => {
      if (command === FILE_PREVIEW_COMMANDS.open) return textPayload(handles[index++]!);
      return null;
    });

    await h.controller.open(SOURCE, REQUEST);
    const first = h.controller.getState();
    if (first.status !== "ready") throw new Error("expected ready");
    const staleGeneration = first.generation;
    await h.controller.open(SOURCE, { ...REQUEST, path: "/tmp/other.txt" });

    h.controller.reportFailure(staleGeneration, { reason: "UnsupportedFormat", message: "stale", details: null });
    expect(h.controller.getState().status).toBe("ready");

    const current = h.controller.getState();
    if (current.status !== "ready") throw new Error("expected ready");
    h.controller.reportFailure(current.generation, { reason: "UnsupportedFormat", message: "live", details: null });
    const after = h.controller.getState();
    if (after.status !== "failed") throw new Error("expected failed");
    expect(after.failure.message).toBe("live");
  });

  it("notifies subscribers on each state transition and stops after unsubscribe", async () => {
    const h = harness();
    h.invoke.mockImplementation(async (command: string) => {
      if (command === FILE_PREVIEW_COMMANDS.open) return textPayload("handle-sub");
      return null;
    });
    const listener = vi.fn();
    const unsubscribe = h.controller.subscribe(listener);

    await h.controller.open(SOURCE, REQUEST);
    expect(listener.mock.calls.length).toBeGreaterThanOrEqual(2);

    unsubscribe();
    const before = listener.mock.calls.length;
    await h.controller.close();
    expect(listener.mock.calls.length).toBe(before);
  });

  it("dispatches ferryx:open-file-preview with resolved document path when resolvedPath is present", async () => {
    const h = harness();
    h.invoke.mockImplementation(async (command: string) => {
      if (command === FILE_PREVIEW_COMMANDS.open) {
        return {
          ...markdownPayload("handle-md"),
          resolvedPath: "/repo/docs/a.md",
        };
      }
      return null;
    });
    await h.controller.open(SOURCE, { ...REQUEST, path: "/tmp/readme.md" });

    const openEvents: CustomEvent[] = [];
    const onOpen = (event: Event) => {
      openEvents.push(event as CustomEvent);
    };
    window.addEventListener("ferryx:open-file-preview", onOpen);
    try {
      h.controller.markdownCapability()!.requestDocument("b.md");

      expect(openEvents).toHaveLength(1);
      expect(openEvents[0]?.detail).toEqual({
        source: SOURCE,
        request: {
          path: "/repo/docs/b.md",
          backendSessionId: REQUEST.backendSessionId,
          line: null,
          col: null,
        },
      });
    } finally {
      window.removeEventListener("ferryx:open-file-preview", onOpen);
    }
  });

  it("opens streamed remote videos via cmd_remote_file_preview_open and downloads on openExternal/downloadRemote", async () => {
    const h = harness();
    h.invoke.mockImplementation(async (command: string, args: Record<string, unknown> = {}) => {
      if (command === "cmd_remote_file_preview_open") {
        return {
          handle: "stream-handle-1",
          displayName: "demo.mp4",
          kind: "video",
          byteLength: 42 * 1024 * 1024,
          encoding: null,
          mediaType: "video/mp4",
          mediaUrl: "http://127.0.0.1:45678/stream-handle-1",
          text: null,
          lineCount: null,
          target: null,
          resolvedPath: "/srv/recordings/demo.mp4",
        };
      }
      if (command === "cmd_remote_file_download") {
        return {
          localPath: args.destination === "downloads" ? "/Users/me/Downloads/demo.mp4" : "/cache/demo.mp4",
          remotePath: "/srv/recordings/demo.mp4",
          byteLength: 42 * 1024 * 1024,
        };
      }
      return null;
    });

    await h.controller.open(
      { ...SOURCE, workspaceId: "daemon:host-1:proj" },
      {
        path: "recordings/demo.mp4",
        backendSessionId: "daemon-session:1",
        line: null,
        col: null,
        remote: {
          workspaceId: "daemon:host-1:proj",
          path: "recordings/demo.mp4",
          cwd: "/srv",
          sessionId: "daemon-session:1",
          streamed: true,
        },
      },
    );

    expect(h.invoke).toHaveBeenCalledWith(
      "cmd_remote_file_preview_open",
      expect.objectContaining({
        workspaceId: "daemon:host-1:proj",
        path: "recordings/demo.mp4",
        cwd: "/srv",
        sessionId: null,
      }),
    );
    expect(h.controller.getState()).toMatchObject({
      status: "ready",
      payload: { kind: "video", mediaUrl: "http://127.0.0.1:45678/stream-handle-1" },
    });

    await h.controller.openExternal();
    expect(h.invoke).toHaveBeenCalledWith("cmd_remote_file_download", {
      workspaceId: "daemon:host-1:proj",
      path: "/srv/recordings/demo.mp4",
      cwd: null,
      sessionId: null,
      destination: "cache",
    });
    expect(h.openExternalFile).toHaveBeenCalledWith(
      expect.objectContaining({ path: "/cache/demo.mp4" }),
    );

    const saved = await h.controller.downloadRemote?.();
    expect(saved).toEqual({
      localPath: "/Users/me/Downloads/demo.mp4",
      remotePath: "/srv/recordings/demo.mp4",
      byteLength: 42 * 1024 * 1024,
    });
  });

  it("retains streamed request metadata when escalated stream open fails with TooLarge and maps remoteFileMissing", async () => {
    const h = harness();
    h.invoke.mockImplementation(async (command: string) => {
      if (command === "cmd_paired_file_fetch") {
        throw { code: "PAYLOAD_TOO_LARGE", details: { reason: "remoteFileTooLarge" } };
      }
      if (command === "cmd_remote_file_preview_open") {
        throw {
          code: "INVALID_ARGUMENT",
          message: "too large",
          details: { reason: "TooLarge", byteLength: 50 * 1024 * 1024, limit: 2 * 1024 * 1024 },
        };
      }
      if (command === "cmd_remote_file_download") {
        return { localPath: "/Users/me/Downloads/huge.log", remotePath: "/srv/huge.log", byteLength: 50 * 1024 * 1024 };
      }
      return null;
    });

    await h.controller.open(
      { ...SOURCE, workspaceId: "daemon:host-1:proj" },
      {
        path: "/cache/stale.log",
        backendSessionId: "daemon-session:1",
        line: null,
        col: null,
        remote: {
          workspaceId: "daemon:host-1:proj",
          path: "/srv/huge.log",
          sessionId: "daemon-session:1",
        },
      },
    );

    const failed = h.controller.getState();
    expect(failed.status).toBe("failed");
    if (failed.status !== "failed") throw new Error("expected failed");
    expect(failed.request.path).toBe("/srv/huge.log");
    expect(failed.request.remote?.streamed).toBe(true);
    expect(failed.failure.reason).toBe("TooLarge");

    const downloaded = await h.controller.downloadRemote?.();
    expect(downloaded?.localPath).toBe("/Users/me/Downloads/huge.log");

    // Verify remoteFileMissing maps to MissingFile so failure UI suppresses Download CTA.
    const missing = toFilePreviewFailure(
      { code: "NOT_FOUND", message: "missing", details: { reason: "remoteFileMissing" } },
      "fallback",
    );
    expect(missing.reason).toBe("MissingFile");
  });
});
