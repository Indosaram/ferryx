// A queued message opened in the composer for an edit never stays behind as the persisted draft.
import { act, renderHook } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";

import { INITIAL_RECALL } from "./recallHistory";
import { useQueuedEdit } from "./useComposerAssists";
import type { ComposerDraft } from "./useComposerDraft";

function draftOf(initial: string) {
  const textRef = { current: initial };
  const setText = vi.fn((next: string) => {
    textRef.current = next;
  });
  const draft = { setText, textRef, recallRef: { current: INITIAL_RECALL }, pendingCaretRef: { current: null } } as unknown as ComposerDraft;
  return { draft, setText, textRef };
}

const queued = [{ id: "q1", text: "Also check the light theme." }] as never;

describe("useQueuedEdit", () => {
  it("puts the draft back when the page goes away mid-edit", () => {
    const { draft, setText, textRef } = draftOf("my own draft");
    const { result } = renderHook(() => useQueuedEdit(draft, queued, vi.fn()));
    act(() => result.current.beginQueuedEdit("q1", "Also check the light theme."));
    expect(textRef.current).toBe("Also check the light theme.");

    act(() => void window.dispatchEvent(new Event("pagehide")));
    expect(setText).toHaveBeenLastCalledWith("my own draft");
  });

  it("puts the draft back when the composer closes mid-edit", () => {
    const { draft, setText } = draftOf("my own draft");
    const { result, unmount } = renderHook(() => useQueuedEdit(draft, queued, vi.fn()));
    act(() => result.current.beginQueuedEdit("q1", "Also check the light theme."));
    unmount();
    expect(setText).toHaveBeenLastCalledWith("my own draft");
  });

  it("leaves the draft alone when no edit is open", () => {
    const { draft, setText } = draftOf("my own draft");
    const { unmount } = renderHook(() => useQueuedEdit(draft, queued, vi.fn()));
    act(() => void window.dispatchEvent(new Event("pagehide")));
    unmount();
    expect(setText).not.toHaveBeenCalled();
  });
});
