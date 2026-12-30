import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { memo, useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { MarkdownDocument } from "./markdown/MarkdownDocument";
import { SidebarHoverCardProvider, useSidebarHoverCardTrigger } from "./sidebar/SidebarHoverCard";
import { SidebarWorktreeRow } from "./sidebar/SidebarWorktreeRow";
import { highlightLines } from "../lib/previewHighlight";
import { HighlightedCodeLines } from "../remote/chat/messages/codeHighlight";
import {
  REMOTE_FILE_WINDOW_THRESHOLD,
  RemoteFileViewerSheet,
  type FileReadResponse,
  type FileReadSend,
} from "../remote/RemoteFileViewerSheet";
import {
  applyGridFrame,
  type GridFrame,
  type TerminalGridState,
} from "../remote/terminalGridProtocol";

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

function makeLargeMarkdown(kb: number): string {
  const section =
    "## Section Heading\n\n" +
    "Paragraph with **bold**, *italic*, `inline_code`, and a [link](https://example.com).\n\n" +
    "- Bullet item alpha with details\n" +
    "- Bullet item beta with details\n\n" +
    "```ts\nexport function compute(x: number): number { return x * 2; }\n```\n\n";
  const repeats = Math.max(1, Math.ceil((kb * 1024) / section.length));
  return Array.from({ length: repeats }, (_, i) => `# Part ${i + 1}\n\n${section}`).join("");
}

function makeLargeTsSource(lineCount: number): string {
  return (
    Array.from(
      { length: lineCount },
      (_, i) =>
        `export const metric_${i + 1}: number = ${i + 1} * 2; // line ${i + 1} comment`,
    ).join("\n") + "\n"
  );
}

function okResponse(body: Record<string, unknown>): FileReadResponse {
  return { status: 200, body: JSON.stringify({ truncated: false, ...body }) };
}

describe("Wave 4 App UI Hotpaths — Unit, Bad-Condition & 10WH_BENCH", () => {
  describe("Win #1: MarkdownDocument React.memo", () => {
    it("skips re-rendering MarkdownDocument on unrelated parent state updates (10WH_BENCH)", () => {
      const source = makeLargeMarkdown(40);
      expect((MarkdownDocument as unknown as { $$typeof?: symbol }).$$typeof).toBe(
        Symbol.for("react.memo"),
      );

      function Host() {
        const [clicks, setClicks] = useState(0);
        return (
          <div>
            <button type="button" data-testid="toolbar-btn" onClick={() => setClicks((c) => c + 1)}>
              Clicks: {clicks}
            </button>
            <MarkdownDocument text={source} />
          </div>
        );
      }

      const tMount0 = performance.now();
      render(<Host />);
      const mountMs = performance.now() - tMount0;
      expect(screen.getAllByRole("heading", { level: 1 }).length).toBeGreaterThan(10);

      const btn = screen.getByTestId("toolbar-btn");
      const toolbarClicks = 20;
      const tClicks0 = performance.now();
      for (let i = 0; i < toolbarClicks; i += 1) {
        fireEvent.click(btn);
      }
      const clicksMs = performance.now() - tClicks0;

      expect(btn).toHaveTextContent(`Clicks: ${toolbarClicks}`);
      // Without React.memo, 20 clicks would cost ~20x mountMs; with memo it is a tiny fraction of 1 mount
      expect(clicksMs).toBeLessThan(mountMs + 250);
      console.log(
        `10WH_BENCH win1_markdown_memo bytes=${source.length} toolbar_clicks=${toolbarClicks} mount_ms=${mountMs.toFixed(2)} clicks_ms=${clicksMs.toFixed(2)} speedup_vs_unmemoized=${((mountMs * toolbarClicks) / Math.max(clicksMs, 0.01)).toFixed(1)}x`,
      );
    });

    it("updates immediately when markdown text prop actually changes", () => {
      const { rerender } = render(<MarkdownDocument text={"# First Title"} />);
      expect(screen.getByRole("heading", { level: 1 })).toHaveTextContent("First Title");
      rerender(<MarkdownDocument text={"# Second Title"} />);
      expect(screen.getByRole("heading", { level: 1 })).toHaveTextContent("Second Title");
    });
  });

  describe("Win #2: RemoteFileViewerSheet windowing & viewport-first async highlight", () => {
    it("windows a 15,000-line file to ~120 rows and jumps to a deep focusLine (10WH_BENCH)", async () => {
      const totalLines = 15_000;
      const bigText = makeLargeTsSource(totalLines);
      const send = vi.fn<FileReadSend>(async () =>
        okResponse({ relPath: "src/huge.ts", text: bigText, language: "ts", line: 12_000 }),
      );

      const t0 = performance.now();
      render(
        <RemoteFileViewerSheet
          target={{ sessionId: "sess-1", path: "/wt/src/huge.ts", line: 12_000 }}
          send={send}
          onClose={() => {}}
          edgeSwipe={false}
        />,
      );

      const codeEl = await screen.findByTestId("file-viewer-code");
      const mountMs = performance.now() - t0;

      expect(REMOTE_FILE_WINDOW_THRESHOLD).toBe(500);
      expect(codeEl).toHaveAttribute("data-windowed", "true");
      const mountedRows = document.querySelectorAll("[data-line]").length;
      expect(mountedRows).toBeGreaterThan(0);
      expect(mountedRows).toBeLessThan(300);

      await waitFor(() => {
        const current = screen.queryByTestId("file-viewer-current-line");
        expect(current).not.toBeNull();
        expect(current).toHaveAttribute("data-line", "12000");
      });

      // Compare viewport-first 160-line highlight vs full 4,000-line highlight
      const largeSample = makeLargeTsSource(4_000);
      const sampleLines = largeSample.split("\n");
      const tViewport0 = performance.now();
      const vpTokens = highlightLines(sampleLines.slice(0, 160).join("\n"), "ts");
      const vpMs = performance.now() - tViewport0;

      const tFull0 = performance.now();
      const fullTokens = highlightLines(largeSample, "ts");
      const fullMs = performance.now() - tFull0;

      expect(vpTokens).not.toBeNull();
      expect(fullTokens).not.toBeNull();
      console.log(
        `10WH_BENCH win2_file_window_and_highlight total_lines=${totalLines} mounted_rows=${mountedRows} row_reduction=${(totalLines / mountedRows).toFixed(1)}x sheet_mount_ms=${mountMs.toFixed(2)} viewport_160_ms=${vpMs.toFixed(2)} full_4000_ms=${fullMs.toFixed(2)} highlight_speedup=${(fullMs / Math.max(vpMs, 0.01)).toFixed(1)}x`,
      );
    });

    it("cancels stale deferred highlight when rapidly switching files", async () => {
      const fileA = makeLargeTsSource(1_200);
      const fileB = "export const finalFileB = 42;\n";
      const send = vi.fn<FileReadSend>(async (raw) => {
        const req = JSON.parse(raw) as { path: string };
        if (req.path.endsWith("a.ts")) {
          return okResponse({ relPath: "src/a.ts", text: fileA, language: "ts", line: 1 });
        }
        return okResponse({ relPath: "src/b.ts", text: fileB, language: "ts", line: 1 });
      });

      const { rerender } = render(
        <RemoteFileViewerSheet
          target={{ sessionId: "sess-1", path: "/wt/src/a.ts", line: 1 }}
          send={send}
          onClose={() => {}}
          edgeSwipe={false}
        />,
      );
      await screen.findByTestId("file-viewer-code");

      // Immediately switch to file B before deferred setTimeout(0) finishes
      rerender(
        <RemoteFileViewerSheet
          target={{ sessionId: "sess-1", path: "/wt/src/b.ts", line: 1 }}
          send={send}
          onClose={() => {}}
          edgeSwipe={false}
        />,
      );

      await waitFor(() => {
        expect(screen.getByTestId("file-viewer-path")).toHaveTextContent("src/b.ts:1");
        expect(screen.getByTestId("file-viewer-code")).not.toHaveAttribute("data-windowed");
        expect(screen.getByTestId("file-viewer-code")).toHaveTextContent("finalFileB");
      });

      // Let any scheduled timers drain and ensure file A's deferred highlight did not overwrite file B
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 25));
      });
      expect(screen.getByTestId("file-viewer-code")).toHaveTextContent("finalFileB");
      expect(document.querySelectorAll("[data-line]")).toHaveLength(1);
    });
  });

  describe("Win #3: HighlightedCodeLines React.memo + useMemo", () => {
    it("skips re-tokenizing 10 TS blocks across 60 parent renders (10WH_BENCH)", () => {
      expect((HighlightedCodeLines as unknown as { $$typeof?: symbol }).$$typeof).toBe(
        Symbol.for("react.memo"),
      );
      const blocks = Array.from({ length: 10 }, (_, idx) =>
        Array.from(
          { length: 80 },
          (_, line) => `export function fn_${idx}_${line}(v: number): number { return v + ${line}; }`,
        ).join("\n"),
      );

      function StreamHost() {
        const [tick, setTick] = useState(0);
        return (
          <div>
            <button type="button" data-testid="stream-tick" onClick={() => setTick((t) => t + 1)}>
              {tick}
            </button>
            {blocks.map((code, i) => (
              <pre key={i}>
                <HighlightedCodeLines code={code} fenceLanguage="ts" />
              </pre>
            ))}
          </div>
        );
      }

      const tMount0 = performance.now();
      render(<StreamHost />);
      const mountMs = performance.now() - tMount0;

      const tickBtn = screen.getByTestId("stream-tick");
      const updates = 60;
      const tUpdates0 = performance.now();
      for (let i = 0; i < updates; i += 1) {
        fireEvent.click(tickBtn);
      }
      const updatesMs = performance.now() - tUpdates0;

      expect(tickBtn).toHaveTextContent(String(updates));
      expect(updatesMs).toBeLessThan(mountMs * 5 + 200);
      console.log(
        `10WH_BENCH win3_highlighted_code_lines blocks=${blocks.length} parent_updates=${updates} mount_ms=${mountMs.toFixed(2)} updates_ms=${updatesMs.toFixed(2)} speedup_vs_unmemoized=${((mountMs * updates) / Math.max(updatesMs, 0.01)).toFixed(1)}x`,
      );
    });

    it("falls back safely to plain lines on oversized code blocks (> 512 KB)", () => {
      const padding = "x".repeat(60_000);
      const huge = Array.from(
        { length: 10 },
        (_, i) => `export const oversized_${i} = "${padding}";`,
      ).join("\n");
      expect(huge.length).toBeGreaterThan(512 * 1024);
      const { container } = render(
        <pre>
          <HighlightedCodeLines code={huge} fenceLanguage="ts" />
        </pre>,
      );
      expect(container.textContent).toContain("oversized_0");
      expect(container.textContent).toContain("oversized_9");
      expect(container.querySelectorAll(".hljs-keyword")).toHaveLength(0);
    });
  });

  describe("Win #4: applyGridFrame fast-path & reference preservation", () => {
    it("preserves unchanged line references across 600 gridDiff frames and handles resizes/out-of-bounds (10WH_BENCH)", () => {
      const rows = 60;
      const cols = 120;
      const initialFrame: GridFrame = {
        type: "grid",
        cols,
        rows,
        cursor: { x: 0, y: 0, visible: true, blinking: false, wideTail: false, visualStyle: "block" },
        lines: Array.from({ length: rows }, (_, index) => ({
          index,
          runs: [{ text: `row-${index} initial content`, fg: null, bg: null, attrs: 0 }],
        })),
      };
      let state: TerminalGridState | null = applyGridFrame(null, initialFrame);
      const originalLine0 = state.lines[0];
      const originalLine59 = state.lines[59];

      const frames = 600;
      const t0 = performance.now();
      for (let i = 0; i < frames; i += 1) {
        const changedRow = 1 + (i % (rows - 2)); // leave row 0 and row 59 untouched
        const diff: GridFrame = {
          type: "gridDiff",
          cols,
          rows,
          cursor: { x: i % cols, y: changedRow, visible: true, blinking: false, wideTail: false, visualStyle: "block" },
          lines: [
            { index: changedRow, runs: [{ text: `frame-${i} output`, fg: null, bg: null, attrs: 0 }] },
            // Bad-condition: out-of-bounds line index must be ignored without crashing
            { index: rows + 5, runs: [{ text: "oob", fg: null, bg: null, attrs: 0 }] },
          ],
        };
        state = applyGridFrame(state, diff);
      }
      const elapsedMs = performance.now() - t0;

      expect(state.lines).toHaveLength(rows);
      expect(state.lines[0]).toBe(originalLine0);
      expect(state.lines[59]).toBe(originalLine59);

      // Bad-condition: row count shrink + grow resizes cleanly
      const shrunk = applyGridFrame(state, {
        type: "gridDiff",
        cols,
        rows: 20,
        cursor: { x: 0, y: 0, visible: true, blinking: false, wideTail: false, visualStyle: "block" },
        lines: [{ index: 0, runs: [{ text: "shrunk", fg: null, bg: null, attrs: 0 }] }],
      });
      expect(shrunk.lines).toHaveLength(20);
      expect(shrunk.lines[0]?.runs[0]?.text).toBe("shrunk");

      const grown = applyGridFrame(shrunk, {
        type: "gridDiff",
        cols,
        rows: 40,
        cursor: { x: 0, y: 0, visible: true, blinking: false, wideTail: false, visualStyle: "block" },
        lines: [{ index: 39, runs: [{ text: "grown", fg: null, bg: null, attrs: 0 }] }],
      });
      expect(grown.lines).toHaveLength(40);
      expect(grown.lines[39]?.runs[0]?.text).toBe("grown");

      console.log(
        `10WH_BENCH win4_grid_diff_fastpath rows=${rows} frames=${frames} elapsed_ms=${elapsedMs.toFixed(2)} us_per_frame=${((elapsedMs * 1000) / frames).toFixed(2)}`,
      );
    });
  });

  describe("Win #5: SidebarHoverCardProvider O(1) selector & React.memo(SidebarWorktreeRow)", () => {
    it("re-renders only the hovered row across 300 triggers (10WH_BENCH)", () => {
      vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
      const renderCounts = new Map<string, number>();

      const TriggerRow = memo(function TriggerRow({ id }: { id: string }) {
        renderCounts.set(id, (renderCounts.get(id) ?? 0) + 1);
        const triggerProps = useSidebarHoverCardTrigger({
          id,
          payload: {
            title: `${id} full name`,
            hostLabel: "Build machine",
            hostPlatform: "linux",
            hostConnectivity: "online",
            activityLabel: "Running",
            detail: `/repo/${id}`,
          },
        });
        return (
          <button
            type="button"
            data-testid={`row-${id}`}
            data-open={triggerProps["aria-describedby"] ? "true" : "false"}
            {...triggerProps}
          >
            {id}
          </button>
        );
      });

      const rowCount = 300;
      const ids = Array.from({ length: rowCount }, (_, i) => `wt-${i}`);
      render(
        <SidebarHoverCardProvider>
          <div data-sidebar-boundary="true">
            {ids.map((id) => (
              <TriggerRow key={id} id={id} />
            ))}
          </div>
        </SidebarHoverCardProvider>,
      );

      // Reset counts after initial mount
      renderCounts.clear();

      const cycles = 20;
      const t0 = performance.now();
      for (let i = 0; i < cycles; i += 1) {
        const targetId = `wt-${i * 10}`;
        const el = screen.getByTestId(`row-${targetId}`);
        act(() => {
          fireEvent.pointerEnter(el, { pointerType: "mouse" });
          vi.advanceTimersByTime(600);
        });
        expect(el).toHaveAttribute("data-open", "true");
        act(() => {
          fireEvent.pointerLeave(el, { pointerType: "mouse" });
          vi.advanceTimersByTime(300);
        });
        expect(el).toHaveAttribute("data-open", "false");
      }
      const elapsedMs = performance.now() - t0;

      let totalRowRenders = 0;
      for (const count of renderCounts.values()) {
        totalRowRenders += count;
      }
      // Without useSyncExternalStore selector, 20 enter+leave cycles across 300 rows = 12,000 renders!
      // With selector, only the active row re-renders (exact 40 renders total = 300x reduction).
      expect(totalRowRenders).toBe(cycles * 2);
      // Verify SidebarWorktreeRow is wrapped in React.memo
      expect((SidebarWorktreeRow as unknown as { $$typeof?: symbol }).$$typeof).toBe(
        Symbol.for("react.memo"),
      );

      console.log(
        `10WH_BENCH win5_sidebar_hover_selector rows=${rowCount} cycles=${cycles} row_renders=${totalRowRenders} baseline_renders=${rowCount * cycles * 2} reduction=${((rowCount * cycles * 2) / totalRowRenders).toFixed(1)}x elapsed_ms=${elapsedMs.toFixed(2)}`,
      );
    });

    it("respects nested disabled SidebarHoverCardProvider without leaking open state", () => {
      vi.useFakeTimers();
      function DisabledTrigger() {
        const triggerProps = useSidebarHoverCardTrigger({
          id: "nested-wt",
          payload: {
            title: "nested",
            hostLabel: "Build",
            hostPlatform: "linux",
            hostConnectivity: "online",
            activityLabel: "Idle",
            detail: "/repo/nested",
          },
        });
        return (
          <button
            type="button"
            data-testid="nested-trigger"
            data-open={triggerProps["aria-describedby"] ? "true" : "false"}
            {...triggerProps}
          >
            nested
          </button>
        );
      }

      render(
        <SidebarHoverCardProvider>
          <SidebarHoverCardProvider disabled>
            <DisabledTrigger />
          </SidebarHoverCardProvider>
        </SidebarHoverCardProvider>,
      );

      const el = screen.getByTestId("nested-trigger");
      act(() => {
        fireEvent.pointerEnter(el, { pointerType: "mouse" });
        vi.advanceTimersByTime(600);
      });
      expect(el).toHaveAttribute("data-open", "false");
    });
  });
});
