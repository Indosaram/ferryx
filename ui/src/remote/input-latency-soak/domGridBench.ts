import { arch, cpus, platform, release } from "node:os";
import { applyGridFrame, decodeGridAttrs, estimateCellWidth, parseGridFrame, type GridLine, type TerminalGridState } from "../terminalGridProtocol";
import { composeJamoRuns } from "../hangulComposition";

/** 60 fps frame budget (1000 / 60 rounded to 1 decimal place). */
export const FRAME_BUDGET_MS = 16.7;
export const DEFAULT_BURST_LINES = 10_000;
export const DEFAULT_COLS = 80;
export const DEFAULT_ROWS = 24;
export const DEFAULT_LINES_PER_FRAME = 24;
export const DEFAULT_IME_CYCLES = 20;

export type LatencySummary = {
  readonly sampleCount: number;
  readonly min: number;
  readonly mean: number;
  readonly p50: number;
  readonly p90: number;
  readonly p95: number;
  readonly p99: number;
  readonly max: number;
};

export type BurstBenchmarkMetrics = {
  readonly mode: "protocol" | "dom";
  readonly totalLines: number;
  readonly cols: number;
  readonly rows: number;
  readonly frameCount: number;
  readonly totalDurationMs: number;
  readonly linesPerSecond: number;
  readonly frameBudgetMs: number;
  readonly framesOverBudget: number;
  readonly overBudgetRatio: number;
  readonly withinFrameBudget: boolean;
  readonly frameLatencyMs: LatencySummary;
  readonly lastRenderedLineText: string;
};

export type CjkImeBenchmarkMetrics = {
  readonly cycles: number;
  readonly updateCount: number;
  readonly committedSequences: number;
  readonly totalDurationMs: number;
  readonly updatesPerSecond: number;
  readonly frameBudgetMs: number;
  readonly updatesOverBudget: number;
  readonly overBudgetRatio: number;
  readonly withinFrameBudget: boolean;
  readonly updateLatencyMs: LatencySummary;
  readonly integrityVerified: boolean;
};

export type RendererDecision = {
  readonly frameBudgetMs: number;
  readonly nativeRendererTriggered: boolean;
  readonly triggers: readonly string[];
  readonly rationale: string;
};

export type DomGridBenchReport = {
  readonly schemaVersion: 1;
  readonly measurement: "mobile-dom-grid-burst-and-cjk-ime-benchmark";
  readonly frameBudgetMs: number;
  readonly startedAt: string;
  readonly environment: {
    readonly platform: string;
    readonly arch: string;
    readonly release: string;
    readonly cpu: string;
    readonly runtime: string;
  };
  readonly protocolBurst: BurstBenchmarkMetrics;
  readonly domBurst: BurstBenchmarkMetrics;
  readonly cjkIme: CjkImeBenchmarkMetrics;
  readonly recommendation: RendererDecision;
};

export function summarizeLatencyMs(samples: readonly number[]): LatencySummary {
  if (samples.length === 0) {
    throw new Error("Cannot summarize an empty latency sample list");
  }
  const sorted = [...samples].sort((a, b) => a - b);
  const rank = (percentile: number) => sorted[Math.min(sorted.length - 1, Math.max(0, Math.ceil(percentile * sorted.length) - 1))];
  const sum = sorted.reduce((acc, value) => acc + value, 0);
  return {
    sampleCount: sorted.length,
    min: sorted[0],
    mean: sum / sorted.length,
    p50: rank(0.5),
    p90: rank(0.9),
    p95: rank(0.95),
    p99: rank(0.99),
    max: sorted[sorted.length - 1],
  };
}

