import { act, renderHook } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import {
  PROVIDER_PROBE_CADENCE_MS,
  accountProviderOf,
  effectiveQuotaSnapshot,
  formatAccountMenuLabel,
  notifyAgentAccountsChanged,
  quotaBadge,
  useAgentAccountProfiles,
  type AgentAccountProfile,
} from "./agentAccounts";

function profile(overrides: Partial<AgentAccountProfile> = {}): AgentAccountProfile {
  return {
    id: "work",
    provider: "claude",
    label: "Work",
    enabled: true,
    claudeUsageProbeOptIn: true,
    homeDirName: "work",
    createdAtMs: 1,
    ...overrides,
  };
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<T>((yes, no) => {
    resolve = yes;
    reject = no;
  });
  return { promise, resolve, reject };
}

afterEach(() => {
  vi.restoreAllMocks();
});

describe("accountProviderOf", () => {
  it("recognizes claude and codex case-insensitively and returns null for others", () => {
    expect(accountProviderOf("claude")).toBe("claude");
    expect(accountProviderOf("  Codex ")).toBe("codex");
    expect(accountProviderOf("aider")).toBeNull();
    expect(accountProviderOf("omo")).toBeNull();
  });
});

describe("effectiveQuotaSnapshot & formatAccountMenuLabel", () => {
  const nowMs = 10_000_000;

  it("downgrades fresh readings older than three provider cadences to stale", () => {
    const freshCodex = {
      fiveHourRemainingPct: 64,
      weeklyRemainingPct: 90,
      resetsAtMs: null,
      sampledAtMs: nowMs - PROVIDER_PROBE_CADENCE_MS.codex * 3,
      status: { state: "fresh" as const },
    };
    expect(effectiveQuotaSnapshot("codex", freshCodex, nowMs)?.status.state).toBe("fresh");

    const agedCodex = {
      ...freshCodex,
      sampledAtMs: nowMs - PROVIDER_PROBE_CADENCE_MS.codex * 3 - 1,
    };
    expect(effectiveQuotaSnapshot("codex", agedCodex, nowMs)?.status.state).toBe("stale");
  });

  it("formats current quota, exhaustion, staleness, and disabled status cleanly", () => {
    expect(
      formatAccountMenuLabel(
        "Claude",
        profile({
          lastQuota: {
            fiveHourRemainingPct: 78,
            weeklyRemainingPct: 92,
            resetsAtMs: null,
            sampledAtMs: nowMs - 60_000,
            status: { state: "fresh" },
          },
        }),
        nowMs,
      ),
    ).toBe("Claude — Work (78%)");

    // Stale-by-age readings must not render as percentages or Exhausted.
    expect(
      formatAccountMenuLabel(
        "Claude",
        profile({
          lastQuota: {
            fiveHourRemainingPct: 0,
            weeklyRemainingPct: 0,
            resetsAtMs: null,
            sampledAtMs: nowMs - PROVIDER_PROBE_CADENCE_MS.claude * 3 - 10,
            status: { state: "fresh" },
          },
        }),
        nowMs,
      ),
    ).toBe("Claude — Work");

    expect(
      formatAccountMenuLabel(
        "Codex",
        profile({
          id: "team",
          provider: "codex",
          label: "Team",
          enabled: false,
          lastQuota: {
            fiveHourRemainingPct: 0,
            weeklyRemainingPct: 40,
            resetsAtMs: null,
            sampledAtMs: nowMs - 10_000,
            status: { state: "fresh" },
          },
        }),
        nowMs,
      ),
    ).toBe("Codex — Team (Exhausted · Off)");

    expect(
      formatAccountMenuLabel("Claude", profile({ enabled: false, lastQuota: null }), nowMs),
    ).toBe("Claude — Work (Off)");

    expect(
      formatAccountMenuLabel(
        "Claude",
        profile({
          quotaBlockedUntilMs: nowMs + 60_000,
          lastQuota: {
            fiveHourRemainingPct: 20,
            weeklyRemainingPct: 80,
            resetsAtMs: null,
            sampledAtMs: nowMs - 10_000,
            status: { state: "fresh" },
          },
        }),
        nowMs,
      ),
    ).toBe("Claude — Work (Paused)");

    expect(
      formatAccountMenuLabel(
        "Codex",
        profile({
          provider: "codex",
          label: "Low",
          lastQuota: {
            fiveHourRemainingPct: 0.2,
            weeklyRemainingPct: 40,
            resetsAtMs: null,
            sampledAtMs: nowMs - 10_000,
            status: { state: "fresh" },
          },
        }),
        nowMs,
      ),
    ).toBe("Codex — Low (<1%)");
  });
});

