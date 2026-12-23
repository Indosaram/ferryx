import { invoke, isTauri } from "@tauri-apps/api/core";
import { useCallback, useEffect, useRef, useState } from "react";

import { AGENT_ACCOUNT_LAST_USED_STORAGE_KEY, getMigratedItem } from "./storageKeys";

// DTOs mirror `src-tauri/src/agent_accounts` and `src-tauri/src/ipc/agent_accounts.rs`. Accounts
// are named by opaque id only: no request built here ever carries a filesystem path.

export type AccountProvider = "claude" | "codex";

export const ACCOUNT_PROVIDERS: readonly AccountProvider[] = ["claude", "codex"];

export const PROVIDER_LABEL: Record<AccountProvider, string> = { claude: "Claude", codex: "Codex" };

/** Mirrors Rust `probe_claude::CLAUDE_PROBE_CADENCE_MS` / `probe_codex::CODEX_PROBE_CADENCE_MS`. */
export const PROVIDER_PROBE_CADENCE_MS: Readonly<Record<AccountProvider, number>> = {
  claude: 900_000,
  codex: 300_000,
};

/** The account provider an agent launches with, or null when accounts do not apply to it. */
export function accountProviderOf(agentName: string): AccountProvider | null {
  const name = agentName.trim().toLowerCase();
  return name === "claude" || name === "codex" ? name : null;
}

export const AGENT_ACCOUNTS_CHANGED_EVENT = "ferryx:agent-accounts-changed";
const AGENT_ACCOUNTS_BROADCAST_CHANNEL = "ferryx:agent-accounts";
const WINDOW_BROADCAST_SENDER = `${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`;

export function notifyAgentAccountsChanged(): void {
  if (typeof window !== "undefined") {
    window.dispatchEvent(new CustomEvent(AGENT_ACCOUNTS_CHANGED_EVENT));
  }
  if (typeof BroadcastChannel !== "undefined") {
    try {
      const channel = new BroadcastChannel(AGENT_ACCOUNTS_BROADCAST_CHANNEL);
      channel.postMessage({ type: "changed", sender: WINDOW_BROADCAST_SENDER });
      channel.close();
    } catch {
      // BroadcastChannel unavailable or closed in this runtime; same-window event already fired.
    }
  }
}

/** `QuotaStatus`: only `fresh` numbers are current; every other state is explicitly not `0%`. */
export type QuotaStatus =
  | { state: "fresh" }
  | { state: "stale" }
  | { state: "unknown" }
  | { state: "probeDisabled" }
  | { state: "probeBlocked"; reason: string }
  | { state: "probeError"; code: string };

export type QuotaSnapshot = {
  fiveHourRemainingPct: number | null;
  weeklyRemainingPct: number | null;
  resetsAtMs: number | null;
  weeklyResetsAtMs?: number | null;
  sampledAtMs: number;
  status: QuotaStatus;
};

export type AgentAccountProfile = {
  id: string;
  provider: AccountProvider;
  label: string;
  enabled: boolean;
  claudeUsageProbeOptIn: boolean;
  /** Always the validated account id; the daemon derives the real home from it. */
  homeDirName: string;
  createdAtMs: number;
  lastQuota?: QuotaSnapshot | null;
  /** Automatic routing skips the profile until then; manual launches ignore it. */
  quotaBlockedUntilMs?: number | null;
};

export type AgentAccountsView = {
  profiles: AgentAccountProfile[];
  fallbackChains: Partial<Record<AccountProvider, string[]>>;
};

/** `UpsertAccountRequest` (`deny_unknown_fields`): exactly these keys, never a home path. */
export type UpsertAccountRequest = {
  id: string;
  provider: AccountProvider;
  label?: string;
  enabled?: boolean;
  claudeUsageProbeOptIn?: boolean;
};

/** One host's answer to a fleet toggle (`FleetToggleReport`). */
export type FleetToggleReport = { hostId: string; ok: boolean; code: string | null };

export type AgentAccountsApi = {
  list: () => Promise<AgentAccountsView>;
  upsert: (request: UpsertAccountRequest) => Promise<AgentAccountProfile>;
  remove: (accountId: string) => Promise<boolean>;
  setChain: (provider: AccountProvider, accountIds: readonly string[]) => Promise<string[]>;
  probeNow: (accountId: string) => Promise<QuotaSnapshot>;
  toggle: (accountId: string, enabled: boolean) => Promise<AgentAccountProfile>;
};