function buildStyledLine(lineNumber: number, rowIndex: number): GridLine {
  const level = lineNumber % 5 === 0 ? "WARN" : lineNumber % 17 === 0 ? "ERR " : "INFO";
  const fg: readonly [number, number, number] =
    level === "ERR " ? [248, 113, 113] : level === "WARN" ? [251, 191, 36] : [134, 239, 172];
  const attrs = level === "ERR " ? 1 : level === "WARN" ? 4 : 0;
  const cjkTag = lineNumber % 4 === 0 ? " 한글로그" : lineNumber % 4 === 1 ? " 日本語" : "";
  const prefix = `[${String(lineNumber).padStart(5, "0")}] `;
  const tag = `${level}`;
  const body = ` src/remote/session_${lineNumber % 16}.ts:${lineNumber}${cjkTag}`;
  return {
    index: rowIndex,
    runs: [
      { text: prefix, fg: [148, 163, 184], bg: null, attrs: 0, cells: estimateCellWidth(prefix) },
      { text: tag, fg, bg: null, attrs, cells: estimateCellWidth(tag) },
      { text: body, fg: null, bg: null, attrs: 0, cells: estimateCellWidth(body) },
    ],
  };
}

export function generateBurstFrames(
  totalLines = DEFAULT_BURST_LINES,
  cols = DEFAULT_COLS,
  rows = DEFAULT_ROWS,
  linesPerFrame = DEFAULT_LINES_PER_FRAME,
): {
  readonly initialFrameJson: string;
  readonly diffFramesJson: readonly string[];
  readonly totalLines: number;
} {
  if (!Number.isSafeInteger(totalLines) || totalLines <= 0) {
    throw new Error(`Invalid totalLines: ${totalLines}`);
  }
  if (!Number.isSafeInteger(cols) || cols <= 0 || !Number.isSafeInteger(rows) || rows <= 0) {
    throw new Error(`Invalid grid geometry: ${cols}x${rows}`);
  }
  if (!Number.isSafeInteger(linesPerFrame) || linesPerFrame <= 0) {
    throw new Error(`Invalid linesPerFrame: ${linesPerFrame}`);
  }

  const initialFrameJson = JSON.stringify({
    type: "grid",
    cols,
    rows,
    cursor: { x: 0, y: 0, visible: true, blinking: false, wideTail: false, visualStyle: "block" },
    lines: Array.from({ length: rows }, (_, rowIndex) => ({
      index: rowIndex,
      runs: [{ text: "", fg: null, bg: null, attrs: 0, cells: 0 }],
    })),
  });

  const diffFramesJson: string[] = [];
  for (let startLine = 0; startLine < totalLines; startLine += linesPerFrame) {
    const endLine = Math.min(totalLines, startLine + linesPerFrame);
    const windowStart = Math.max(0, endLine - rows);
    const lines: GridLine[] = [];
    for (let row = 0; row < rows; row += 1) {
      const lineNum = windowStart + row;
      if (lineNum < endLine) {
        lines.push(buildStyledLine(lineNum + 1, row));
      }
    }
    diffFramesJson.push(
      JSON.stringify({
        type: "gridDiff",
        cols,
        rows,
        cursor: {
          x: Math.min(cols - 1, (endLine % 40) + 4),
          y: Math.min(rows - 1, Math.max(0, endLine - windowStart - 1)),
          visible: true,
          blinking: false,
          wideTail: false,
          visualStyle: "block",
        },
        lines,
      }),
    );
  }

  return { initialFrameJson, diffFramesJson, totalLines };
}

/**
 * Pure protocol + cell/attr decode benchmark across `totalLines` lines (independent of DOM/React),
 * isolating wire parsing and grid diff application overhead.
 */
