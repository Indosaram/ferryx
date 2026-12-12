import { act, renderHook } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import { installPageHiddenAttribute, PAGE_HIDDEN_ATTRIBUTE, usePageHidden } from "./pageVisibility";

function setVisibility(state: DocumentVisibilityState) {
  Object.defineProperty(document, "visibilityState", { configurable: true, get: () => state });
  document.dispatchEvent(new Event("visibilitychange"));
}

afterEach(() => {
  setVisibility("visible");
});

describe("pageVisibility", () => {
  it("mirrors hidden state onto the root element and clears it on uninstall", () => {
    const uninstall = installPageHiddenAttribute();
    expect(document.documentElement.hasAttribute(PAGE_HIDDEN_ATTRIBUTE)).toBe(false);
    setVisibility("hidden");
    expect(document.documentElement.hasAttribute(PAGE_HIDDEN_ATTRIBUTE)).toBe(true);
    setVisibility("visible");
    expect(document.documentElement.hasAttribute(PAGE_HIDDEN_ATTRIBUTE)).toBe(false);
    setVisibility("hidden");
    uninstall();
    expect(document.documentElement.hasAttribute(PAGE_HIDDEN_ATTRIBUTE)).toBe(false);
  });

  it("usePageHidden re-renders on visibility transitions", () => {
    const { result } = renderHook(() => usePageHidden());
    expect(result.current).toBe(false);
    act(() => setVisibility("hidden"));
    expect(result.current).toBe(true);
    act(() => setVisibility("visible"));
    expect(result.current).toBe(false);
  });
});