function upsertBody(request: UpsertAccountRequest): UpsertAccountRequest {
  const body: UpsertAccountRequest = { id: request.id, provider: request.provider };
  if (request.label !== undefined) body.label = request.label;
  if (request.enabled !== undefined) body.enabled = request.enabled;
  if (request.claudeUsageProbeOptIn !== undefined) body.claudeUsageProbeOptIn = request.claudeUsageProbeOptIn;
  return body;
}

export const agentAccountsApi: AgentAccountsApi = {
  list: () => invoke<AgentAccountsView>("cmd_agent_accounts_list"),
  upsert: async (request) => {
    const profile = await invoke<AgentAccountProfile>("cmd_agent_accounts_upsert", { request: upsertBody(request) });
    notifyAgentAccountsChanged();
    return profile;
  },
  remove: async (accountId) => {
    const removed = await invoke<boolean>("cmd_agent_accounts_delete", { accountId });
    notifyAgentAccountsChanged();
    return removed;
  },
  setChain: async (provider, accountIds) => {
    const chain = await invoke<string[]>("cmd_agent_accounts_set_chain", { provider, accountIds: [...accountIds] });
    notifyAgentAccountsChanged();
    return chain;
  },
  probeNow: async (accountId) => {
    const quota = await invoke<QuotaSnapshot>("cmd_agent_accounts_probe_now", { accountId });
    notifyAgentAccountsChanged();
    return quota;
  },
  toggle: async (accountId, enabled) => {
    const profile = await invoke<AgentAccountProfile>("cmd_agent_accounts_toggle", { accountId, enabled });
    notifyAgentAccountsChanged();
    return profile;
  },
};

/**
 * Evaluates a cached quota reading at `nowMs`, mirroring Rust `QuotaSnapshot::effective`: a
 * `fresh` snapshot older than three provider cadences downgrades to `stale` so long-lived windows
 * never display stale remaining percentages or exhaustion flags as current.
 */
export function effectiveQuotaSnapshot(
  provider: AccountProvider,
  quota: QuotaSnapshot | null | undefined,
  nowMs = Date.now(),
): QuotaSnapshot | null | undefined {
  if (!quota || quota.status.state !== "fresh") return quota;
  const staleAfterMs = PROVIDER_PROBE_CADENCE_MS[provider] * 3;
  if (nowMs - quota.sampledAtMs > staleAfterMs) {
    return { ...quota, status: { state: "stale" } };
  }
  return quota;
}

/** Native menu label for a named account profile, with current-age quota and enabled cues. */
export function formatAccountMenuLabel(
  agentLabel: string,
  profile: AgentAccountProfile,
  nowMs = Date.now(),
): string {
  const base = `${agentLabel} — ${profile.label}`;
  const effectiveQuota = effectiveQuotaSnapshot(profile.provider, profile.lastQuota, nowMs);
  const hints: string[] = [];
  if (isQuotaExhausted(effectiveQuota)) {
    hints.push("Exhausted");
  } else if (isQuotaBlocked(profile, nowMs)) {
    hints.push("Paused");
  } else if (effectiveQuota?.status.state === "fresh") {
    const values = [effectiveQuota.fiveHourRemainingPct, effectiveQuota.weeklyRemainingPct].filter(
      (pct): pct is number => pct !== null && pct !== undefined && Number.isFinite(pct),
    );
    if (values.length > 0) {
      const minPct = Math.min(...values);
      if (minPct > 0 && Math.round(minPct) === 0) {
        hints.push("<1%");
      } else {
        const text = remainingPercentText(effectiveQuota, minPct);
        if (text !== "—") hints.push(text);
      }
    }
  }
  if (!profile.enabled) hints.push("Off");
  return hints.length > 0 ? `${base} (${hints.join(" · ")})` : base;
}

const EMPTY_PROFILES: readonly AgentAccountProfile[] = [];

function defaultLoadAccountProfiles(): Promise<readonly AgentAccountProfile[]> {
  if (!isTauri()) return Promise.resolve(EMPTY_PROFILES);
  return agentAccountsApi.list().then((view) => view.profiles);
}

/**
 * Keeps a lightweight cache of saved local account profiles in sync with Settings edits, other
 * desktop windows, background quota probes, and remote toggles (via focus/visibility refreshes)
 * so native menus build account entries synchronously with zero async delay on click.
 */
