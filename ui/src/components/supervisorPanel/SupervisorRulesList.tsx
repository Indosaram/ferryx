import { Pencil, Plus } from "lucide-react";
import { useEffect, useState } from "react";

import { cn } from "../../lib/cn";
import type { PanelActionResult } from "../../lib/supervisorPanel/actions";
import type { RuleKind, StandingRule } from "../../lib/supervisorPanel/contract";

interface RuleToggleSpec {
  readonly kind: RuleKind;
  readonly title: string;
  readonly group: "recovery" | "safety";
  readonly detail: (rule: StandingRule | undefined) => string;
  /** The instruction that turns the rule on or off, keeping the owner's own settings. */
  readonly togglePrompt: (nextEnabled: boolean, rule: StandingRule | undefined) => string;
  /** A rule with one number the owner can change in place (minutes). */
  readonly value?: {
    readonly label: string;
    readonly minutes: (rule: StandingRule | undefined) => number;
    readonly prompt: (minutes: number) => string;
  };
}

function isRuleEnabled(rule: StandingRule | undefined): boolean {
  if (!rule) return false;
  if (rule.params.enabled === false) return false;
  return true;
}

function latestGlobalRule(rules: readonly StandingRule[], kind: RuleKind): StandingRule | undefined {
  let found: StandingRule | undefined;
  for (const rule of rules) {
    if (rule.kind !== kind) continue;
    if (rule.scope.repo || rule.scope.hostId || rule.scope.agent) continue;
    if (!found || rule.createdAtMs >= found.createdAtMs) found = rule;
  }
  return found;
}

/** A fixed retry interval in minutes, or null for the default backoff. */
function retryEveryMinutes(rule: StandingRule | undefined): number | null {
  if (!rule) return null;
  const backoff = rule.params.backoffSecs;
  const every = rule.params.thenEverySecs;
  if (typeof every === "number" && every > 0 && Array.isArray(backoff) && backoff.every((s) => s === every)) {
    return Math.max(1, Math.round(every / 60));
  }
  return null;
}

function formatRetryDetail(rule: StandingRule | undefined): string {
  if (!rule) return "Off";
  const every = retryEveryMinutes(rule);
  return every !== null ? `Every ${every} min` : "1, 2, 5, 10 min, then every 10 min";
}

function stallMinutes(rule: StandingRule | undefined): number {
  const secs = typeof rule?.params.thresholdSecs === "number" ? rule.params.thresholdSecs : 300;
  return Math.max(1, Math.round(secs / 60));
}

function formatStallDetail(rule: StandingRule | undefined): string {
  if (!rule) return "Off";
  return `After ${stallMinutes(rule)} min with no output`;
}

const RULE_SPECS: readonly RuleToggleSpec[] = [
  {
    kind: "upstreamRetry",
    title: "Retry server errors",
    group: "recovery",
    detail: formatRetryDetail,
    togglePrompt: (on, rule) => {
      if (!on) return "Disable retrying upstream server errors";
      const every = retryEveryMinutes(rule);
      return every !== null
        ? `Enable retrying upstream server errors every ${every} min`
        : "Enable retrying upstream server errors on backoff";
    },
    value: {
      label: "Retry every",
      minutes: (rule) => retryEveryMinutes(rule) ?? 10,
      prompt: (minutes) => `Retry upstream server errors every ${minutes} min`,
    },
  },
  {
    kind: "stallRestart",
    title: "Restart silent sessions",
    group: "recovery",
    detail: formatStallDetail,
    // Turning it back on keeps the owner's threshold instead of resetting it to five minutes.
    togglePrompt: (on, rule) =>
      on ? `Enable restarting silent sessions after ${stallMinutes(rule)} min` : "Disable restarting silent sessions",
    value: {
      label: "Restart after",
      minutes: stallMinutes,
      prompt: (minutes) => `Restart silent sessions after ${minutes} min with no output`,
    },
  },
  {
    kind: "quotaResume",
    title: "Resume after usage limits",
    group: "recovery",
    detail: () => "When the limit resets",
    togglePrompt: (on) => (on ? "Enable resuming sessions after usage limits reset" : "Disable resuming sessions after usage limits reset"),
  },
  {
    kind: "askBeforeIrreversible",
    title: "Before anything irreversible",
    group: "safety",
    detail: () => "Deleting, pushing, migrating a database",
    togglePrompt: (on) => (on ? "Always ask before anything irreversible" : "Do not ask before irreversible actions"),
  },
];

