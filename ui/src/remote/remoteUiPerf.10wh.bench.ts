/**
 * 10WH Wave 5 App Remote UI benchmark suite.
 * Run with: /Users/indo/.bun/bin/bun run src/remote/remoteUiPerf.10wh.bench.ts
 */
import type { SidebarWorktreeNode } from "../components/sidebar/sidebarModel";
import { decodeFrames, encodeFrame, FrameDecoder } from "./attachFraming";
import { createTunnelTransport, type TunnelByteStream } from "./attachTunnel";
import type { ReferenceHistoryPage } from "./chat/referenceTypes";
import {
  resolveTimelineMinimapCurrentIndex,
  resolveTimelineMinimapIndexBinarySearch,
  type TimelineMinimapItem,
} from "./chat/workspace/timelineMinimapItems";
import { chatNewestTurnsStamp, isSameChatHistoryPage } from "./RemoteApp";
import { readWholeFile, type FileReadSend } from "./remoteFileRead";
import {
  isAbsoluteRemotePath,
  isListedPane,
  isPathWithinWorktree,
  mergeSessionInventory,
  normalizeRemotePath,
  type RemoteSessionInventory,
  type RemoteSessionInventoryEntry,
} from "./remoteSessionInventory";
import { assignSessionsToWorktrees } from "./worktreeSessions";
import { loadRemoteSidebar } from "./remoteSidebarSource";

function fmt(ms: number): string {
  return `${ms.toFixed(2)}ms`;
}

function ratio(beforeMs: number, afterMs: number): string {
  return `${(beforeMs / Math.max(afterMs, 0.001)).toFixed(1)}x`;
}

// --- Win #1A: assignSessionsToWorktrees (O(S*W) baseline vs O(W + S*depth) after) ---
function assignSessionsBaseline(
  sessions: readonly RemoteSessionInventoryEntry[],
  nodes: readonly SidebarWorktreeNode[],
): Map<string, RemoteSessionInventoryEntry[]> {
  const owned = new Map<string, RemoteSessionInventoryEntry[]>();
  const rows = nodes.map((node) => ({ node, path: normalizeRemotePath(node.path) }));
  const ownRow = (entry: RemoteSessionInventoryEntry) =>
    rows.find(({ node }) => node.workspaceId === entry.workspaceId && node.worktreeSlug === (entry.worktreeSlug ?? null));
  for (const entry of sessions) {
    if (!isListedPane(entry)) continue;
    let owner = entry.worktreeSlug !== null ? ownRow(entry) : undefined;
    if (!owner && isAbsoluteRemotePath(entry.cwd)) {
      for (const row of rows) {
        if (row.path && isPathWithinWorktree(entry.cwd, row.path) && (!owner?.path || row.path.length > owner.path.length)) {
          owner = row;
        }
      }
    }
    owner ??= ownRow(entry);
    if (!owner) continue;
    const list = owned.get(owner.node.key) ?? [];
    list.push(entry);
    owned.set(owner.node.key, list);
  }
  return owned;
}

// --- Win #1B: mergeSessionInventory replacedBy O(N^2) baseline ---
function mergeReplacedBaseline(
  previous: RemoteSessionInventory,
  incoming: RemoteSessionInventory,
): number {
  const replacedBy = (entry: RemoteSessionInventoryEntry): string[] => {
    const from = entry.continuity?.recoveredFrom;
    const known = previous.entries
      .filter((before) => before.sessionId === entry.sessionId || before.sessionId === from)
      .flatMap((before) => [
        ...(before.replacedIds ?? []),
        ...(before.continuity?.recoveredFrom ? [before.continuity.recoveredFrom] : []),
      ]);
    return [...new Set([...(from ? [from] : []), ...known])].filter((id) => id !== entry.sessionId);
  };
  let total = 0;
  for (const entry of incoming.entries) total += replacedBy(entry).length;
  return total;
}

// --- Win #2B: Noise RX quadratic concat+decodeFrames baseline ---
function concatBytes(a: Uint8Array, b: Uint8Array): Uint8Array {
  const out = new Uint8Array(a.length + b.length);
  out.set(a, 0);
  out.set(b, a.length);
  return out;
}