export function runProtocolBurstBenchmark(options?: {
  readonly totalLines?: number;
  readonly cols?: number;
  readonly rows?: number;
  readonly linesPerFrame?: number;
  readonly frameBudgetMs?: number;
}): BurstBenchmarkMetrics {
  const totalLines = options?.totalLines ?? DEFAULT_BURST_LINES;
  const cols = options?.cols ?? DEFAULT_COLS;
  const rows = options?.rows ?? DEFAULT_ROWS;
  const linesPerFrame = options?.linesPerFrame ?? DEFAULT_LINES_PER_FRAME;
  const frameBudgetMs = options?.frameBudgetMs ?? FRAME_BUDGET_MS;

  const { initialFrameJson, diffFramesJson } = generateBurstFrames(totalLines, cols, rows, linesPerFrame);
  const initialFrame = parseGridFrame(initialFrameJson);
  if (!initialFrame) throw new Error("Failed to parse initial grid frame");
  let state: TerminalGridState | null = applyGridFrame(null, initialFrame);

  const frameSamples: number[] = [];
  const started = performance.now();
  for (const raw of diffFramesJson) {
    const frameStart = performance.now();
    const parsed = parseGridFrame(raw);
    if (!parsed) throw new Error("Failed to parse burst gridDiff frame");
    state = applyGridFrame(state, parsed);
    // Exercise attribute decode & width checks performed per run during rendering.
    for (const line of state.lines) {
      for (const run of line.runs) {
        decodeGridAttrs(run.attrs);
        if (run.cells === undefined) estimateCellWidth(run.text);
      }
    }
    frameSamples.push(performance.now() - frameStart);
  }
  const totalDurationMs = Math.max(0.001, performance.now() - started);
  const frameLatencyMs = summarizeLatencyMs(frameSamples);
  const framesOverBudget = frameSamples.filter((ms) => ms > frameBudgetMs).length;
  const lastLine = state?.lines[state.lines.length - 1];
  const lastRenderedLineText = lastLine ? lastLine.runs.map((r) => r.text).join("") : "";

  return {
    mode: "protocol",
    totalLines,
    cols,
    rows,
    frameCount: diffFramesJson.length,
    totalDurationMs,
    linesPerSecond: (totalLines / totalDurationMs) * 1000,
    frameBudgetMs,
    framesOverBudget,
    overBudgetRatio: framesOverBudget / frameSamples.length,
    withinFrameBudget: frameLatencyMs.p95 <= frameBudgetMs,
    frameLatencyMs,
    lastRenderedLineText,
  };
}

export function classifyRendererDecision(
  domBurst: Pick<BurstBenchmarkMetrics, "frameLatencyMs" | "overBudgetRatio" | "frameBudgetMs">,
  cjkIme: Pick<CjkImeBenchmarkMetrics, "updateLatencyMs" | "overBudgetRatio" | "frameBudgetMs">,
  frameBudgetMs = FRAME_BUDGET_MS,
): RendererDecision {
  const triggers: string[] = [];
  if (domBurst.frameLatencyMs.p95 > frameBudgetMs) {
    triggers.push(
      `burst_p95_exceeded_budget (${domBurst.frameLatencyMs.p95.toFixed(2)}ms > ${frameBudgetMs}ms)`,
    );
  }
  if (cjkIme.updateLatencyMs.p95 > frameBudgetMs) {
    triggers.push(
      `cjk_ime_p95_exceeded_budget (${cjkIme.updateLatencyMs.p95.toFixed(2)}ms > ${frameBudgetMs}ms)`,
    );
  }
  const nativeRendererTriggered = triggers.length > 0;
  const rationale = nativeRendererTriggered
    ? `DOM grid exceeded the ${frameBudgetMs}ms 60fps budget (${triggers.join("; ")}); evaluate native mobile renderer.`
    : `DOM grid stayed within the ${frameBudgetMs}ms 60fps budget (burst p95=${domBurst.frameLatencyMs.p95.toFixed(2)}ms, CJK IME p95=${cjkIme.updateLatencyMs.p95.toFixed(2)}ms); keep DOM grid renderer.`;
  return {
    frameBudgetMs,
    nativeRendererTriggered,
    triggers,
    rationale,
  };
}