export function useAgentAccountProfiles(
  enabled: boolean,
  loadProfiles: () => Promise<readonly AgentAccountProfile[]> = defaultLoadAccountProfiles,
): readonly AgentAccountProfile[] {
  const [profiles, setProfiles] = useState<readonly AgentAccountProfile[]>(EMPTY_PROFILES);
  const loadRef = useRef(loadProfiles);
  loadRef.current = loadProfiles;

  useEffect(() => {
    if (!enabled) {
      setProfiles(EMPTY_PROFILES);
      return;
    }
    let live = true;
    let requestSeq = 0;
    let inFlight = false;
    let lastFocusRefreshAt = 0;
    const FOCUS_REFRESH_COOLDOWN_MS = 500;
    const refresh = (fromFocus = false) => {
      if (fromFocus) {
        const now = Date.now();
        if (inFlight || now - lastFocusRefreshAt < FOCUS_REFRESH_COOLDOWN_MS) return;
        lastFocusRefreshAt = now;
      }
      const seq = ++requestSeq;
      inFlight = true;
      let pending: Promise<readonly AgentAccountProfile[]>;
      try {
        pending = Promise.resolve(loadRef.current());
      } catch {
        inFlight = false;
        return;
      }
      void pending
        .then((next) => {
          if (live && seq === requestSeq) {
            setProfiles(Array.isArray(next) ? next : EMPTY_PROFILES);
          }
        })
        .catch(() => {
          // Retain the last known profile list on transient background refresh errors.
        })
        .finally(() => {
          if (seq === requestSeq) inFlight = false;
        });
    };
    const onChanged = () => refresh(false);
    const onFocus = () => refresh(true);
    const onVisibilityChange = () => {
      if (typeof document === "undefined" || document.visibilityState === "visible") refresh(true);
    };
    refresh(false);
    window.addEventListener(AGENT_ACCOUNTS_CHANGED_EVENT, onChanged);
    window.addEventListener("focus", onFocus);
    if (typeof document !== "undefined") {
      document.addEventListener("visibilitychange", onVisibilityChange);
    }
    let channel: BroadcastChannel | null = null;
    if (typeof BroadcastChannel !== "undefined") {
      try {
        channel = new BroadcastChannel(AGENT_ACCOUNTS_BROADCAST_CHANNEL);
        channel.onmessage = (event: MessageEvent<{ sender?: string }>) => {
          // Same-window notifications already ran via AGENT_ACCOUNTS_CHANGED_EVENT.
          if (event.data?.sender === WINDOW_BROADCAST_SENDER) return;
          refresh(false);
        };
      } catch {
        channel = null;
      }
    }
    return () => {
      live = false;
      requestSeq += 1;
      inFlight = false;
      window.removeEventListener(AGENT_ACCOUNTS_CHANGED_EVENT, onChanged);
      window.removeEventListener("focus", onFocus);
      if (typeof document !== "undefined") {
        document.removeEventListener("visibilitychange", onVisibilityChange);
      }
      channel?.close();
    };
  }, [enabled]);

  return profiles;
}

const RESERVED_NAMES = new Set([
  "con", "prn", "aux", "nul",
  ...Array.from({ length: 9 }, (_, index) => `com${index + 1}`),
  ...Array.from({ length: 9 }, (_, index) => `lpt${index + 1}`),
]);

/** `store::validate_account_id`: `[a-zA-Z0-9][a-zA-Z0-9_-]{0,63}`, not a Windows device name. */
export function isValidAccountId(id: string): boolean {
  return /^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$/.test(id) && !RESERVED_NAMES.has(id.toLowerCase());
}

/** A machine-readable code only: anything else (paths, prose, control chars) collapses. */
export function safeErrorCode(value: unknown, fallback = "UNKNOWN_ERROR"): string {
  return typeof value === "string" && /^[A-Z][A-Z0-9_]{0,63}$/.test(value) ? value : fallback;
}

/** The account code of a structured IPC error (`details.code`), else its top-level code. */
export function accountErrorCode(error: unknown, fallback = "UNKNOWN_ERROR"): string {
  if (typeof error === "string") return safeErrorCode(error, fallback);
  if (!error || typeof error !== "object") return fallback;
  const details = (error as { details?: unknown }).details;
  if (details && typeof details === "object" && "code" in details) {
    const code = safeErrorCode((details as { code?: unknown }).code, "");
    if (code !== "") return code;
  }
  return safeErrorCode((error as { code?: unknown }).code, fallback);
}

