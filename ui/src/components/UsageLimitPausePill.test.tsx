import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { AGENTS_AUTO_RESUME_ON_LIMIT_RESET_STORAGE_KEY } from "../lib/storageKeys";
import type { TerminalSession } from "../lib/types";
import {
  formatResetCountdown,
  loadAutoResumeOnLimitReset,
  saveAutoResumeOnLimitReset,
  usageLimitPauseStore,
  type UsageLimitPauseState,
} from "../lib/usageLimitAutoResume";
import { TerminalPane } from "./TerminalPane";
import { USAGE_LIMIT_PILL_HEIGHT, UsageLimitPausePill } from "./UsageLimitPausePill";

vi.mock("./NativeTerminalPane", () => ({
  NativeTerminalPane: ({ session }: { session: TerminalSession }) => (
    <div data-testid="native-terminal" data-backend-id={session.backendSessionId} tabIndex={-1} />
  ),
}));
vi.mock("./dag/DagPaneBadge", () => ({ DagPaneBadge: () => null }));

const BASE_MS = 1_800_000_000_000;

function samplePause(overrides: Partial<UsageLimitPauseState> = {}): UsageLimitPauseState {
  return {
    sessionId: "pane-1",
    provider: "claude",
    accountId: "claude-main",
    detectedAtMs: BASE_MS,
    expectedResetAtMs: BASE_MS + 15 * 60_000 + 30_000,
    pausedAtSeq: 4,
    phase: "waitingForReset",
    sessionOverride: null,
    fallbackAccountId: null,
    ...overrides,
  };
}

function localSession(overrides: Partial<TerminalSession> = {}): TerminalSession {
  return {
    id: "pane-1",
    workspaceId: "ws-local",
    cwd: "/srv/project",
    worktreePath: "/srv/project",
    worktree: null,
    backendSessionId: "backend-1",
    lifecycle: "running",
    agentType: "claude",
    ...overrides,
  } as TerminalSession;
}

describe("usageLimitAutoResume storage & helpers", () => {
  beforeEach(() => {
    localStorage.clear();
    usageLimitPauseStore.reset();
  });

  afterEach(() => {
    cleanup();
    usageLimitPauseStore.reset();
    localStorage.clear();
  });

  it("defaults ferryx.agents.autoResumeOnLimitReset to false and persists changes", () => {
    expect(AGENTS_AUTO_RESUME_ON_LIMIT_RESET_STORAGE_KEY).toBe("ferryx.agents.autoResumeOnLimitReset");
    expect(loadAutoResumeOnLimitReset()).toBe(false);

    // Invalid or non-"true" values stay opt-in false.
    localStorage.setItem(AGENTS_AUTO_RESUME_ON_LIMIT_RESET_STORAGE_KEY, "yes");
    expect(loadAutoResumeOnLimitReset()).toBe(false);

    saveAutoResumeOnLimitReset(true);
    expect(localStorage.getItem(AGENTS_AUTO_RESUME_ON_LIMIT_RESET_STORAGE_KEY)).toBe("true");
    expect(loadAutoResumeOnLimitReset()).toBe(true);

    saveAutoResumeOnLimitReset(false);
    expect(localStorage.getItem(AGENTS_AUTO_RESUME_ON_LIMIT_RESET_STORAGE_KEY)).toBe("false");
    expect(loadAutoResumeOnLimitReset()).toBe(false);
  });

  it("formats reset countdowns cleanly across hours, minutes, seconds, due, and unknown", () => {
    expect(formatResetCountdown(null, BASE_MS)).toBe("Waiting for quota reset");
    expect(formatResetCountdown(BASE_MS, BASE_MS)).toBe("Reset due — checking quota");
    expect(formatResetCountdown(BASE_MS - 1000, BASE_MS)).toBe("Reset due — checking quota");
    expect(formatResetCountdown(BASE_MS + 45_000, BASE_MS)).toBe("Resets in 45s");
    expect(formatResetCountdown(BASE_MS + 14 * 60_000 + 30_000, BASE_MS)).toBe("Resets in 14m 30s");
    expect(formatResetCountdown(BASE_MS + 2 * 3_600_000 + 15 * 60_000, BASE_MS)).toBe("Resets in 2h 15m");
  });
});