async function ensureDomEnvironment(): Promise<void> {
  if (typeof globalThis.document !== "undefined") return;
  const { JSDOM } = await import("jsdom");
  const dom = new JSDOM("<!doctype html><html><body></body></html>", { url: "http://localhost/" });
  const globals = globalThis as unknown as Record<string, unknown>;
  const domWindow = dom.window as unknown as Record<string, unknown>;
  globals.window = dom.window;
  globals.document = dom.window.document;
  for (const key of Object.getOwnPropertyNames(dom.window)) {
    if (key in globals) continue;
    const value = domWindow[key];
    globals[key] = typeof value === "function" ? value.bind(dom.window) : value;
  }
  globals.navigator = dom.window.navigator;
  globals.PointerEvent = dom.window.MouseEvent;
  globals.ResizeObserver = class {
    observe() {}
    unobserve() {}
    disconnect() {}
  };
}

type BenchSocket = {
  readyState: number;
  binaryType: string;
  sent: Array<Uint8Array | string>;
  send(data: Uint8Array | string): void;
  close(): void;
  onopen: ((event?: unknown) => void) | null;
  onmessage: ((event: { data: unknown }) => void) | null;
  onerror: ((event?: unknown) => void) | null;
  onclose: ((event?: unknown) => void) | null;
};

function createBenchSocket(): BenchSocket {
  return {
    readyState: 1,
    binaryType: "arraybuffer",
    sent: [],
    send(data: Uint8Array | string) {
      this.sent.push(data);
    },
    close() {
      this.readyState = 3;
    },
    onopen: null,
    onmessage: null,
    onerror: null,
    onclose: null,
  };
}

/**
 * Mounts the real `RemoteTerminal` DOM grid component and streams `totalLines` lines through its
 * WebSocket `gridDiff` pipeline, measuring each React/DOM commit against the 16.7ms frame budget.
 */
