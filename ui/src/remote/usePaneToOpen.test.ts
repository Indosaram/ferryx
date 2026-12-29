import { act, renderHook } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { requestOpenPane } from "../lib/openPaneRequest";
import { usePaneToOpen } from "./usePaneToOpen";

afterEach(() => vi.useRealTimers());

type Row = { readonly sessionId: string };

function harness(initial: readonly Row[]) {
  const opened: string[] = [];
  const missing: string[] = [];
  const open = (sessionId: string, rows: readonly Row[]) => {
    if (!rows.some((row) => row.sessionId === sessionId)) return false;
    opened.push(sessionId);
    return true;
  };
  const hook = renderHook(({ rows }) => usePaneToOpen(rows, open, (id) => missing.push(id), 1_000), {
    initialProps: { rows: initial },
  });
  return { ...hook, opened, missing };
}

describe("usePaneToOpen", () => {
  it("opens a pane already in the list at once", () => {
    const { opened } = harness([{ sessionId: "p1" }]);
    act(() => requestOpenPane({ sessionId: "p1" }));
    expect(opened).toEqual(["p1"]);
  });

  it("opens a pane once a later list names it, and only once", () => {
    const { opened, missing, rerender } = harness([]);
    act(() => requestOpenPane({ sessionId: "p1" }));
    expect(opened).toEqual([]);
    rerender({ rows: [{ sessionId: "other" }] });
    expect(opened).toEqual([]);
    rerender({ rows: [{ sessionId: "other" }, { sessionId: "p1" }] });
    rerender({ rows: [{ sessionId: "p1" }] });
    expect(opened).toEqual(["p1"]);
    expect(missing).toEqual([]);
  });

  it("says so when the list never names it", () => {
    vi.useFakeTimers();
    const { opened, missing, rerender } = harness([]);
    act(() => requestOpenPane({ sessionId: "p1" }));
    act(() => vi.advanceTimersByTime(1_000));
    expect(missing).toEqual(["p1"]);
    rerender({ rows: [{ sessionId: "p1" }] });
    expect(opened).toEqual([]);
  });
});
