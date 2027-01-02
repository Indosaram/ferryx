// Settings > Agent accounts: named Claude/Codex profiles, their quota readings, the opt-in
// hidden Claude `/usage` probe, and the owner-ordered fallback chain automatic routing may use.
// Profiles are named by opaque id only; nothing here ever accepts or sends a filesystem path.
import { useCallback, useEffect, useState, type FormEvent } from "react";
import { ArrowDown, ArrowUp, RefreshCw, Trash2, UserRound, X } from "lucide-react";

import {
  ACCOUNT_PROVIDERS,
  PROVIDER_LABEL,
  accountErrorCode,
  agentAccountsApi,
  isQuotaBlocked,
  isQuotaExhausted,
  isValidAccountId,
  quotaBadge,
  remainingPercentText,
  type AccountProvider,
  type AgentAccountProfile,
  type AgentAccountsApi,
  type AgentAccountsView,
  type QuotaBadgeKind,
  type QuotaSnapshot,
} from "../../lib/agentAccounts";
import { cn } from "../../lib/cn";
import {
  saveAutoResumeOnLimitReset,
  useAutoResumeOnLimitReset,
} from "../../lib/usageLimitAutoResume";
import { userFacingError, type PlainError } from "../../lib/userFacingError";
import { Button } from "../ui/button";
import { ErrorNote } from "../ui/ErrorNote";
import { Input } from "../ui/input";
import { Switch } from "../ui/switch";
import {
  FieldLabel,
  SettingRow,
  SettingsGroup,
  SettingsHeading,
  SubsectionHeading,
} from "./primitives";

const PROBE_OPT_IN_LABEL = "Allow hidden Claude /usage quota probe";

const BADGE_TONE: Record<QuotaBadgeKind, string> = {
  fresh: "bg-status-success-container text-status-success-on",
  stale: "bg-status-idle-container text-status-idle-on",
  unknown: "bg-status-idle-container text-status-idle-on",
  probeDisabled: "bg-status-idle-container text-status-idle-on",
  probeBlocked: "bg-status-warning-container text-status-warning-on",
  probeError: "bg-destructive/10 text-destructive",
};

const SELECT_CLASS =
  "h-8 rounded-md border border-input bg-background px-2 text-[13px] text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring";

function quotaBadgeText(badge: ReturnType<typeof quotaBadge>): string {
  if (badge.kind === "probeBlocked") {
    if (badge.code === "INTERACTIVE_PROMPT_REQUIRED") {
      return "Probe blocked · Sign-in needed";
    }
    return "Probe blocked";
  }
  if (badge.kind === "probeError") {
    if (badge.code === "PROBE_TIMEOUT" || badge.code === "TIMEOUT") {
      return "Probe error · Timed out";
    }
    return "Probe error";
  }
  return badge.label;
}

export function QuotaStatusBadge({ quota }: { quota: QuotaSnapshot | null | undefined }) {
  const badge = quotaBadge(quota);
  return (
    <span
      data-testid="quota-badge"
      data-kind={badge.kind}
      title={badge.detail ?? undefined}
      className={cn("inline-flex shrink-0 items-center rounded-xs px-1.5 py-0.5 text-[12px] font-medium leading-none", BADGE_TONE[badge.kind])}
    >
      {quotaBadgeText(badge)}
    </span>
  );
}

function QuotaBar({ label, quota, pct, testId }: { label: string; quota: QuotaSnapshot | null | undefined; pct: number | null | undefined; testId: string }) {
  const text = remainingPercentText(quota, pct);
  const fill = text === "—" || pct === null || pct === undefined ? 0 : Math.min(100, Math.max(0, pct));
  return (
    <div className="min-w-[120px] flex-1">
      <div className="flex items-baseline justify-between gap-2 text-[13px]">
        <span className="text-muted-foreground">{label}</span>
        <span data-testid={testId} className="font-medium tabular-nums text-foreground">{text}</span>
      </div>
      <div className="mt-1 h-1.5 overflow-hidden rounded-full bg-muted">
        <div
          className={cn("h-full rounded-full", fill <= 10 ? "bg-status-warning" : "bg-status-success")}
          style={{ width: `${fill}%` }}
        />
      </div>
    </div>
  );
}

