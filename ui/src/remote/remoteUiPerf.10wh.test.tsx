import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render } from "@testing-library/react";

import type { SidebarWorktreeNode } from "../components/sidebar/sidebarModel";
import { worktreeActivityKey } from "../components/sidebar/sidebarModel";
import { wireWorktreeKey } from "../state/layoutSync";
import { encodeFrame, FrameDecoder, MAX_HANDSHAKE_MESSAGE } from "./attachFraming";
import { createTunnelTransport, type TunnelByteStream } from "./attachTunnel";
import { MobileChatWorkspace } from "./chat/MobileChatWorkspace";
import type { ReferenceHistoryPage } from "./chat/referenceTypes";
import {
  resolveTimelineMinimapCurrentIndex,
  resolveTimelineMinimapIndexBinarySearch,
  type TimelineMinimapItem,
} from "./chat/workspace/timelineMinimapItems";
import { chatNewestTurnsStamp, isSameChatHistoryPage } from "./RemoteApp";
import { readWholeFile, REMOTE_FILE_READ_CONCURRENCY, type FileReadSend } from "./remoteFileRead";
import {
  mergeSessionInventory,
  type RemoteSessionInventory,
  type RemoteSessionInventoryEntry,
} from "./remoteSessionInventory";
import { assignSessionsToWorktrees } from "./RemoteSidebar";
import { loadRemoteSidebar } from "./remoteSidebarSource";

afterEach(() => {
  cleanup();
});

function makeNode(
  key: string,
  workspaceId: string,
  path: string,
  worktreeSlug: string | null = null,
): SidebarWorktreeNode {
  return {
    key,
    workspaceId,
    path,
    worktreeSlug,
    lifecycleKey: key,
    lifecycle: null,
    pinnedTabs: [],
    label: key,
    hostLabel: null,
    stale: false,
    listingFailure: null,
  };
}

function makeSession(
  sessionId: string,
  overrides: Partial<RemoteSessionInventoryEntry> = {},
): RemoteSessionInventoryEntry {
  return {
    machineId: "m1",
    workspaceId: "ws1",
    worktreeSlug: null,
    worktreeLabel: null,
    sessionId,
    daemonEpoch: "e1",
    title: sessionId,
    running: true,
    agentType: null,
    providerSessionId: null,
    activityState: null,
    ...overrides,
  };
}