describe("UsageLimitPausePill", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(BASE_MS);
    localStorage.clear();
    usageLimitPauseStore.reset();
  });

  afterEach(() => {
    cleanup();
    vi.useRealTimers();
    usageLimitPauseStore.reset();
    localStorage.clear();
  });

  it("renders provider, account, live countdown, per-session toggle, and cancel button", () => {
    const onToggle = vi.fn();
    const onCancel = vi.fn();
    render(
      <UsageLimitPausePill
        pause={samplePause()}
        globalAutoResumeEnabled={true}
        onToggleSessionAutoResume={onToggle}
        onCancel={onCancel}
      />,
    );

    const pill = screen.getByTestId("usage-limit-pause-pill");
    expect(pill).toHaveAttribute("data-provider", "claude");
    expect(pill).toHaveAttribute("data-auto-resume", "on");
    expect(screen.getByTestId("usage-limit-account")).toHaveTextContent("claude-main");
    expect(screen.getByTestId("usage-limit-countdown")).toHaveTextContent("Auto-resume · Resets in 15m 30s");

    act(() => {
      vi.advanceTimersByTime(5_000);
    });
    expect(screen.getByTestId("usage-limit-countdown")).toHaveTextContent("Auto-resume · Resets in 15m 25s");

    const toggle = screen.getByRole("switch", { name: "Auto-resume this session on limit reset" });
    expect(toggle).toHaveAttribute("aria-checked", "true");
    fireEvent.click(toggle);
    expect(onToggle).toHaveBeenCalledWith(false);

    fireEvent.click(screen.getByRole("button", { name: "Cancel usage-limit auto-resume" }));
    expect(onCancel).toHaveBeenCalledTimes(1);
  });

  it("renders fallback account readiness when multi-account fallback is recommended", () => {
    render(
      <UsageLimitPausePill
        pause={samplePause({
          provider: "codex",
          accountId: "codex-a",
          phase: "fallbackRecommended",
          fallbackAccountId: "codex-backup",
        })}
        globalAutoResumeEnabled={true}
        onToggleSessionAutoResume={vi.fn()}
        onCancel={vi.fn()}
      />,
    );

    expect(screen.getByTestId("usage-limit-pause-pill")).toHaveAttribute("data-provider", "codex");
    expect(screen.getByTestId("usage-limit-countdown")).toHaveTextContent("Fallback ready: codex-backup");
  });

  it("docks cleanly in TerminalPane above the native viewport, toggles per-session, and dismisses on Cancel", () => {
    render(<TerminalPane session={localSession()} active />);
    const viewport = screen.getByTestId("terminal-native-viewport");
    expect(screen.queryByTestId("usage-limit-pause-pill")).toBeNull();
    expect(viewport).toHaveStyle({ top: "0px" });

    // Register a usage-limit pause while global setting is OFF (default).
    act(() => {
      usageLimitPauseStore.setPause(samplePause({ phase: "disabled" }));
    });
    const pill = screen.getByTestId("usage-limit-pause-pill");
    expect(pill).toHaveAttribute("data-auto-resume", "off");
    expect(viewport).toHaveStyle({ top: `${USAGE_LIMIT_PILL_HEIGHT}px` });
    expect(screen.getByTestId("usage-limit-countdown")).toHaveTextContent("Auto-resume off · Resets in 15m 30s");

    // One-click per-session toggle enables auto-resume for this pane only.
    const toggle = screen.getByRole("switch", { name: "Auto-resume this session on limit reset" });
    fireEvent.click(toggle);
    expect(pill).toHaveAttribute("data-auto-resume", "on");
    expect(screen.getByTestId("usage-limit-countdown")).toHaveTextContent("Auto-resume · Resets in 15m 30s");
    expect(loadAutoResumeOnLimitReset()).toBe(false);

    // Cancel dismisses immediately and restores native viewport top clearance to 0px.
    fireEvent.click(screen.getByRole("button", { name: "Cancel usage-limit auto-resume" }));
    expect(screen.queryByTestId("usage-limit-pause-pill")).toBeNull();
    expect(usageLimitPauseStore.getPause("pane-1")?.phase).toBe("cancelledByHumanInput");
    expect(viewport).toHaveStyle({ top: "0px" });
  });
});