export async function runDomBurstBenchmark(options?: {
  readonly totalLines?: number;
  readonly cols?: number;
  readonly rows?: number;
  readonly linesPerFrame?: number;
  readonly frameBudgetMs?: number;
}): Promise<BurstBenchmarkMetrics> {
  await ensureDomEnvironment();
  const React = await import("react");
  const { act, cleanup, render } = await import("@testing-library/react");
  const { RemoteTerminal } = await import("../RemoteTerminal");

  const totalLines = options?.totalLines ?? DEFAULT_BURST_LINES;
  const cols = options?.cols ?? DEFAULT_COLS;
  const rows = options?.rows ?? DEFAULT_ROWS;
  const linesPerFrame = options?.linesPerFrame ?? DEFAULT_LINES_PER_FRAME;
  const frameBudgetMs = options?.frameBudgetMs ?? FRAME_BUDGET_MS;

  const prevRaf = globalThis.requestAnimationFrame;
  const prevCancelRaf = globalThis.cancelAnimationFrame;
  const prevMatchMedia = globalThis.matchMedia;
  const prevRect = HTMLElement.prototype.getBoundingClientRect;
  const rafQueue = new Map<number, FrameRequestCallback>();
  let rafId = 0;

  globalThis.requestAnimationFrame = ((cb: FrameRequestCallback) => {
    const id = ++rafId;
    rafQueue.set(id, cb);
    return id;
  }) as typeof requestAnimationFrame;
  globalThis.cancelAnimationFrame = ((id: number) => {
    rafQueue.delete(id);
  }) as typeof cancelAnimationFrame;
  globalThis.matchMedia = (() => ({ matches: true })) as unknown as typeof matchMedia;
  HTMLElement.prototype.getBoundingClientRect = function (this: HTMLElement) {
    const cell = this.hasAttribute("data-terminal-cell-measure");
    return {
      width: cell ? 9 : cols * 9,
      height: cell ? 18 : rows * 18,
      top: 0,
      left: 0,
      right: cell ? 9 : cols * 9,
      bottom: cell ? 18 : rows * 18,
      x: 0,
      y: 0,
      toJSON: () => ({}),
    } as DOMRect;
  };

  const flushRaf = () => {
    const callbacks = [...rafQueue.values()];
    rafQueue.clear();
    for (const cb of callbacks) cb(performance.now());
  };

  try {
    const socket = createBenchSocket();
    const { initialFrameJson, diffFramesJson } = generateBurstFrames(totalLines, cols, rows, linesPerFrame);
    const view = render(
      React.createElement(RemoteTerminal, {
        sessionId: "bench-burst",
        token: "token-bench",
        showTitleBar: false,
        showKeyDock: false,
        createLocalSocket: () => socket,
      }),
    );

    act(() => {
      socket.onopen?.();
      socket.onmessage?.({ data: initialFrameJson });
      flushRaf();
    });

    const samples: number[] = [];
    const started = performance.now();
    for (const diffJson of diffFramesJson) {
      const frameStart = performance.now();
      act(() => {
        socket.onmessage?.({ data: diffJson });
        flushRaf();
      });
      samples.push(performance.now() - frameStart);
    }
    const totalDurationMs = Math.max(0.001, performance.now() - started);
    const renderedRows = view.container.querySelectorAll("[data-grid-line]");
    const lastRenderedLineText =
      renderedRows.length > 0 ? (renderedRows[renderedRows.length - 1]?.textContent ?? "") : "";

    const frameLatencyMs = summarizeLatencyMs(samples);
    const framesOverBudget = samples.filter((ms) => ms > frameBudgetMs).length;

    return {
      mode: "dom",
      totalLines,
      cols,
      rows,
      frameCount: diffFramesJson.length,
      totalDurationMs,
      linesPerSecond: (totalLines / totalDurationMs) * 1000,
      frameBudgetMs,
      framesOverBudget,
      overBudgetRatio: framesOverBudget / samples.length,
      withinFrameBudget: frameLatencyMs.p95 <= frameBudgetMs,
      frameLatencyMs,
      lastRenderedLineText,
    };
  } finally {
    cleanup();
    globalThis.requestAnimationFrame = prevRaf;
    globalThis.cancelAnimationFrame = prevCancelRaf;
    globalThis.matchMedia = prevMatchMedia;
    HTMLElement.prototype.getBoundingClientRect = prevRect;
  }
}

/**
 * Mounts the real `RemoteTerminal` DOM grid + input sink and exercises rapid Korean (composed &
 * WKWebView composition-free), Japanese, and Chinese IME updates against the 16.7ms frame budget.
 */