describe("useAgentAccountProfiles", () => {
  it("loads profiles, refreshes on account-change events and window focus, and ignores out-of-order replies", async () => {
    const first = deferred<readonly AgentAccountProfile[]>();
    const second = deferred<readonly AgentAccountProfile[]>();
    const third = deferred<readonly AgentAccountProfile[]>();
    const loadProfiles = vi
      .fn<() => Promise<readonly AgentAccountProfile[]>>()
      .mockReturnValueOnce(first.promise)
      .mockReturnValueOnce(second.promise)
      .mockReturnValueOnce(third.promise);

    const { result, unmount } = renderHook(
      ({ enabled }) => useAgentAccountProfiles(enabled, loadProfiles),
      { initialProps: { enabled: true } },
    );
    expect(loadProfiles).toHaveBeenCalledTimes(1);

    // Trigger a newer refresh before the initial request settles.
    act(() => {
      notifyAgentAccountsChanged();
    });
    expect(loadProfiles).toHaveBeenCalledTimes(2);

    const newerProfile = profile({ id: "newer", label: "Newer" });
    await act(async () => {
      second.resolve([newerProfile]);
      await second.promise;
    });
    expect(result.current).toEqual([newerProfile]);

    // Stale first reply must not clobber the newer list.
    await act(async () => {
      first.resolve([profile({ id: "stale", label: "Stale" })]);
      await first.promise;
    });
    expect(result.current).toEqual([newerProfile]);

    // Focus + immediate visibilitychange coalesce so focus restoration never double-reads disk.
    act(() => {
      window.dispatchEvent(new Event("focus"));
      document.dispatchEvent(new Event("visibilitychange"));
    });
    expect(loadProfiles).toHaveBeenCalledTimes(3);
    await act(async () => {
      third.reject(new Error("transient daemon blip"));
      await third.promise.catch(() => undefined);
    });
    expect(result.current).toEqual([newerProfile]);

    unmount();
    act(() => {
      notifyAgentAccountsChanged();
      window.dispatchEvent(new Event("focus"));
    });
    expect(loadProfiles).toHaveBeenCalledTimes(3);
  });

  it("clears profiles and skips loading when disabled", () => {
    const loadProfiles = vi.fn(async () => [profile()]);
    const { result } = renderHook(() => useAgentAccountProfiles(false, loadProfiles));
    expect(result.current).toEqual([]);
    expect(loadProfiles).not.toHaveBeenCalled();
  });
});

describe("quotaBadge", () => {
  it("returns plain text labels and details for blocked and error states without raw codes", () => {
    const blocked = quotaBadge({
      fiveHourRemainingPct: null,
      weeklyRemainingPct: null,
      resetsAtMs: null,
      sampledAtMs: 1,
      status: { state: "probeBlocked", reason: "INTERACTIVE_PROMPT_REQUIRED" },
    });
    expect(blocked.label).toBe("Probe blocked · Sign-in needed");
    expect(blocked.detail).toBe("Sign in to this account to check quota.");
    expect(blocked.detail).not.toContain("INTERACTIVE_PROMPT_REQUIRED");
    expect(blocked.code).toBe("INTERACTIVE_PROMPT_REQUIRED");

    const timedOut = quotaBadge({
      fiveHourRemainingPct: null,
      weeklyRemainingPct: null,
      resetsAtMs: null,
      sampledAtMs: 1,
      status: { state: "probeError", code: "PROBE_TIMEOUT" },
    });
    expect(timedOut.label).toBe("Probe error · Timed out");
    expect(timedOut.detail).toBe("Quota check timed out. Try again in a moment.");
    expect(timedOut.detail).not.toContain("PROBE_TIMEOUT");
    expect(timedOut.code).toBe("PROBE_TIMEOUT");

    const unknownErr = quotaBadge({
      fiveHourRemainingPct: null,
      weeklyRemainingPct: null,
      resetsAtMs: null,
      sampledAtMs: 1,
      status: { state: "probeError", code: "WEIRD_BACKEND_ERR" },
    });
    expect(unknownErr.label).toBe("Probe error");
    expect(unknownErr.detail).toBe("Couldn't check quota right now.");
    expect(unknownErr.detail).not.toContain("WEIRD_BACKEND_ERR");
  });
});