function agentAccountPlainError(error: unknown, lead: string): PlainError {
  const code = accountErrorCode(error);
  if (code === "ACCOUNT_NOT_FOUND") {
    return {
      text: `${lead} That account no longer exists.`,
      detail: code,
    };
  }
  if (code === "INVALID_ACCOUNT_ID") {
    return {
      text: `${lead} That account id isn't valid.`,
      detail: code,
    };
  }
  if (code === "DUPLICATE_ACCOUNT_ID" || code === "ALREADY_EXISTS") {
    return {
      text: `${lead} An account with that id already exists.`,
      detail: code,
    };
  }
  return {
    text: userFacingError({ code }, { lead }),
    detail: code,
  };
}

export function AgentAccountsSection({
  api = agentAccountsApi,
  now = Date.now,
}: {
  api?: AgentAccountsApi;
  /** Clock for the quota-block badge; injected by tests. */
  now?: () => number;
}) {
  const [view, setView] = useState<AgentAccountsView | null>(null);
  const [loadError, setLoadError] = useState<PlainError | null>(null);
  const [actionError, setActionError] = useState<PlainError | null>(null);
  const [busy, setBusy] = useState<ReadonlySet<string>>(() => new Set());
  const [confirmDelete, setConfirmDelete] = useState<string | null>(null);
  const [draftProvider, setDraftProvider] = useState<AccountProvider>("claude");
  const [draftId, setDraftId] = useState("");
  const [draftLabel, setDraftLabel] = useState("");
  const [draftProbeOptIn, setDraftProbeOptIn] = useState(false);
  const [chainPick, setChainPick] = useState<Partial<Record<AccountProvider, string>>>({});
  const autoResumeOnLimitReset = useAutoResumeOnLimitReset();

  const reload = useCallback(async () => {
    try {
      const next = await api.list();
      setView(next);
      setLoadError(null);
    } catch (error) {
      setLoadError(
        agentAccountPlainError(
          error,
          "Couldn't load agent accounts.",
        ),
      );
    }
  }, [api]);

  useEffect(() => {
    void reload();
  }, [reload]);

  const run = async <T,>(key: string, lead: string, task: () => Promise<T>, apply: (result: T) => void) => {
    setBusy((prev) => new Set(prev).add(key));
    setActionError(null);
    try {
      apply(await task());
    } catch (error) {
      setActionError(agentAccountPlainError(error, lead));
    } finally {
      setBusy((prev) => {
        const next = new Set(prev);
        next.delete(key);
        return next;
      });
    }
  };

  const replaceProfile = (profile: AgentAccountProfile) =>
    setView((prev) => {
      if (!prev) return prev;
      const exists = prev.profiles.some((entry) => entry.id === profile.id);
      return {
        ...prev,
        profiles: exists ? prev.profiles.map((entry) => (entry.id === profile.id ? profile : entry)) : [...prev.profiles, profile],
      };
    });

  const setChain = (provider: AccountProvider, ids: readonly string[]) =>
    void run(
      `chain:${provider}`,
      "Couldn't save the fallback chain.",
      () => api.setChain(provider, ids),
      (saved) =>
        setView((prev) => (prev ? { ...prev, fallbackChains: { ...prev.fallbackChains, [provider]: saved } } : prev)),
    );

  const draftIdValid = isValidAccountId(draftId);
  const submitDraft = (event: FormEvent) => {
    event.preventDefault();
    if (!draftIdValid) return;
    const label = draftLabel.trim();
    void run("create", "Couldn't add the account.", () =>
      api.upsert({
        id: draftId,
        provider: draftProvider,
        ...(label === "" ? {} : { label }),
        ...(draftProvider === "claude" ? { claudeUsageProbeOptIn: draftProbeOptIn } : {}),
      }), (profile) => {
      replaceProfile(profile);
      setDraftId("");
      setDraftLabel("");
      setDraftProbeOptIn(false);
    });
  };

  const nowMs = now();
  const profiles = view?.profiles ?? [];

  return (
    <div data-testid="agent-accounts-section">
      <SettingsHeading
        icon={<UserRound />}
        title="Agent accounts"
        description="Named Claude and Codex accounts. Ferryx keeps each account's sign-in in a private folder it manages and names it by id only; no path is entered here. Manual launches can always use any account."
      />

      {loadError ? (
        <ErrorNote error={loadError} className="mb-4 rounded-lg bg-destructive/10 px-3 py-2 text-[13px]" />
      ) : null}
      {actionError ? (
        <ErrorNote
          error={actionError}
          data-testid="agent-accounts-error"
          className="mb-4 rounded-lg bg-destructive/10 px-3 py-2 text-[13px]"
        />
      ) : null}

      {ACCOUNT_PROVIDERS.map((provider) => {
        const providerProfiles = profiles.filter((profile) => profile.provider === provider);
        return (
          <SettingsGroup key={provider} title={`${PROVIDER_LABEL[provider]} accounts`}>
            {providerProfiles.length === 0 ? (
              <p className="py-2 text-[13px] text-muted-foreground">No {PROVIDER_LABEL[provider]} accounts yet.</p>
            ) : (
              <ul className="space-y-3">
                {providerProfiles.map((profile) => {
                  const quota = profile.lastQuota;
                  return (
                    <li
                      key={profile.id}
                      data-testid="agent-account-profile"
                      data-account-id={profile.id}
                      className="rounded-lg border border-border bg-panel px-3 py-2.5"
                    >
                      <div className="flex flex-wrap items-center gap-2">
                        <span className="min-w-0 truncate text-[14px] font-medium text-foreground">{profile.label}</span>
                        <span className="font-mono text-[12px] text-muted-foreground">{profile.id}</span>
                        <QuotaStatusBadge quota={quota} />
                        {isQuotaExhausted(quota) ? (
                          <span className="inline-flex shrink-0 items-center rounded-xs bg-status-warning-container px-1.5 py-0.5 text-[12px] font-medium leading-none text-status-warning-on">
                            Exhausted
                          </span>
                        ) : null}
                        {isQuotaBlocked(profile, nowMs) ? (
                          <span className="inline-flex shrink-0 items-center rounded-xs bg-status-warning-container px-1.5 py-0.5 text-[12px] font-medium leading-none text-status-warning-on">
                            Auto-routing paused
                          </span>
                        ) : null}
                        <span className="ml-auto flex items-center gap-1.5 text-[13px] text-muted-foreground">
                          Enabled
                          <Switch
                            aria-label={`Enable ${profile.label}`}
                            checked={profile.enabled}
                            disabled={busy.has(`toggle:${profile.id}`)}
                            onCheckedChange={(checked) =>
                              void run(
                                `toggle:${profile.id}`,
                                "Couldn't update the account.",
                                () => api.toggle(profile.id, checked),
                                replaceProfile,
                              )
                            }
                          />
                        </span>
                      </div>

                      <div className="mt-2 flex flex-wrap items-end gap-3">
                        <QuotaBar label="5 h remaining" quota={quota} pct={quota?.fiveHourRemainingPct} testId="quota-five-hour" />
                        <QuotaBar label="Weekly remaining" quota={quota} pct={quota?.weeklyRemainingPct} testId="quota-weekly" />
                        <Button
                          type="button"
                          variant="outline"
                          size="sm"
                          aria-label={`Refresh quota for ${profile.label}`}
                          disabled={busy.has(`probe:${profile.id}`)}
                          onClick={() =>
                            void run(
                              `probe:${profile.id}`,
                              "Couldn't refresh quota.",
                              () => api.probeNow(profile.id),
                              (lastQuota) => replaceProfile({ ...profile, lastQuota }),
                            )
                          }
                        >
                          <RefreshCw />
                          Refresh quota
                        </Button>
                      </div>

                      {provider === "claude" ? (
                        <SettingRow
                          label={PROBE_OPT_IN_LABEL}
                          description="Off by default. When on, Ferryx opens Claude in a hidden session and runs /usage, at most once every 15 minutes. That is extra activity on your subscription that Anthropic's terms may not anticipate; turn it on only if you accept that risk. Without it this profile's quota shows as Unknown or Probe disabled, never as an empty reading."
                        >
                          <Switch
                            aria-label={`${PROBE_OPT_IN_LABEL} for ${profile.label}`}
                            checked={profile.claudeUsageProbeOptIn === true}
                            disabled={busy.has(`opt-in:${profile.id}`)}
                            onCheckedChange={(checked) =>
                              void run(
                                `opt-in:${profile.id}`,
                                "Couldn't save the probe setting.",
                                () => api.upsert({ id: profile.id, provider: profile.provider, claudeUsageProbeOptIn: checked }),
                                replaceProfile,
                              )
                            }
                          />
                        </SettingRow>
                      ) : null}

                      <div className="mt-2 flex items-center justify-end gap-2">
                        {confirmDelete === profile.id ? (
                          <>
                            <span className="text-[13px] text-muted-foreground">
                              Removes the profile; its sign-in folder stays on disk.
                            </span>
                            <Button type="button" variant="ghost" size="sm" onClick={() => setConfirmDelete(null)}>
                              Cancel
                            </Button>
                            <Button
                              type="button"
                              variant="destructive"
                              size="sm"
                              disabled={busy.has(`delete:${profile.id}`)}
                              onClick={() =>
                                void run(
                                  `delete:${profile.id}`,
                                  "Couldn't delete the account.",
                                  () => api.remove(profile.id),
                                  () => {
                                    setConfirmDelete(null);
                                    void reload();
                                  },
                                )
                              }
                            >
                              Confirm delete
                            </Button>
                          </>
                        ) : (
                          <Button
                            type="button"
                            variant="ghost"
                            size="sm"
                            aria-label={`Delete ${profile.label}`}
                            onClick={() => setConfirmDelete(profile.id)}
                          >
                            <Trash2 />
                            Delete
                          </Button>
                        )}
                      </div>
                    </li>
                  );
                })}
              </ul>
            )}
          </SettingsGroup>
        );
      })}

      <SettingsGroup title="Add account" description="An id of letters, digits, - and _ (up to 64). Ferryx creates the account's private folder from it.">
        <form onSubmit={submitDraft} className="flex flex-wrap items-end gap-2" aria-label="Add account">
          <FieldLabel className="flex flex-col gap-1">
            Provider
            <select
              aria-label="Provider"
              value={draftProvider}
              onChange={(event) => setDraftProvider(event.target.value as AccountProvider)}
              className={SELECT_CLASS}
            >
              {ACCOUNT_PROVIDERS.map((provider) => (
                <option key={provider} value={provider}>
                  {PROVIDER_LABEL[provider]}
                </option>
              ))}
            </select>
          </FieldLabel>
          <FieldLabel className="flex flex-col gap-1">
            Account id
            <Input
              aria-label="Account id"
              value={draftId}
              onChange={(event) => setDraftId(event.target.value)}
              className="h-8 w-40 text-[13px]"
              aria-invalid={draftId !== "" && !draftIdValid}
            />
          </FieldLabel>
          <FieldLabel className="flex flex-col gap-1">
            Label
            <Input
              aria-label="Label"
              value={draftLabel}
              onChange={(event) => setDraftLabel(event.target.value)}
              className="h-8 w-48 text-[13px]"
            />
          </FieldLabel>
          {draftProvider === "claude" ? (
            <label className="flex items-center gap-1.5 pb-1.5 text-[13px] text-foreground">
              <Switch
                aria-label={PROBE_OPT_IN_LABEL}
                checked={draftProbeOptIn}
                onCheckedChange={setDraftProbeOptIn}
              />
              {PROBE_OPT_IN_LABEL} (off by default)
            </label>
          ) : null}
          <Button type="submit" size="sm" disabled={!draftIdValid || busy.has("create")}>
            Add account
          </Button>
          {draftId !== "" && !draftIdValid ? (
            <p role="status" className="w-full text-[13px] text-destructive">
              Use 1-64 letters, digits, - or _, starting with a letter or digit.
            </p>
          ) : null}
        </form>
      </SettingsGroup>

      <SettingsGroup
        title="Fallback chain"
        description="The accounts automatic hub routing may switch to, in your order. Manual launches never use it."
      >
        {ACCOUNT_PROVIDERS.map((provider) => {
          const chain = view?.fallbackChains[provider] ?? [];
          const labelOf = (id: string) => profiles.find((profile) => profile.id === id)?.label ?? id;
          const candidates = profiles.filter((profile) => profile.provider === provider && !chain.includes(profile.id));
          const picked = chainPick[provider];
          const pick = picked !== undefined && candidates.some((profile) => profile.id === picked) ? picked : candidates[0]?.id ?? "";
          const saving = busy.has(`chain:${provider}`);
          const move = (index: number, delta: number) => {
            const next = [...chain];
            const [item] = next.splice(index, 1);
            next.splice(index + delta, 0, item!);
            setChain(provider, next);
          };
          return (
            <div key={provider} data-testid={`fallback-chain-${provider}`} className="mb-4">
              <SubsectionHeading>{PROVIDER_LABEL[provider]}</SubsectionHeading>
              {chain.length === 0 ? (
                <p data-testid={`fallback-chain-empty-${provider}`} className="mt-1 text-[13px] text-muted-foreground">
                  Empty: automatic account switching is off. The hub keeps the account a lane started with, and model pins stay unchanged.
                </p>
              ) : (
                <ol className="mt-1 space-y-1">
                  {chain.map((id, index) => (
                    <li key={id} data-testid="fallback-chain-item" className="flex items-center gap-2 text-[13px] text-foreground">
                      <span className="w-4 tabular-nums text-muted-foreground">{index + 1}.</span>
                      <span className="min-w-0 flex-1 truncate">{labelOf(id)}</span>
                      <Button type="button" variant="ghost" size="sm" aria-label={`Move ${labelOf(id)} up`} disabled={saving || index === 0} onClick={() => move(index, -1)}>
                        <ArrowUp />
                      </Button>
                      <Button type="button" variant="ghost" size="sm" aria-label={`Move ${labelOf(id)} down`} disabled={saving || index === chain.length - 1} onClick={() => move(index, 1)}>
                        <ArrowDown />
                      </Button>
                      <Button type="button" variant="ghost" size="sm" aria-label={`Remove ${labelOf(id)} from chain`} disabled={saving} onClick={() => setChain(provider, chain.filter((entry) => entry !== id))}>
                        <X />
                      </Button>
                    </li>
                  ))}
                </ol>
              )}
              {candidates.length > 0 ? (
                <div className="mt-2 flex items-center gap-2">
                  <select
                    aria-label={`Account to add to the ${PROVIDER_LABEL[provider]} chain`}
                    value={pick}
                    onChange={(event) => setChainPick((prev) => ({ ...prev, [provider]: event.target.value }))}
                    className={SELECT_CLASS}
                  >
                    {candidates.map((profile) => (
                      <option key={profile.id} value={profile.id}>
                        {profile.label}
                      </option>
                    ))}
                  </select>
                  <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    disabled={saving || pick === ""}
                    onClick={() => setChain(provider, [...chain, pick])}
                  >
                    Add to {PROVIDER_LABEL[provider]} chain
                  </Button>
                </div>
              ) : null}
            </div>
          );
        })}
      </SettingsGroup>

      <SettingsGroup
        title="Usage-limit auto-resume"
        description="Opt-in automatic continuation when a Claude or Codex pane hits a usage cap."
      >
        <SettingRow
          label="Auto-resume on usage-limit reset"
          description="Off by default. When enabled, Ferryx first checks your owner-approved fallback chain for an account with remaining quota; otherwise it waits until the limit resets (or an early fresh quota probe shows headroom) and resumes automatically. Typing in the pane cancels auto-resume immediately."
        >
          <Switch
            id="settings-auto-resume-on-limit-reset"
            aria-label="Auto-resume on usage-limit reset"
            checked={autoResumeOnLimitReset}
            onCheckedChange={(checked) => saveAutoResumeOnLimitReset(checked)}
          />
        </SettingRow>
      </SettingsGroup>
    </div>
  );
}