export async function runDomCjkImeBenchmark(options?: {
  readonly cycles?: number;
  readonly cols?: number;
  readonly rows?: number;
  readonly frameBudgetMs?: number;
}): Promise<CjkImeBenchmarkMetrics> {
  await ensureDomEnvironment();
  const React = await import("react");
  const { act, cleanup, fireEvent, render, screen } = await import("@testing-library/react");
  const { RemoteTerminal } = await import("../RemoteTerminal");

  const cycles = options?.cycles ?? DEFAULT_IME_CYCLES;
  if (!Number.isSafeInteger(cycles) || cycles <= 0) {
    throw new Error(`Invalid cycles: ${cycles}`);
  }
  const cols = options?.cols ?? DEFAULT_COLS;
  const rows = options?.rows ?? DEFAULT_ROWS;
  const frameBudgetMs = options?.frameBudgetMs ?? FRAME_BUDGET_MS;

  const prevMatchMedia = globalThis.matchMedia;
  const prevRect = HTMLElement.prototype.getBoundingClientRect;
  globalThis.matchMedia = (() => ({ matches: true })) as unknown as typeof matchMedia;
  HTMLElement.prototype.getBoundingClientRect = function (this: HTMLElement) {
    const cell = this.hasAttribute("data-terminal-cell-measure");
    return {
      width: cell ? 9 : cols * 9,
      height: cell ? 18 : rows * 18,
      top: 0,
      left: 0,
      right: cell ? 9 : cols * 9,
      bottom: cell ? 18 : rows * 18,
      x: 0,
      y: 0,
      toJSON: () => ({}),
    } as DOMRect;
  };

  try {
    const socket = createBenchSocket();
    render(
      React.createElement(RemoteTerminal, {
        sessionId: "bench-ime",
        token: "token-bench",
        showTitleBar: false,
        showKeyDock: true,
        createLocalSocket: () => socket,
      }),
    );

    const { initialFrameJson } = generateBurstFrames(rows, cols, rows, rows);
    act(() => {
      socket.onopen?.();
      socket.onmessage?.({ data: initialFrameJson });
    });
    socket.sent.length = 0;

    const sink = screen.getByTestId("remote-terminal-input-sink") as HTMLTextAreaElement;
    const samples: number[] = [];
    const expectedCommits: string[] = [];

    const measureUpdate = (fn: () => void) => {
      const t0 = performance.now();
      act(fn);
      samples.push(performance.now() - t0);
    };

    const started = performance.now();
    for (let cycle = 0; cycle < cycles; cycle += 1) {
      // 1. Standard Korean Hangul compositionStart -> compositionUpdate* -> compositionEnd
      const koSteps = ["ㅎ", "하", "한", "한ㄱ", "한그", "한글"];
      measureUpdate(() => { fireEvent.compositionStart(sink); });
      for (const step of koSteps) {
        measureUpdate(() => {
          sink.value = step;
          fireEvent.compositionUpdate(sink, { data: step });
          fireEvent.input(sink, { target: { value: step }, isComposing: true, inputType: "insertCompositionText" });
        });
      }
      measureUpdate(() => {
        fireEvent.compositionEnd(sink, { data: "한글" });
      });
      expectedCommits.push("한글");

      // 2. WKWebView composition-free Hangul in-place rewrites + space settle
      const wkSteps = ["ㅁ", "모", "모ㅂ", "모바", "모바일", "모바일 "];
      for (const step of wkSteps) {
        measureUpdate(() => {
          sink.value = step;
          fireEvent.input(sink, { target: { value: step }, inputType: "insertText" });
        });
      }
      expectedCommits.push("모바일 ");

      // 3. Japanese Hiragana -> Kanji conversion
      const jaSteps = ["に", "にほ", "にほん", "にほんご", "日本語"];
      measureUpdate(() => { fireEvent.compositionStart(sink); });
      for (const step of jaSteps) {
        measureUpdate(() => {
          sink.value = step;
          fireEvent.compositionUpdate(sink, { data: step });
          fireEvent.input(sink, { target: { value: step }, isComposing: true, inputType: "insertCompositionText" });
        });
      }
      measureUpdate(() => {
        fireEvent.compositionEnd(sink, { data: "日本語" });
      });
      expectedCommits.push("日本語");

      // 4. Chinese Pinyin -> Hanzi conversion + jamo composition helper check
      const zhSteps = ["z", "zh", "zho", "zhong", "中文"];
      measureUpdate(() => { fireEvent.compositionStart(sink); });
      for (const step of zhSteps) {
        measureUpdate(() => {
          sink.value = step;
          fireEvent.compositionUpdate(sink, { data: step });
          fireEvent.input(sink, { target: { value: step }, isComposing: true, inputType: "insertCompositionText" });
        });
      }
      measureUpdate(() => {
        fireEvent.compositionEnd(sink, { data: "中文" });
      });
      expectedCommits.push("中文");

      // Verify Hangul jamo folding speed stays aligned with IME path.
      if (composeJamoRuns("ㅇㅣㄹㅓㅎㄱㅔ") !== "이렇게") {
        throw new Error("Hangul jamo composition regression");
      }
    }
    const totalDurationMs = Math.max(0.001, performance.now() - started);

    const decoder = new TextDecoder();
    const sentTexts = socket.sent.map((chunk) => (typeof chunk === "string" ? chunk : decoder.decode(chunk)));
    const integrityVerified =
      sentTexts.length === expectedCommits.length &&
      sentTexts.every((value, idx) => value === expectedCommits[idx]);

    const updateLatencyMs = summarizeLatencyMs(samples);
    const updatesOverBudget = samples.filter((ms) => ms > frameBudgetMs).length;

    return {
      cycles,
      updateCount: samples.length,
      committedSequences: expectedCommits.length,
      totalDurationMs,
      updatesPerSecond: (samples.length / totalDurationMs) * 1000,
      frameBudgetMs,
      updatesOverBudget,
      overBudgetRatio: updatesOverBudget / samples.length,
      withinFrameBudget: updateLatencyMs.p95 <= frameBudgetMs,
      updateLatencyMs,
      integrityVerified,
    };
  } finally {
    cleanup();
    globalThis.matchMedia = prevMatchMedia;
    HTMLElement.prototype.getBoundingClientRect = prevRect;
  }
}

