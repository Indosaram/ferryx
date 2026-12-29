import { act, cleanup, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { PAGE_HIDDEN_ATTRIBUTE } from "../../lib/pageVisibility";
import {
  observeSupervisorChatEvent,
  resetSupervisorMoodStoreForTest,
} from "../../lib/supervisorMoodStore";
import {
  getActiveAvatarClockSubscriberCountForTest,
  SupervisorAvatar,
} from "./SupervisorAvatar";

afterEach(() => {
  cleanup();
  resetSupervisorMoodStoreForTest();
  document.documentElement.removeAttribute(PAGE_HIDDEN_ATTRIBUTE);
  vi.unstubAllGlobals();
});

describe("SupervisorAvatar", () => {
  it("renders all five procedural mood states and subscribes to live mood store", () => {
    const moods = ["blocked", "working", "thinking", "done", "idle"] as const;
    for (const mood of moods) {
      const { unmount } = render(<SupervisorAvatar mood={mood} label={`Supervisor ${mood}`} />);
      const el = screen.getByTestId("supervisor-avatar");
      expect(el).toHaveAttribute("data-mood", mood);
      expect(el).toHaveAttribute("aria-label", `Supervisor ${mood}`);
      unmount();
    }

    render(<SupervisorAvatar supervisorId="bot-live" />);
    expect(screen.getByTestId("supervisor-avatar")).toHaveAttribute("data-mood", "idle");

    act(() => {
      observeSupervisorChatEvent("bot-live", {
        kind: "turnUser",
        threadId: "t1",
        turnId: "u1",
        requestId: "r1",
        content: "status?",
        createdAt: "2026-12-25T00:00:00Z",
      });
    });
    expect(screen.getByTestId("supervisor-avatar")).toHaveAttribute("data-mood", "thinking");
  });

  it("shares a single requestAnimationFrame clock and parks offscreen avatars via IntersectionObserver", () => {
    const callbacks: IntersectionObserverCallback[] = [];
    vi.stubGlobal(
      "IntersectionObserver",
      class {
        constructor(cb: IntersectionObserverCallback) {
          callbacks.push(cb);
        }
        observe() {}
        unobserve() {}
        disconnect() {}
      },
    );
    const rafSpy = vi.spyOn(globalThis, "requestAnimationFrame").mockImplementation(() => 42);
    const cafSpy = vi.spyOn(globalThis, "cancelAnimationFrame").mockImplementation(() => undefined);

    const { unmount } = render(
      <>
        <SupervisorAvatar mood="working" />
        <SupervisorAvatar mood="thinking" />
        <SupervisorAvatar mood="idle" />
      </>,
    );

    // Only the two animated moods subscribe, sharing ONE requestAnimationFrame loop.
    expect(getActiveAvatarClockSubscriberCountForTest()).toBe(2);
    expect(rafSpy).toHaveBeenCalledTimes(1);

    // Park both animated avatars offscreen via IntersectionObserver.
    act(() => {
      for (const cb of callbacks) {
        cb([{ isIntersecting: false } as IntersectionObserverEntry], {} as IntersectionObserver);
      }
    });
    expect(getActiveAvatarClockSubscriberCountForTest()).toBe(0);
    expect(cafSpy).toHaveBeenCalledWith(42);

    unmount();
  });

  it("halts animation under prefers-reduced-motion and respects data-page-hidden", () => {
    vi.stubGlobal(
      "matchMedia",
      vi.fn((query: string) => ({ matches: query.includes("prefers-reduced-motion") })),
    );
    render(<SupervisorAvatar mood="working" />);
    expect(getActiveAvatarClockSubscriberCountForTest()).toBe(0);

    cleanup();
    vi.unstubAllGlobals();
    document.documentElement.setAttribute(PAGE_HIDDEN_ATTRIBUTE, "");
    const rafSpy = vi.spyOn(globalThis, "requestAnimationFrame").mockImplementation(() => 99);
    render(<SupervisorAvatar mood="working" />);
    expect(rafSpy).not.toHaveBeenCalled();
  });
});