export function activeRuleCount(rules: readonly StandingRule[]): number {
  return RULE_SPECS.filter((spec) => isRuleEnabled(latestGlobalRule(rules, spec.kind))).length;
}

function scopedRuleLabel(rule: StandingRule): string {
  const scopeParts = [rule.scope.hostId, rule.scope.repo, rule.scope.agent].filter(Boolean);
  const scopePrefix = scopeParts.length > 0 ? `On ${scopeParts.join(" · ")}, ` : "";
  switch (rule.kind) {
    case "upstreamRetry":
      return `${scopePrefix}custom server error retry`;
    case "stallRestart":
      return `${scopePrefix}custom silent session restart`;
    case "quotaResume":
      return `${scopePrefix}custom usage limit resume`;
    case "askBeforeIrreversible":
      return `${scopePrefix}custom irreversible approval rule`;
  }
}

const DIVIDER =
  "relative before:pointer-events-none before:absolute before:left-4 before:right-0 before:top-0 before:h-px before:bg-chat-border/50";

export function SupervisorRulesList({
  rules,
  onChangeRule,
  touch,
}: {
  readonly rules: readonly StandingRule[];
  readonly onChangeRule: (instruction: string) => Promise<PanelActionResult>;
  readonly touch?: boolean;
}) {
  const [pendingKind, setPendingKind] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [adding, setAdding] = useState(false);
  const [draft, setDraft] = useState("");
  // A switch moves the moment it is pressed; a refusal puts it back and says why.
  const [optimistic, setOptimistic] = useState<Partial<Record<RuleKind, boolean>>>({});
  const [editing, setEditing] = useState<{ kind: RuleKind; text: string } | null>(null);

  // New rules from the hub are the truth: a guess that has landed (or lost) is dropped.
  useEffect(() => {
    setOptimistic({});
  }, [rules]);

  const scopedRules = rules.filter((r) => r.scope.repo || r.scope.hostId || r.scope.agent);

  const toggle = async (spec: RuleToggleSpec, rule: StandingRule | undefined, currentOn: boolean) => {
    if (pendingKind) return;
    const next = !currentOn;
    setPendingKind(spec.kind);
    setError(null);
    setOptimistic((current) => ({ ...current, [spec.kind]: next }));
    const result = await onChangeRule(spec.togglePrompt(next, rule));
    setPendingKind(null);
    if (!result.ok) {
      setOptimistic((current) => {
        const copy = { ...current };
        delete copy[spec.kind];
        return copy;
      });
      setError(result.message);
    }
  };

  const saveValue = async (spec: RuleToggleSpec) => {
    if (!editing || !spec.value || pendingKind) return;
    const minutes = Math.round(Number(editing.text));
    if (!Number.isFinite(minutes) || minutes < 1 || minutes > 1440) {
      setError("Enter a number of minutes from 1 to 1440.");
      return;
    }
    setPendingKind(spec.kind);
    setError(null);
    const result = await onChangeRule(spec.value.prompt(minutes));
    setPendingKind(null);
    if (!result.ok) {
      setError(result.message);
      return;
    }
    setEditing(null);
  };

  const submitCustom = async () => {
    const text = draft.trim();
    if (!text || pendingKind) return;
    setPendingKind("custom");
    setError(null);
    const result = await onChangeRule(`Change the rules: ${text}`);
    setPendingKind(null);
    if (!result.ok) {
      setError(result.message);
      return;
    }
    setDraft("");
    setAdding(false);
  };

  const renderSwitchRow = (spec: RuleToggleSpec, idx: number) => {
    const rule = latestGlobalRule(rules, spec.kind);
    const actual = isRuleEnabled(rule);
    const checked = optimistic[spec.kind] ?? actual;
    const busy = pendingKind === spec.kind;
    const isEditing = editing?.kind === spec.kind;
    const valueEditable = Boolean(spec.value) && actual;
    return (
      <div
        key={spec.kind}
        data-testid={`supervisor-rule-${spec.kind}`}
        className={cn(
          "flex flex-col gap-2",
          touch ? cn("min-h-[56px] px-4 py-2.5", idx > 0 && DIVIDER) : "rounded-[9px] bg-card px-2.5 py-2",
        )}
      >
        <div className="flex items-center gap-3">
          <div className="min-w-0 flex-1">
            <p className={cn("text-foreground", touch ? "text-[16.5px] leading-[21px] text-chat-foreground" : "text-[13px] font-medium")}>
              {spec.title}
            </p>
            {valueEditable && !isEditing ? (
              <button
                type="button"
                aria-label={`Change: ${spec.title}, ${spec.detail(rule)}`}
                onClick={() => setEditing({ kind: spec.kind, text: String(spec.value!.minutes(rule)) })}
                className={cn(
                  "inline-flex items-center gap-1 rounded-sm text-left underline decoration-dotted underline-offset-2 hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                  touch ? "min-h-8 text-[13.5px] leading-[18px] text-chat-foreground-secondary" : "text-xs text-muted-foreground",
                )}
              >
                {spec.detail(rule)}
                <Pencil aria-hidden className="size-3" />
              </button>
            ) : (
              <p className={cn(touch ? "text-[13.5px] leading-[18px] text-chat-foreground-secondary" : "text-xs text-muted-foreground")}>
                {spec.detail(rule)}
              </p>
            )}
          </div>
          <button
            type="button"
            role="switch"
            aria-checked={checked}
            aria-label={spec.title}
            aria-busy={busy || undefined}
            disabled={busy}
            onClick={() => void toggle(spec, rule, checked)}
            className={cn(
              "inline-flex shrink-0 items-center justify-center rounded-full focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:cursor-progress",
              touch ? "h-11 w-[51px]" : "h-5 w-[34px]",
            )}
          >
            <span
              aria-hidden
              className={cn(
                "flex items-center rounded-full p-[2px] transition-colors",
                touch ? "h-[31px] w-[51px]" : "h-5 w-[34px]",
                checked ? "bg-status-success" : "bg-input",
                busy && "opacity-70",
              )}
            >
              <span
                className={cn(
                  "block rounded-full bg-white shadow-sm transition-transform",
                  touch ? "size-[27px]" : "size-4",
                  checked ? (touch ? "translate-x-[20px]" : "translate-x-[14px]") : "translate-x-0",
                )}
              />
            </span>
          </button>
        </div>
        {isEditing && spec.value ? (
          <form
            className="flex items-center gap-2"
            onSubmit={(event) => {
              event.preventDefault();
              void saveValue(spec);
            }}
          >
            <label className={cn("shrink-0", touch ? "text-sm text-chat-foreground-secondary" : "text-xs text-muted-foreground")}>
              {spec.value.label}
              <input
                type="number"
                inputMode="numeric"
                min={1}
                max={1440}
                value={editing.text}
                onChange={(event) => setEditing({ kind: spec.kind, text: event.target.value })}
                aria-label={`${spec.value.label} (minutes)`}
                className={cn(
                  "mx-1.5 w-16 rounded-md border border-input bg-background px-2 text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                  touch ? "min-h-11 text-base" : "h-7 text-xs",
                )}
              />
              min
            </label>
            <span className="flex-1" />
            <button
              type="submit"
              disabled={busy}
              className={cn(
                "inline-flex items-center rounded-md bg-primary font-semibold text-primary-foreground disabled:opacity-50",
                touch ? "min-h-11 px-3.5 text-sm" : "h-7 px-3 text-xs",
              )}
            >
              Save
            </button>
            <button
              type="button"
              onClick={() => setEditing(null)}
              className={cn(
                "inline-flex items-center rounded-md bg-secondary font-medium text-foreground",
                touch ? "min-h-11 px-3.5 text-sm" : "h-7 px-3 text-xs",
              )}
            >
              Cancel
            </button>
          </form>
        ) : null}
      </div>
    );
  };

  const recovery = RULE_SPECS.filter((s) => s.group === "recovery");
  const safety = RULE_SPECS.filter((s) => s.group === "safety");
  const heading = touch
    ? "px-3.5 text-[12.5px] uppercase tracking-[0.02em] text-chat-foreground-secondary"
    : "px-0.5 text-xs font-medium text-muted-foreground";
  const group = touch ? "overflow-hidden rounded-[14px] bg-chat-surface-raised" : "flex flex-col gap-1.5";

  return (
    <div className={cn("flex flex-col", touch ? "gap-5" : "gap-3")} data-testid="supervisor-rules-list">
      <section aria-label="When something goes wrong" className="flex flex-col gap-1.5">
        <h3 className={heading}>When something goes wrong</h3>
        <div className={group}>{recovery.map((spec, idx) => renderSwitchRow(spec, idx))}</div>
        <p className={cn(touch ? "px-3.5 text-[13px] leading-[18px] text-chat-foreground-secondary" : "px-0.5 text-xs text-muted-foreground")}>
          Every automatic action appears in Done automatically, with Undo when it can be taken back.
        </p>
      </section>

      <section aria-label="Always ask me" className="flex flex-col gap-1.5">
        <h3 className={heading}>Always ask me</h3>
        <div className={group}>{safety.map((spec, idx) => renderSwitchRow(spec, idx))}</div>
      </section>

      <section aria-label="Your own rules" className="flex flex-col gap-1.5">
        <h3 className={heading}>Your own rules</h3>
        <div className={touch ? group : "flex flex-col gap-1.5"}>
          {scopedRules.map((rule, idx) => (
            <p
              key={rule.id}
              data-testid="supervisor-scoped-rule"
              className={cn(
                touch
                  ? cn("flex min-h-[52px] items-center px-4 py-2.5 text-[16px] text-chat-foreground", idx > 0 && DIVIDER)
                  : "rounded-[9px] bg-card px-2.5 py-2 text-xs text-foreground",
              )}
            >
              {scopedRuleLabel(rule)}
            </p>
          ))}
          {adding ? (
            <div className={cn("flex flex-col gap-2", touch ? cn("p-3", scopedRules.length > 0 && DIVIDER) : "")}>
              <input
                value={draft}
                onChange={(e) => setDraft(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter" && !e.nativeEvent.isComposing) {
                    e.preventDefault();
                    void submitCustom();
                  }
                }}
                placeholder="e.g. Never retry more than 3 times"
                aria-label="New rule"
                className={cn(
                  "w-full rounded-[10px] border border-input bg-background px-3 text-foreground placeholder:text-muted-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                  touch ? "min-h-11 text-base" : "h-8 text-xs",
                )}
              />
              <div className="flex gap-2">
                <button
                  type="button"
                  disabled={!draft.trim() || pendingKind === "custom"}
                  onClick={() => void submitCustom()}
                  className={cn(
                    "inline-flex flex-1 items-center justify-center rounded-[11px] bg-primary px-3 font-semibold text-primary-foreground disabled:opacity-50",
                    touch ? "min-h-11 text-sm" : "h-7 text-xs",
                  )}
                >
                  Save rule
                </button>
                <button
                  type="button"
                  onClick={() => {
                    setAdding(false);
                    setDraft("");
                  }}
                  className={cn(
                    "inline-flex items-center justify-center rounded-[11px] bg-secondary px-4 font-medium text-foreground",
                    touch ? "min-h-11 text-sm" : "h-7 text-xs",
                  )}
                >
                  Cancel
                </button>
              </div>
            </div>
          ) : (
            <button
              type="button"
              onClick={() => setAdding(true)}
              className={cn(
                "flex w-full items-center gap-2 text-left transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                touch
                  ? cn("min-h-[52px] gap-3 px-4 py-2.5 text-[16px] text-chat-link hover:bg-chat-row-hover", scopedRules.length > 0 && DIVIDER)
                  : "h-8 rounded-[9px] px-2.5 text-xs text-primary hover:bg-accent",
              )}
            >
              <Plus aria-hidden className="size-4 shrink-0" />
              <span>Add a rule in your own words</span>
            </button>
          )}
        </div>
      </section>

      {error ? (
        <p role="alert" className={cn("text-status-warning", touch ? "px-3.5 text-sm" : "text-xs")}>
          {error}
        </p>
      ) : null}
    </div>
  );
}