export type QuotaBadgeKind =
  | "fresh"
  | "stale"
  | "unknown"
  | "probeDisabled"
  | "probeBlocked"
  | "probeError";

export type QuotaBadge = { kind: QuotaBadgeKind; label: string; detail: string | null };

export function quotaBadge(quota: QuotaSnapshot | null | undefined): QuotaBadge {
  const status = quota?.status ?? { state: "unknown" as const };
  switch (status.state) {
    case "fresh":
      return { kind: "fresh", label: "Fresh", detail: null };
    case "stale":
      return { kind: "stale", label: "Stale", detail: "The last reading is too old to trust." };
    case "unknown":
      return { kind: "unknown", label: "Unknown", detail: "Never sampled." };
    case "probeDisabled":
      return { kind: "probeDisabled", label: "Probe disabled", detail: "Quota probing is off for this profile." };
    case "probeBlocked":
      return { kind: "probeBlocked", label: "Probe blocked", detail: safeErrorCode(status.reason, "INTERACTIVE_PROMPT_REQUIRED") };
    case "probeError":
      return { kind: "probeError", label: "Probe error", detail: safeErrorCode(status.code) };
  }
}

/**
 * A remaining-quota figure for display. Only a `fresh` reading shows a number; an unknown,
 * stale, disabled, blocked or failed reading is `"—"`, never `"0%"`.
 */
export function remainingPercentText(quota: QuotaSnapshot | null | undefined, pct: number | null | undefined): string {
  if (!quota || quota.status.state !== "fresh") return "—";
  if (pct === null || pct === undefined || !Number.isFinite(pct)) return "—";
  return `${Math.round(Math.min(100, Math.max(0, pct)))}%`;
}

/** A fresh reading with a window at zero: informational only, never a launch block. */
export function isQuotaExhausted(quota: QuotaSnapshot | null | undefined): boolean {
  if (!quota || quota.status.state !== "fresh") return false;
  return [quota.fiveHourRemainingPct, quota.weeklyRemainingPct].some((pct) => pct !== null && pct <= 0);
}

export function isQuotaBlocked(profile: Pick<AgentAccountProfile, "quotaBlockedUntilMs">, nowMs: number): boolean {
  return profile.quotaBlockedUntilMs !== null && profile.quotaBlockedUntilMs !== undefined && nowMs < profile.quotaBlockedUntilMs;
}

type StorageLike = Pick<Storage, "getItem" | "setItem">;

function defaultStorage(): StorageLike | null {
  return typeof window !== "undefined" && window.localStorage ? window.localStorage : null;
}

function readLastUsedMap(storage: StorageLike | null): Partial<Record<AccountProvider, string>> {
  const raw = getMigratedItem(AGENT_ACCOUNT_LAST_USED_STORAGE_KEY, storage);
  if (!raw) return {};
  try {
    const parsed: unknown = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return {};
    const map: Partial<Record<AccountProvider, string>> = {};
    for (const provider of ACCOUNT_PROVIDERS) {
      const id = (parsed as Record<string, unknown>)[provider];
      if (typeof id === "string" && isValidAccountId(id)) map[provider] = id;
    }
    return map;
  } catch {
    return {};
  }
}

/** The account the person picked last for `provider` (`ferryx.agentAccount.lastUsed`). */
export function readLastUsedAccount(provider: AccountProvider, storage: StorageLike | null = defaultStorage()): string | null {
  return readLastUsedMap(storage)[provider] ?? null;
}

/** Remembers a manual pick; `null` (the default account) forgets it. */
export function writeLastUsedAccount(
  provider: AccountProvider,
  accountId: string | null,
  storage: StorageLike | null = defaultStorage(),
): void {
  if (!storage) return;
  const map = readLastUsedMap(storage);
  if (accountId === null || !isValidAccountId(accountId)) delete map[provider];
  else map[provider] = accountId;
  try {
    storage.setItem(AGENT_ACCOUNT_LAST_USED_STORAGE_KEY, JSON.stringify(map));
  } catch {
    // Disabled or full storage: the pick still applies to this launch.
  }
}

/** Enables or disables one account on one host; rejects with a structured error or code. */
export type HostAccountToggle = (
  hostId: string,
  provider: AccountProvider,
  accountId: string,
  enabled: boolean,
) => Promise<void>;

