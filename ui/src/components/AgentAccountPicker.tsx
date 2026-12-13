// The launch sheet's account choice. A manual launch is the person's explicit decision, so no
// option is ever disabled: exhausted, stale, quota-blocked or switched-off profiles only carry
// an informational badge.
import { useId, useState } from "react";

import {
  PROVIDER_LABEL,
  isQuotaBlocked,
  isQuotaExhausted,
  quotaBadge,
  readLastUsedAccount,
  writeLastUsedAccount,
  type AccountProvider,
  type AgentAccountProfile,
} from "../lib/agentAccounts";
import { cn } from "../lib/cn";

type StorageLike = Pick<Storage, "getItem" | "setItem">;

function statusBadges(profile: AgentAccountProfile, nowMs: number): string[] {
  const badges: string[] = [];
  if (!profile.enabled) badges.push("Off for automatic routing");
  if (isQuotaBlocked(profile, nowMs)) badges.push("Auto-routing paused");
  if (isQuotaExhausted(profile.lastQuota)) badges.push("Exhausted");
  const quota = quotaBadge(profile.lastQuota);
  if (quota.kind !== "fresh") badges.push(quota.label);
  return badges;
}

export function AgentAccountPicker({
  provider,
  profiles,
  value,
  onChange,
  onLaunch,
  now = Date.now,
  storage,
}: {
  provider: AccountProvider;
  profiles: readonly AgentAccountProfile[];
  /** Controlled choice; omitted, the last manual pick for `provider` is preselected. */
  value?: string | null;
  onChange?: (accountId: string | null) => void;
  onLaunch?: (accountId: string | null) => void;
  now?: () => number;
  /** Where the last manual pick is remembered; defaults to the browser's storage. */
  storage?: StorageLike | null;
}) {
  const options = profiles.filter((profile) => profile.provider === provider);
  const [internal, setInternal] = useState<string | null>(() => {
    const last = readLastUsedAccount(provider, storage);
    return last !== null && options.some((profile) => profile.id === last) ? last : null;
  });
  const selected = value !== undefined ? value : internal;
  const groupName = useId();
  const nowMs = now();

  const choose = (accountId: string | null) => {
    setInternal(accountId);
    writeLastUsedAccount(provider, accountId, storage);
    onChange?.(accountId);
  };

  const entries: { id: string | null; label: string; badges: string[] }[] = [
    { id: null, label: `Default ${PROVIDER_LABEL[provider]} account`, badges: [] },
    ...options.map((profile) => ({ id: profile.id, label: profile.label, badges: statusBadges(profile, nowMs) })),
  ];

  return (
    <div data-testid="agent-account-picker" className="space-y-2">
      <div role="radiogroup" aria-label={`${PROVIDER_LABEL[provider]} account`} className="space-y-1">
        {entries.map((entry) => {
          const checked = selected === entry.id;
          return (
            <label
              key={entry.id ?? ""}
              className={cn(
                "flex min-h-9 cursor-pointer items-center gap-2 rounded-md border px-2.5 py-1.5 text-xs transition-colors",
                checked ? "border-primary bg-accent text-foreground" : "border-border text-foreground hover:bg-surface-hover/50",
              )}
            >
              <input
                type="radio"
                name={groupName}
                checked={checked}
                onChange={() => choose(entry.id)}
                className="accent-primary"
              />
              <span className="min-w-0 flex-1 truncate font-medium">{entry.label}</span>
              {entry.badges.map((badge) => (
                <span
                  key={badge}
                  data-testid="agent-account-status"
                  className="shrink-0 rounded-xs bg-status-idle-container px-1.5 py-0.5 text-[10px] font-medium text-status-idle-on"
                >
                  {badge}
                </span>
              ))}
            </label>
          );
        })}
      </div>
      {onLaunch ? (
        <button
          type="button"
          onClick={() => onLaunch(selected)}
          className="min-h-8 rounded-md bg-primary px-3 text-xs font-medium text-primary-foreground transition-opacity hover:opacity-90 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
        >
          Launch {PROVIDER_LABEL[provider]}
        </button>
      ) : null}
    </div>
  );
}