export async function runFullDomGridBenchmark(options?: {
  readonly totalLines?: number;
  readonly cols?: number;
  readonly rows?: number;
  readonly linesPerFrame?: number;
  readonly imeCycles?: number;
  readonly frameBudgetMs?: number;
}): Promise<DomGridBenchReport> {
  const frameBudgetMs = options?.frameBudgetMs ?? FRAME_BUDGET_MS;
  const startedAt = new Date().toISOString();
  const protocolBurst = runProtocolBurstBenchmark({
    totalLines: options?.totalLines,
    cols: options?.cols,
    rows: options?.rows,
    linesPerFrame: options?.linesPerFrame,
    frameBudgetMs,
  });
  const domBurst = await runDomBurstBenchmark({
    totalLines: options?.totalLines,
    cols: options?.cols,
    rows: options?.rows,
    linesPerFrame: options?.linesPerFrame,
    frameBudgetMs,
  });
  const cjkIme = await runDomCjkImeBenchmark({
    cycles: options?.imeCycles,
    cols: options?.cols,
    rows: options?.rows,
    frameBudgetMs,
  });
  const recommendation = classifyRendererDecision(domBurst, cjkIme, frameBudgetMs);
  const bunVersion = (globalThis as { Bun?: { version?: string } }).Bun?.version;

  return {
    schemaVersion: 1,
    measurement: "mobile-dom-grid-burst-and-cjk-ime-benchmark",
    frameBudgetMs,
    startedAt,
    environment: {
      platform: platform(),
      arch: arch(),
      release: release(),
      cpu: cpus()[0]?.model ?? "unknown",
      runtime: bunVersion ? `bun ${bunVersion}` : `node ${process.version}`,
    },
    protocolBurst,
    domBurst,
    cjkIme,
    recommendation,
  };
}

if (import.meta.main) {
  const args = process.argv.slice(2);
  const parsed: Record<string, number> = {};
  const flags: Record<string, string> = {
    "--lines": "totalLines",
    "--cols": "cols",
    "--rows": "rows",
    "--lines-per-frame": "linesPerFrame",
    "--ime-cycles": "imeCycles",
    "--budget-ms": "frameBudgetMs",
  };
  try {
    for (let i = 0; i < args.length; i += 2) {
      const key = flags[args[i]];
      if (!key || args[i + 1] === undefined) {
        throw new Error(`Unknown or incomplete argument: ${args[i]}`);
      }
      const value = Number(args[i + 1]);
      if (!Number.isFinite(value) || value <= 0) {
        throw new Error(`Invalid numeric value for ${args[i]}: ${args[i + 1]}`);
      }
      parsed[key] = value;
    }
    const report = await runFullDomGridBenchmark(parsed);
    console.log(JSON.stringify(report, null, 2));
  } catch (error) {
    console.error(error);
    process.exitCode = 1;
  }
}