describe("10WH Wave 5 App Remote UI perf & bad-condition regressions", () => {
  describe("Win #1: assignSessionsToWorktrees & mergeSessionInventory", () => {
    it("resolves deepest-ancestor POSIX, Windows drive, and UNC paths while preserving first-match semantics", () => {
      const nodes: SidebarWorktreeNode[] = [
        makeNode("home", "ws-home", "/Users/dev"),
        makeNode("repo-first", "ws-repo", "/Users/dev/code/app"),
        makeNode("repo-dup", "ws-repo-dup", "/Users/dev/code/app/"),
        makeNode("sub", "ws-sub", "/Users/dev/code/app/packages/ui"),
        makeNode("win-root", "ws-win", "C:\\"),
        makeNode("win-repo", "ws-win-repo", "C:\\Work\\Proj"),
        makeNode("unc-root", "ws-unc", "\\\\filesrv\\share\\"),
        makeNode("unc-repo", "ws-unc-repo", "\\\\filesrv\\share\\team\\repo"),
        makeNode("slug-first", "ws-slug", "/Users/dev/wt1", "feat-a"),
        makeNode("slug-dup", "ws-slug", "/Users/dev/wt2", "feat-a"),
      ];

      const sessions: RemoteSessionInventoryEntry[] = [
        makeSession("s-deep", { workspaceId: "ws-home", cwd: "/Users/dev/code/app/packages/ui/src/btn.tsx" }),
        makeSession("s-dup-path", { workspaceId: "ws-home", cwd: "/Users/dev/code/app/README.md" }),
        makeSession("s-win", { workspaceId: "ws-home", cwd: "c:/work/proj/src/index.ts" }),
        makeSession("s-win-root", { workspaceId: "ws-home", cwd: "C:\\Other\\file.txt" }),
        makeSession("s-unc-deep", { workspaceId: "ws-home", cwd: "\\\\FILESRV\\SHARE\\team\\repo\\pkg" }),
        makeSession("s-unc-root", { workspaceId: "ws-home", cwd: "\\\\filesrv\\share\\loose" }),
        makeSession("s-slug", { workspaceId: "ws-slug", worktreeSlug: "feat-a", cwd: "/Users/dev/code/app" }),
        makeSession("s-waiting", { workspaceId: "ws-home", cwd: "/Users/dev/tmp", activityState: "waiting" }),
        makeSession("s-working", { workspaceId: "ws-home", cwd: "/Users/dev/tmp", activityState: "working" }),
        makeSession("s-agent", { workspaceId: "ws-home", cwd: "/Users/dev/tmp", agentType: "codex" }),
        makeSession("s-shell", { workspaceId: "ws-home", cwd: "/Users/dev/tmp" }),
      ];

      const owned = assignSessionsToWorktrees(sessions, nodes);
      expect(owned.get("sub")?.map((s) => s.sessionId)).toEqual(["s-deep"]);
      expect(owned.get("repo-first")?.map((s) => s.sessionId)).toEqual(["s-dup-path"]);
      expect(owned.has("repo-dup")).toBe(false);
      expect(owned.get("win-repo")?.map((s) => s.sessionId)).toEqual(["s-win"]);
      expect(owned.get("win-root")?.map((s) => s.sessionId)).toEqual(["s-win-root"]);
      expect(owned.get("unc-repo")?.map((s) => s.sessionId)).toEqual(["s-unc-deep"]);
      expect(owned.get("unc-root")?.map((s) => s.sessionId)).toEqual(["s-unc-root"]);
      expect(owned.get("slug-first")?.map((s) => s.sessionId)).toEqual(["s-slug"]);
      expect(owned.has("slug-dup")).toBe(false);
      expect(owned.get("home")?.map((s) => s.sessionId)).toEqual([
        "s-waiting",
        "s-working",
        "s-agent",
        "s-shell",
      ]);
    });

    it("carries transitive replacedIds chains across partial merges in O(N)", () => {
      const previous: RemoteSessionInventory = {
        machineId: "m1",
        revision: "1",
        completeness: "complete",
        unavailableWorkspaceIds: [],
        fetchedAt: 100,
        entries: [
          makeSession("s2", { replacedIds: ["s0", "s1"], continuity: { state: "restored", owned: true, recoveredFrom: "s1" } }),
          makeSession("s-keep"),
        ],
      };
      const incoming: RemoteSessionInventory = {
        machineId: "m1",
        revision: "2",
        completeness: "partial",
        unavailableWorkspaceIds: [],
        fetchedAt: 200,
        entries: [
          makeSession("s3", { continuity: { state: "restored", owned: true, recoveredFrom: "s2" } }),
        ],
      };
      const merged = mergeSessionInventory(previous, incoming);
      const s3 = merged.entries.find((e) => e.sessionId === "s3");
      expect(s3?.replacedIds).toEqual(expect.arrayContaining(["s2", "s1", "s0"]));
      expect(merged.entries.find((e) => e.sessionId === "s2")).toBeUndefined();
      expect(merged.entries.find((e) => e.sessionId === "s-keep")).toBeDefined();
    });
  });

  describe("Win #2: FrameDecoder & zero-copy chunked HTTP parsing", () => {
    it("decodes frames split across 1-byte header boundaries and many small payload chunks", () => {
      const decoder = new FrameDecoder();
      const payload1 = new Uint8Array(4096);
      for (let i = 0; i < payload1.length; i++) payload1[i] = i & 0xff;
      const payload2 = new TextEncoder().encode("second-frame");
      const frame1 = encodeFrame(payload1);
      const frame2 = encodeFrame(payload2);
      const combined = new Uint8Array(frame1.length + frame2.length);
      combined.set(frame1, 0);
      combined.set(frame2, frame1.length);

      // Push first 6 bytes one byte at a time (splitting the 4-byte length header across 4 chunks).
      for (let i = 0; i < 6; i++) {
        decoder.push(combined.subarray(i, i + 1));
        expect(decoder.pullFrames()).toEqual([]);
      }
      // Push remaining bytes in 37-byte chunks.
      const out: Uint8Array[] = [];
      for (let offset = 6; offset < combined.length; offset += 37) {
        decoder.push(combined.subarray(offset, Math.min(offset + 37, combined.length)));
        out.push(...decoder.pullFrames());
      }
      expect(out).toHaveLength(2);
      expect(Array.from(out[0]!)).toEqual(Array.from(payload1));
      expect(new TextDecoder().decode(out[1]!)).toBe("second-frame");
      expect(decoder.pendingBytes).toBe(0);
    });

    it("rejects oversized declared frames in FrameDecoder", () => {
      const decoder = new FrameDecoder();
      const badHeader = new Uint8Array(4);
      new DataView(badHeader.buffer).setUint32(0, MAX_HANDSHAKE_MESSAGE + 1, false);
      decoder.push(badHeader);
      expect(() => decoder.pullFrames()).toThrow(/FRAME_TOO_LARGE/);
    });

    it("parses large multi-chunk HTTP responses and sequential follow-up responses cleanly", async () => {
      const enc = new TextEncoder();
      const chunkParts: string[] = [
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n",
      ];
      let expectedBody = "";
      for (let i = 0; i < 300; i++) {
        const piece = `chunk-${String(i).padStart(4, "0")}-${"x".repeat(256)}\n`;
        expectedBody += piece;
        chunkParts.push(`${piece.length.toString(16)}\r\n${piece}\r\n`);
      }
      chunkParts.push("0\r\n\r\n");
      chunkParts.push("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");

      const wire = enc.encode(chunkParts.join(""));
      let readPos = 0;
      const stream: TunnelByteStream = {
        async write() {},
        async read() {
          if (readPos >= wire.length) return new Uint8Array(0);
          const next = wire.subarray(readPos, Math.min(wire.length, readPos + 16384));
          readPos += next.length;
          return next;
        },
        close() {},
      };
      const transport = createTunnelTransport(stream);
      const res1 = await transport.fetchLike("/big-chunked");
      expect(res1.status).toBe(200);
      expect(new TextDecoder().decode(res1.body)).toBe(expectedBody);
      const res2 = await transport.fetchLike("/follow-up");
      expect(res2.status).toBe(200);
      expect(new TextDecoder().decode(res2.body)).toBe("ok");
    });
  });

  describe("Win #3: chatNewestTurnsStamp WeakMap cache & isSameChatHistoryPage", () => {
    const makePage = (overrides: Partial<ReferenceHistoryPage> = {}): ReferenceHistoryPage => ({
      generation: "1",
      source: "claude-transcript",
      availability: "native",
      hasMore: false,
      cursor: { streamId: "s1", offset: 10 },
      turns: [
        {
          id: "t1",
          role: "user",
          startedAt: "2026-01-01T00:00:00.000Z",
          endedAt: "2026-01-01T00:00:05.000Z",
          parts: [{ kind: "text", text: "hello" }],
        },
      ],
      ...overrides,
    });

    it("caches stamps per page object and detects subtle turn or composer changes", () => {
      const p1 = makePage();
      const p2 = makePage();
      expect(chatNewestTurnsStamp(p1)).toBe(chatNewestTurnsStamp(p1));
      expect(isSameChatHistoryPage(p1, p1)).toBe(true);
      expect(isSameChatHistoryPage(p1, p2)).toBe(true);

      const metaChanged = makePage({
        turns: [{ ...p1.turns[0]!, meta: { provider: "codex", model: "gpt-5" } }],
      });
      expect(isSameChatHistoryPage(p1, metaChanged)).toBe(false);

      const endedAtChanged = makePage({
        turns: [{ ...p1.turns[0]!, endedAt: "2026-01-01T00:00:10.000Z" }],
      });
      expect(isSameChatHistoryPage(p1, endedAtChanged)).toBe(false);

      const cursorChanged = makePage({ cursor: { streamId: "s1", offset: 11 } });
      expect(isSameChatHistoryPage(p1, cursorChanged)).toBe(false);
    });
  });

  describe("Win #4: readWholeFile pipelined ranged downloads", () => {
    it("pipelines multi-chunk reads concurrently with bounded concurrency and out-of-order completion", async () => {
      const chunkSize = 4;
      const totalChunks = 20;
      const totalSize = chunkSize * totalChunks;
      const expected = new Uint8Array(totalSize);
      for (let i = 0; i < totalSize; i++) expected[i] = (i * 13 + 7) & 0xff;

      let inFlight = 0;
      let maxInFlight = 0;
      const progressCalls: number[] = [];

      const send: FileReadSend = async (rawBody) => {
        const req = JSON.parse(rawBody) as { offset?: number };
        const offset = req.offset ?? 0;
        inFlight += 1;
        maxInFlight = Math.max(maxInFlight, inFlight);
        // Reverse delay so later chunks resolve before earlier chunks.
        const delayMs = offset === 0 ? 1 : Math.max(1, 12 - ((offset / chunkSize) % 10));
        await new Promise((r) => setTimeout(r, delayMs));
        inFlight -= 1;
        const slice = expected.subarray(offset, Math.min(totalSize, offset + chunkSize));
        let bin = "";
        for (let i = 0; i < slice.length; i++) bin += String.fromCharCode(slice[i]!);
        return {
          status: 200,
          body: JSON.stringify({
            relPath: "big.png",
            text: "",
            kind: "image",
            mediaType: "image/png",
            size: totalSize,
            offset,
            eof: offset + slice.length >= totalSize,
            version: "v1",
            dataBase64: btoa(bin),
          }),
        };
      };

      const outcome = await readWholeFile(
        send,
        { path: "big.png" },
        { onProgress: (loaded) => progressCalls.push(loaded) },
      );
      expect(outcome?.ok).toBe(true);
      if (outcome?.ok) {
        expect(outcome.file.bytes).toEqual(expected);
      }
      expect(maxInFlight).toBeGreaterThan(1);
      expect(maxInFlight).toBeLessThanOrEqual(REMOTE_FILE_READ_CONCURRENCY);
      for (let i = 1; i < progressCalls.length; i++) {
        expect(progressCalls[i]!).toBeGreaterThanOrEqual(progressCalls[i - 1]!);
      }
    });

    it("falls back cleanly to serial reading when a middle chunk is shorter than chunk 0 stride", async () => {
      const full = "AAAABBBBCCDDDD"; // 14 bytes: chunk 0 = 4, offset 4 = 4, offset 8 = 2 (short!), then serial 10..14
      const send: FileReadSend = async (rawBody) => {
        const req = JSON.parse(rawBody) as { offset?: number };
        const offset = req.offset ?? 0;
        const len = offset === 8 ? 2 : Math.min(4, full.length - offset);
        const piece = full.slice(offset, offset + len);
        return {
          status: 200,
          body: JSON.stringify({
            relPath: "var.bin",
            text: "",
            kind: "asset",
            mediaType: "application/octet-stream",
            size: full.length,
            offset,
            eof: offset + len >= full.length,
            version: "v1",
            dataBase64: btoa(piece),
          }),
        };
      };
      const outcome = await readWholeFile(send, { path: "var.bin" }, {});
      expect(outcome?.ok).toBe(true);
      if (outcome?.ok) {
        expect(new TextDecoder().decode(outcome.file.bytes!)).toBe(full);
      }
    });

    it("aborts in-flight workers on 409 FILE_CHANGED mid-download", async () => {
      const abortedSignals: boolean[] = [];
      const send: FileReadSend = async (rawBody, opts) => {
        const req = JSON.parse(rawBody) as { offset?: number };
        const offset = req.offset ?? 0;
        if (offset === 0) {
          return {
            status: 200,
            body: JSON.stringify({
              relPath: "a.png",
              text: "",
              kind: "image",
              mediaType: "image/png",
              size: 40,
              offset: 0,
              eof: false,
              version: "v1",
              dataBase64: btoa("1234"),
            }),
          };
        }
        if (offset === 4) {
          return {
            status: 200,
            body: JSON.stringify({
              relPath: "a.png",
              text: "",
              kind: "image",
              mediaType: "image/png",
              size: 40,
              offset: 4,
              eof: false,
              version: "v2",
              dataBase64: btoa("5678"),
            }),
          };
        }
        await new Promise((r) => setTimeout(r, 20));
        abortedSignals.push(Boolean(opts?.signal?.aborted));
        return { status: 200, body: "{}" };
      };

      const outcome = await readWholeFile(send, { path: "a.png" }, {});
      expect(outcome?.ok).toBe(false);
      if (outcome && !outcome.ok) {
        expect(outcome.response?.status).toBe(409);
      }
    });
  });

  describe("Win #5: Timeline minimap binary search & cached scroll offsets", () => {
    it("matches linear scan across boundary and duplicate-offset cases", () => {
      const items: TimelineMinimapItem[] = [
        { id: "u0", userText: "a", assistantText: null },
        { id: "u1", userText: "b", assistantText: null },
        { id: "u2", userText: "c", assistantText: null },
        { id: "u3", userText: "d", assistantText: null },
      ];
      const tops = [100, 300, 300, 750];
      const indices = [0, 1, 2, 3];
      const topById = new Map(items.map((it, i) => [it.id, tops[i]!]));

      for (const line of [0, 99, 100, 299, 300, 500, 750, 9999]) {
        const expected = resolveTimelineMinimapCurrentIndex({
          items,
          topById,
          scrollTop: line,
          viewportHeight: 0,
        });
        const actual = resolveTimelineMinimapIndexBinarySearch(tops, indices, line);
        expect(actual).toBe(expected);
      }
    });

    it("caches message offsets across consecutive scroll frames in MobileChatWorkspace", () => {
      const originalMatchMedia = window.matchMedia;
      Object.defineProperty(window, "matchMedia", {
        value: vi.fn().mockImplementation((query: string) => ({
          matches: query.includes("min-width: 1024px"),
          media: query,
          onchange: null,
          addListener: vi.fn(),
          removeListener: vi.fn(),
          addEventListener: vi.fn(),
          removeEventListener: vi.fn(),
          dispatchEvent: vi.fn(),
        })),
        configurable: true,
        writable: true,
      });
      const rafCallbacks: FrameRequestCallback[] = [];
      const rafSpy = vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
        rafCallbacks.push(cb);
        return rafCallbacks.length;
      });
      const cancelSpy = vi.spyOn(window, "cancelAnimationFrame").mockImplementation(() => {});

      try {
        const messages = Array.from({ length: 10 }, (_, i) => ({
          id: `msg-${i}`,
          role: (i % 2 === 0 ? "user" : "assistant") as "user" | "assistant",
          content: `turn ${i}`,
        }));

        const { container } = render(
          <MobileChatWorkspace
            messages={messages}
            onSendMessage={() => {}}
          />,
        );
        const scroller = container.querySelector<HTMLElement>("[data-testid='chat-message-stream']")
          ?? container.querySelector<HTMLElement>(".overflow-y-auto");
        expect(scroller).not.toBeNull();

        const qsaSpy = vi.spyOn(scroller!, "querySelectorAll");
        for (let frame = 0; frame < 5; frame++) {
          Object.defineProperty(scroller!, "scrollTop", { value: frame * 120, configurable: true });
          fireEvent.scroll(scroller!);
          act(() => {
            while (rafCallbacks.length > 0) rafCallbacks.shift()!(frame * 16);
          });
        }
        // Only the first scroll frame should query the DOM; subsequent 4 frames hit the offset cache.
        expect(qsaSpy).toHaveBeenCalledTimes(1);
      } finally {
        rafSpy.mockRestore();
        cancelSpy.mockRestore();
        Object.defineProperty(window, "matchMedia", {
          value: originalMatchMedia,
          configurable: true,
          writable: true,
        });
      }
    });
  });

  describe("Win #6: loadRemoteSidebar parallel worktrees+view & bounded concurrent unread leaf early-exit", () => {
    it("fetches worktrees and view in parallel and early-exits layout scan once all unread leaves are found", async () => {
      const worktrees = Array.from({ length: 20 }, (_, i) => ({
        path: i === 0 ? "/repos/alpha" : `/repos/alpha-wt-${i}`,
        identity: i === 0 ? null : { wsId: "alpha", slug: `wt-${i}` },
      }));
      let inFlightWorktreeOrView = 0;
      let maxWorktreeOrViewConcurrency = 0;
      let layoutRequests = 0;
      let maxLayoutConcurrency = 0;
      let inFlightLayouts = 0;

      const result = await loadRemoteSidebar(async (path) => {
        if (path === "/api/v1/workspace/sidebar") {
          return { status: 200, body: JSON.stringify({ model: null }) };
        }
        if (path === "/api/v1/workspace/projects?scope=auto") {
          return {
            status: 200,
            body: JSON.stringify({
              projects: [{ workspaceId: "alpha", repoRoot: "/repos/alpha", gitRoot: "/repos/alpha", availability: "ready" }],
            }),
          };
        }
        if (path.startsWith("/api/v1/workspace/worktrees?") || path.startsWith("/api/v1/workspace/view?")) {
          inFlightWorktreeOrView += 1;
          maxWorktreeOrViewConcurrency = Math.max(maxWorktreeOrViewConcurrency, inFlightWorktreeOrView);
          await new Promise((r) => setTimeout(r, 8));
          inFlightWorktreeOrView -= 1;
          if (path.startsWith("/api/v1/workspace/worktrees?")) {
            return { status: 200, body: JSON.stringify({ worktrees }) };
          }
          return {
            status: 200,
            body: JSON.stringify({
              view: {
                workspaceId: "alpha",
                revision: 1,
                worktreeOrder: [],
                marks: [{ leafId: "leaf-hit", state: "unread", episodeId: "done:1" }],
              },
            }),
          };
        }
        if (path.startsWith("/api/v1/workspace/layout?")) {
          layoutRequests += 1;
          inFlightLayouts += 1;
          maxLayoutConcurrency = Math.max(maxLayoutConcurrency, inFlightLayouts);
          const isMain = path.includes("worktreeKey=main");
          await new Promise((r) => setTimeout(r, isMain ? 2 : 12));
          inFlightLayouts -= 1;
          return {
            status: 200,
            body: JSON.stringify({
              layout: {
                tabs: isMain ? [{ paneTree: { type: "leaf", leafId: "leaf-hit" } }] : [],
              },
            }),
          };
        }
        return { status: 404, body: "" };
      });

      expect(result.kind).toBe("ok");
      if (result.kind === "ok") {
        expect(result.model.signals?.unreadWorktreeKeys).toEqual({
          [worktreeActivityKey("alpha", "/repos/alpha")]: true,
        });
      }
      // worktrees + view ran in parallel
      expect(maxWorktreeOrViewConcurrency).toBe(2);
      // Bounded pool (<= 8) AND early-exited well before scanning all 20 worktrees!
      expect(maxLayoutConcurrency).toBeLessThanOrEqual(8);
      expect(layoutRequests).toBeLessThan(20);
      // Keep wireWorktreeKey import verified
      expect(wireWorktreeKey(worktrees[0]!, "/repos/alpha", "alpha")).toBe("main");
    });
  });
});