/**
 * `ipc::agent_accounts::toggle_fleet_account` on the client: every host is tried and reported;
 * a failed host never stops the rest, and an invalid id reaches no host at all.
 */
export async function toggleFleetAccount(
  hostIds: readonly string[],
  provider: AccountProvider,
  accountId: string,
  enabled: boolean,
  toggleOnHost: HostAccountToggle,
): Promise<FleetToggleReport[]> {
  if (!isValidAccountId(accountId)) {
    return hostIds.map((hostId) => ({ hostId, ok: false, code: "INVALID_ACCOUNT_ID" }));
  }
  return await Promise.all(
    hostIds.map(async (hostId): Promise<FleetToggleReport> => {
      try {
        await toggleOnHost(hostId, provider, accountId, enabled);
        return { hostId, ok: true, code: null };
      } catch (error) {
        return { hostId, ok: false, code: accountErrorCode(error, "HOST_TOGGLE_FAILED") };
      }
    }),
  );
}

export type FleetToggleSummary = {
  accountId: string;
  enabled: boolean;
  succeeded: string[];
  failed: { hostId: string; code: string }[];
};

function fleetKey(hostId: string, accountId: string): string {
  return `${hostId}\u0000${accountId}`;
}

/**
 * Per-host account switches with an optimistic override: a toggle flips every named host at
 * once, then rolls back only the hosts that reported a failure. Succeeded hosts stay flipped.
 */
export function useFleetAccountToggles(toggleOnHost: HostAccountToggle | undefined) {
  const [overrides, setOverrides] = useState<Readonly<Record<string, boolean>>>({});
  const [pending, setPending] = useState<ReadonlySet<string>>(() => new Set());
  const [summary, setSummary] = useState<FleetToggleSummary | null>(null);
  const overridesRef = useRef(overrides);
  overridesRef.current = overrides;
  // Latest toggle sequence per host/account: an older request never rolls back or un-pends a newer one.
  const seqRef = useRef(new Map<string, number>());

  const enabledOn = useCallback(
    (hostId: string, profile: Pick<AgentAccountProfile, "id" | "enabled">) =>
      overrides[fleetKey(hostId, profile.id)] ?? profile.enabled,
    [overrides],
  );

  const isPending = useCallback(
    (hostId: string, accountId: string) => pending.has(fleetKey(hostId, accountId)),
    [pending],
  );

  const toggle = useCallback(
    async (hostIds: readonly string[], profile: Pick<AgentAccountProfile, "id" | "provider">, enabled: boolean) => {
      if (!toggleOnHost || hostIds.length === 0) return [];
      const keys = hostIds.map((hostId) => fleetKey(hostId, profile.id));
      const previous = new Map(keys.map((key) => [key, overridesRef.current[key]]));
      const seqs = new Map(
        keys.map((key) => {
          const seq = (seqRef.current.get(key) ?? 0) + 1;
          seqRef.current.set(key, seq);
          return [key, seq];
        }),
      );
      const isLatest = (key: string) => seqRef.current.get(key) === seqs.get(key);
      setOverrides((prev) => {
        const next: Record<string, boolean> = { ...prev };
        keys.forEach((key) => {
          next[key] = enabled;
        });
        return next;
      });
      setPending((prev) => new Set([...prev, ...keys]));
      setSummary(null);
      const reports = await toggleFleetAccount(hostIds, profile.provider, profile.id, enabled, toggleOnHost);
      const failed = reports.filter((report) => !report.ok);
      if (failed.length > 0) {
        setOverrides((prev) => {
          const next: Record<string, boolean> = { ...prev };
          failed.forEach((report) => {
            const key = fleetKey(report.hostId, profile.id);
            if (!isLatest(key)) return;
            const before = previous.get(key);
            if (before === undefined) delete next[key];
            else next[key] = before;
          });
          return next;
        });
        setSummary({
          accountId: profile.id,
          enabled,
          succeeded: reports.filter((report) => report.ok).map((report) => report.hostId),
          failed: failed.map((report) => ({ hostId: report.hostId, code: report.code ?? "HOST_TOGGLE_FAILED" })),
        });
      }
      setPending((prev) => {
        const next = new Set(prev);
        keys.forEach((key) => {
          if (isLatest(key)) next.delete(key);
        });
        return next;
      });
      return reports;
    },
    [toggleOnHost],
  );

  return { enabledOn, isPending, toggle, summary, dismissSummary: () => setSummary(null) };
}
