// Copyright 2026 Maho Browser. All rights reserved.

import { renderHook, act } from "@testing-library/react";
import { StrictMode } from "react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { resetMailSurfaceOwnershipForTests, useOwnsMailSurface } from "../surfaceOwnership";

describe("mail surface ownership", () => {
  beforeEach(() => {
    resetMailSurfaceOwnershipForTests();
  });

  afterEach(() => {
    resetMailSurfaceOwnershipForTests();
  });

  it("lets the first mounted surface own notifications", () => {
    const { result } = renderHook(() => useOwnsMailSurface());
    expect(result.current()).toBe(true);
  });

  it("keeps a later surface silent while the first is mounted", () => {
    const first = renderHook(() => useOwnsMailSurface());
    const second = renderHook(() => useOwnsMailSurface());

    expect(first.result.current()).toBe(true);
    expect(second.result.current()).toBe(false);
  });

  it("hands ownership to a surviving surface once the owner unmounts", () => {
    const first = renderHook(() => useOwnsMailSurface());
    const second = renderHook(() => useOwnsMailSurface());

    expect(second.result.current()).toBe(false);

    act(() => {
      first.unmount();
    });

    expect(second.result.current()).toBe(true);
  });

  it("drops ownership when the last surface unmounts", () => {
    const only = renderHook(() => useOwnsMailSurface());
    expect(only.result.current()).toBe(true);

    act(() => {
      only.unmount();
    });

    // A surface that mounts after the owner is gone is the new owner, so the
    // claim list cannot leak the unmounted surface's slot.
    const later = renderHook(() => useOwnsMailSurface());
    expect(later.result.current()).toBe(true);
  });

  it("survives the double mount/unmount StrictMode performs", () => {
    const first = renderHook(() => useOwnsMailSurface(), { wrapper: StrictMode });
    const second = renderHook(() => useOwnsMailSurface(), { wrapper: StrictMode });

    // StrictMode runs an effect, tears it down and runs it again. Re-registering
    // must not leave a duplicate claim or move ownership to the later surface.
    expect(first.result.current()).toBe(true);
    expect(second.result.current()).toBe(false);

    act(() => {
      first.unmount();
    });

    expect(second.result.current()).toBe(true);
  });

  it("keeps one owner across repeated mounts and unmounts", () => {
    const first = renderHook(() => useOwnsMailSurface());
    const second = renderHook(() => useOwnsMailSurface());

    act(() => {
      second.unmount();
    });
    const third = renderHook(() => useOwnsMailSurface());

    expect(first.result.current()).toBe(true);
    expect(third.result.current()).toBe(false);
  });
});