function rxBaseline(chunks: readonly Uint8Array[]): number {
  let rxBuffer: Uint8Array = new Uint8Array(0);
  let count = 0;
  for (const raw of chunks) {
    rxBuffer = concatBytes(rxBuffer, raw);
    const { messages, rest } = decodeFrames(rxBuffer);
    rxBuffer = new Uint8Array(rest);
    count += messages.length;
  }
  return count;
}

function rxAfter(chunks: readonly Uint8Array[]): number {
  const decoder = new FrameDecoder();
  let count = 0;
  for (const raw of chunks) {
    decoder.push(raw);
    count += decoder.pullFrames().length;
  }
  return count;
}

async function main() {
  // 1A: assignSessionsToWorktrees (1000 worktrees x 400 sessions)
  const nodes: SidebarWorktreeNode[] = Array.from({ length: 1000 }, (_, i) => ({
    key: `ws-${i}:wt`,
    workspaceId: `ws-${i}`,
    path: `/Users/dev/repos/org-${i % 20}/project-${i}/wt`,
    worktreeSlug: null,
    lifecycleKey: `ws-${i}:wt`,
    lifecycle: null,
    pinnedTabs: [],
    label: `wt-${i}`,
    hostLabel: null,
    stale: false,
    listingFailure: null,
  }));
  const sessions: RemoteSessionInventoryEntry[] = Array.from({ length: 400 }, (_, i) => ({
    machineId: "m1",
    workspaceId: `ws-${i % 1000}`,
    worktreeSlug: null,
    worktreeLabel: null,
    cwd: `/Users/dev/repos/org-${(i * 3) % 20}/project-${(i * 3) % 1000}/wt/packages/app/src`,
    sessionId: `s-${i}`,
    daemonEpoch: "e1",
    title: `s-${i}`,
    running: true,
    agentType: "codex",
    providerSessionId: null,
    activityState: null,
  }));

  const t1aB0 = performance.now();
  for (let r = 0; r < 5; r++) assignSessionsBaseline(sessions, nodes);
  const t1aBefore = (performance.now() - t1aB0) / 5;

  const t1aA0 = performance.now();
  for (let r = 0; r < 5; r++) assignSessionsToWorktrees(sessions, nodes);
  const t1aAfter = (performance.now() - t1aA0) / 5;
  console.log(`10WH_BENCH win1a_assignSessionsToWorktrees before=${fmt(t1aBefore)} after=${fmt(t1aAfter)} speedup=${ratio(t1aBefore, t1aAfter)}`);

  // 1B: mergeSessionInventory (2000 x 2000)
  const invEntries: RemoteSessionInventoryEntry[] = Array.from({ length: 2000 }, (_, i) => ({
    machineId: "m1",
    workspaceId: `ws-${i % 50}`,
    worktreeSlug: null,
    worktreeLabel: null,
    sessionId: `sess-${i}`,
    daemonEpoch: "e1",
    title: `sess-${i}`,
    running: true,
    agentType: null,
    providerSessionId: null,
    activityState: null,
  }));
  const prevInv: RemoteSessionInventory = {
    machineId: "m1",
    revision: "1",
    completeness: "complete",
    entries: invEntries,
    unavailableWorkspaceIds: [],
    fetchedAt: 1,
  };
  const nextInv: RemoteSessionInventory = { ...prevInv, revision: "2", fetchedAt: 2 };

  const t1bB0 = performance.now();
  mergeReplacedBaseline(prevInv, nextInv);
  const t1bBefore = performance.now() - t1bB0;

  const t1bA0 = performance.now();
  mergeSessionInventory(prevInv, nextInv);
  const t1bAfter = performance.now() - t1bA0;
  console.log(`10WH_BENCH win1b_mergeSessionInventory before=${fmt(t1bBefore)} after=${fmt(t1bAfter)} speedup=${ratio(t1bBefore, t1bAfter)}`);

  // 2A: Chunked HTTP response parsing (1000 chunks of 1 KiB)
  const enc = new TextEncoder();
  const httpParts = ["HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n"];
  const bodyChunk = "a".repeat(1024);
  for (let i = 0; i < 1000; i++) httpParts.push(`400\r\n${bodyChunk}\r\n`);
  httpParts.push("0\r\n\r\n");
  const httpWire = enc.encode(httpParts.join(""));

  const t2aA0 = performance.now();
  let pos = 0;
  const stream: TunnelByteStream = {
    async write() {},
    async read() {
      if (pos >= httpWire.length) return new Uint8Array(0);
      const out = httpWire.subarray(pos, Math.min(httpWire.length, pos + 65536));
      pos += out.length;
      return out;
    },
    close() {},
  };
  const transport = createTunnelTransport(stream);
  const res = await transport.fetchLike("/bench-chunked");
  const t2aAfter = performance.now() - t2aA0;
  console.log(`10WH_BENCH win2a_chunkedHttp_1000x1KiB bytes=${res.body.length} after=${fmt(t2aAfter)}`);

  // 2B: Noise RX accumulator (4 frames x 60 KiB delivered in 256-byte chunks = ~960 chunks)
  const framePayload = new Uint8Array(60 * 1024);
  const oneFrame = encodeFrame(framePayload);
  const rxChunks: Uint8Array[] = [];
  for (let f = 0; f < 4; f++) {
    for (let o = 0; o < oneFrame.length; o += 256) {
      rxChunks.push(oneFrame.subarray(o, Math.min(oneFrame.length, o + 256)));
    }
  }
  const t2bB0 = performance.now();
  rxBaseline(rxChunks);
  const t2bBefore = performance.now() - t2bB0;

  const t2bA0 = performance.now();
  rxAfter(rxChunks);
  const t2bAfter = performance.now() - t2bA0;
  console.log(`10WH_BENCH win2b_noiseRxAccumulator before=${fmt(t2bBefore)} after=${fmt(t2bAfter)} speedup=${ratio(t2bBefore, t2bAfter)}`);

  // 3: Idle chat poll stamp check (200 turns, 50 idle polls)
  const page: ReferenceHistoryPage = {
    generation: "1",
    source: "claude-transcript",
    availability: "native",
    hasMore: false,
    cursor: { streamId: "s1", offset: 200 },
    turns: Array.from({ length: 200 }, (_, i) => ({
      id: `turn-${i}`,
      role: i % 2 === 0 ? "user" : "assistant",
      startedAt: new Date(1_700_000_000_000 + i * 10_000).toISOString(),
      endedAt: new Date(1_700_000_005_000 + i * 10_000).toISOString(),
      parts: [{ kind: "text", text: `Message ${i}: ${"lorem ipsum ".repeat(20)}` }],
    })),
  };
  const uncachedStamp = (p: ReferenceHistoryPage) =>
    p.turns.map((t) => `${t.id ?? ""}\0${JSON.stringify(t.parts)}\0${JSON.stringify(t.meta ?? null)}`).join("\n");

  const t3B0 = performance.now();
  for (let i = 0; i < 50; i++) {
    uncachedStamp(page);
    uncachedStamp(page);
  }
  const t3Before = performance.now() - t3B0;

  chatNewestTurnsStamp(page); // warm cache
  const t3A0 = performance.now();
  for (let i = 0; i < 50; i++) {
    isSameChatHistoryPage(page, page);
  }
  const t3After = performance.now() - t3A0;
  console.log(`10WH_BENCH win3_idleChatPoll_50x200turns before=${fmt(t3Before)} after=${fmt(t3After)} speedup=${ratio(t3Before, t3After)}`);

  // 4: Ranged file download (24 chunks x 10ms simulated WAN RTT)
  const chunkLen = 1024;
  const numChunks = 24;
  const totalBytes = chunkLen * numChunks;
  const fakeChunk = "A".repeat(chunkLen);
  const b64 = btoa(fakeChunk);
  const wanSend: FileReadSend = async (rawBody) => {
    const req = JSON.parse(rawBody) as { offset?: number };
    const offset = req.offset ?? 0;
    await new Promise((r) => setTimeout(r, 10));
    return {
      status: 200,
      body: JSON.stringify({
        relPath: "wan.bin",
        text: "",
        kind: "asset",
        mediaType: "application/octet-stream",
        size: totalBytes,
        offset,
        eof: offset + chunkLen >= totalBytes,
        version: "v1",
        dataBase64: b64,
      }),
    };
  };
  const t4BeforeEst = numChunks * 10; // serial: 24 * 10ms
  const t4A0 = performance.now();
  await readWholeFile(wanSend, { path: "wan.bin" }, {});
  const t4After = performance.now() - t4A0;
  console.log(`10WH_BENCH win4_rangedFileRead_24chunks_10msRTT serialEst=${fmt(t4BeforeEst)} pipelined=${fmt(t4After)} speedup=${ratio(t4BeforeEst, t4After)}`);

  // 5: Minimap scroll lookup (1000 user turns, 1000 scroll frames)
  const items: TimelineMinimapItem[] = Array.from({ length: 1000 }, (_, i) => ({
    id: `u-${i}`,
    userText: `u ${i}`,
    assistantText: null,
  }));
  const tops = Array.from({ length: 1000 }, (_, i) => i * 200);
  const indices = Array.from({ length: 1000 }, (_, i) => i);
  const topById = new Map(items.map((it, i) => [it.id, tops[i]!]));

  const t5B0 = performance.now();
  for (let f = 0; f < 1000; f++) {
    resolveTimelineMinimapCurrentIndex({ items, topById, scrollTop: f * 180, viewportHeight: 800 });
  }
  const t5Before = performance.now() - t5B0;

  const t5A0 = performance.now();
  for (let f = 0; f < 1000; f++) {
    resolveTimelineMinimapIndexBinarySearch(tops, indices, f * 180 + 400);
  }
  const t5After = performance.now() - t5A0;
  console.log(`10WH_BENCH win5_minimapScrollLookup_1000x1000 before=${fmt(t5Before)} after=${fmt(t5After)} speedup=${ratio(t5Before, t5After)}`);

  // 6: Cold WAN sidebar load (1 project, 20 worktrees, 1 unread leaf in worktree 0, 10ms RTT)
  const wts = Array.from({ length: 20 }, (_, i) => ({
    path: i === 0 ? "/repos/alpha" : `/repos/alpha-wt-${i}`,
    identity: i === 0 ? null : { wsId: "alpha", slug: `wt-${i}` },
  }));
  const t6BeforeEst = (1 + 1 + 1 + 1 + 20) * 10; // sidebar + projects + worktrees + view + 20 serial layouts
  const t6A0 = performance.now();
  await loadRemoteSidebar(async (path) => {
    await new Promise((r) => setTimeout(r, 10));
    if (path === "/api/v1/workspace/sidebar") return { status: 200, body: JSON.stringify({ model: null }) };
    if (path === "/api/v1/workspace/projects?scope=auto") {
      return {
        status: 200,
        body: JSON.stringify({
          projects: [{ workspaceId: "alpha", repoRoot: "/repos/alpha", gitRoot: "/repos/alpha", availability: "ready" }],
        }),
      };
    }
    if (path.startsWith("/api/v1/workspace/worktrees?")) return { status: 200, body: JSON.stringify({ worktrees: wts }) };
    if (path.startsWith("/api/v1/workspace/view?")) {
      return {
        status: 200,
        body: JSON.stringify({
          view: {
            workspaceId: "alpha",
            revision: 1,
            worktreeOrder: [],
            marks: [{ leafId: "leaf-0", state: "unread", episodeId: "done:1" }],
          },
        }),
      };
    }
    if (path.startsWith("/api/v1/workspace/layout?")) {
      const hit = path.includes("worktreeKey=main");
      return {
        status: 200,
        body: JSON.stringify({ layout: { tabs: hit ? [{ paneTree: { type: "leaf", leafId: "leaf-0" } }] : [] } }),
      };
    }
    return { status: 404, body: "" };
  });
  const t6After = performance.now() - t6A0;
  console.log(`10WH_BENCH win6_coldWanSidebar_20worktrees_10msRTT serialEst=${fmt(t6BeforeEst)} parallelEarlyExit=${fmt(t6After)} speedup=${ratio(t6BeforeEst, t6After)}`);
}

await main();
