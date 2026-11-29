import { ChevronRight, Plus } from "lucide-react";
import { useState } from "react";

import { cn } from "../../lib/cn";
import type { PanelActionResult } from "../../lib/supervisorPanel/actions";
import type { RuleKind, StandingRule } from "../../lib/supervisorPanel/contract";

interface RuleToggleSpec {
  readonly kind: RuleKind;
  readonly title: string;
  readonly group: "recovery" | "safety";
  readonly detail: (rule: StandingRule | undefined) => string;
  readonly togglePrompt: (nextEnabled: boolean) => string;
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

function formatRetryDetail(rule: StandingRule | undefined): string {
  if (!rule) return "Off";
  const backoff = rule.params.backoffSecs;
  const every = rule.params.thenEverySecs;
  if (typeof every === "number" && every > 0 && Array.isArray(backoff) && backoff.every((s) => s === every)) {
    const mins = Math.max(1, Math.round(every / 60));
    return `Every ${mins} min`;
  }
  return "1, 2, 5, 10 min, then every 10 min";
}

function formatStallDetail(rule: StandingRule | undefined): string {
  if (!rule) return "Off";
  const secs = typeof rule.params.thresholdSecs === "number" ? rule.params.thresholdSecs : 300;
  const mins = Math.max(1, Math.round(secs / 60));
  return `After ${mins} min with no output`;
}

const RULE_SPECS: readonly RuleToggleSpec[] = [
  {
    kind: "upstreamRetry",
    title: "Retry server errors",
    group: "recovery",
    detail: formatRetryDetail,
    togglePrompt: (on) => (on ? "Enable retrying upstream server errors on backoff" : "Disable retrying upstream server errors"),
  },
  {
    kind: "stallRestart",
    title: "Restart silent sessions",
    group: "recovery",
    detail: formatStallDetail,
    togglePrompt: (on) => (on ? "Enable restarting silent sessions after 5 min" : "Disable restarting silent sessions"),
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

  const scopedRules = rules.filter((r) => r.scope.repo || r.scope.hostId || r.scope.agent);

  const toggle = async (spec: RuleToggleSpec, currentOn: boolean) => {
    if (pendingKind) return;
    setPendingKind(spec.kind);
    setError(null);
    const result = await onChangeRule(spec.togglePrompt(!currentOn));
    setPendingKind(null);
    if (!result.ok) setError(result.message);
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

  const renderSwitchRow = (spec: RuleToggleSpec) => {
    const rule = latestGlobalRule(rules, spec.kind);
    const checked = isRuleEnabled(rule);
    const busy = pendingKind === spec.kind;
    return (
      <div
        key={spec.kind}
        data-testid={`supervisor-rule-${spec.kind}`}
        className={cn(
          "flex items-center gap-3",
          touch
            ? "min-h-[56px] px-4 py-2.5"
            : "rounded-[9px] bg-card px-2.5 py-2",
        )}
      >
        <div className="min-w-0 flex-1">
          <p className={cn("font-medium text-foreground", touch ? "text-[16px] leading-snug" : "text-[12.5px]")}>
            {spec.title}
          </p>
          <p className={cn("text-muted-foreground", touch ? "text-[13.5px] leading-snug" : "text-[11px]")}>
            {spec.detail(rule)}
          </p>
        </div>
        <button
          type="button"
          role="switch"
          aria-checked={checked}
          aria-label={spec.title}
          disabled={busy}
          onClick={() => void toggle(spec, checked)}
          className={cn(
            "relative shrink-0 rounded-full transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50",
            touch ? "h-[31px] w-[51px] min-h-11 py-1.5" : "h-5 w-[34px]",
          )}
        >
          <span
            aria-hidden
            className={cn(
              "block rounded-full transition-colors",
              touch ? "h-[31px] w-[51px]" : "h-5 w-[34px]",
              checked ? "bg-[#30a46c]" : "bg-[#39393d]",
            )}
          >
            <span
              className={cn(
                "block rounded-full bg-white transition-transform",
                touch ? "size-[27px] translate-y-[2px]" : "size-4 translate-y-[2px]",
                checked
                  ? touch
                    ? "translate-x-[22px]"
                    : "translate-x-[16px]"
                  : "translate-x-[2px]",
              )}
            />
          </span>
        </button>
      </div>
    );
  };

  const recovery = RULE_SPECS.filter((s) => s.group === "recovery");
  const safety = RULE_SPECS.filter((s) => s.group === "safety");

  if (!touch) {
    return (
      <div className="flex flex-col gap-2" data-testid="supervisor-rules-list">
        {RULE_SPECS.map(renderSwitchRow)}
        {error ? (
          <p role="alert" className="text-xs text-status-warning">
            {error}
          </p>
        ) : null}
      </div>
    );
  }

  return (
    <div className="flex flex-col gap-5" data-testid="supervisor-rules-list">
      <section aria-label="When something goes wrong" className="flex flex-col gap-1.5">
        <h2 className="px-3.5 text-xs uppercase tracking-wide text-chat-foreground-secondary">
          When something goes wrong
        </h2>
        <div className="divide-y divide-chat-border overflow-hidden rounded-[14px] bg-chat-surface-raised">
          {recovery.map(renderSwitchRow)}
        </div>
        <p className="px-3.5 text-xs leading-relaxed text-chat-foreground-secondary">
          Every automatic action appears in Done automatically with an Undo option when reversible.
        </p>
      </section>

      <section aria-label="Always ask me" className="flex flex-col gap-1.5">
        <h2 className="px-3.5 text-xs uppercase tracking-wide text-chat-foreground-secondary">Always ask me</h2>
        <div className="overflow-hidden rounded-[14px] bg-chat-surface-raised">{safety.map(renderSwitchRow)}</div>
      </section>

      <section aria-label="Your own rules" className="flex flex-col gap-1.5">
        <h2 className="px-3.5 text-xs uppercase tracking-wide text-chat-foreground-secondary">Your own rules</h2>
        <div className="divide-y divide-chat-border overflow-hidden rounded-[14px] bg-chat-surface-raised">
          {scopedRules.map((rule) => (
            <div key={rule.id} className="flex min-h-[52px] items-center gap-3 px-4 py-2.5">
              <span className="min-w-0 flex-1 text-[16px] text-chat-foreground">{scopedRuleLabel(rule)}</span>
              <ChevronRight aria-hidden className="size-4 shrink-0 text-chat-foreground-tertiary" />
            </div>
          ))}
          {adding ? (
            <div className="flex flex-col gap-2 p-3">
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
                className="min-h-11 w-full rounded-[10px] border border-chat-composer-border bg-chat-screen px-3 text-base text-chat-foreground placeholder:text-chat-foreground-tertiary focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
              />
              <div className="flex gap-2">
                <button
                  type="button"
                  disabled={!draft.trim() || pendingKind === "custom"}
                  onClick={() => void submitCustom()}
                  className="inline-flex min-h-11 flex-1 items-center justify-center rounded-[11px] bg-chat-primary px-3 text-sm font-semibold text-chat-primary-foreground disabled:opacity-50"
                >
                  Save rule
                </button>
                <button
                  type="button"
                  onClick={() => {
                    setAdding(false);
                    setDraft("");
                  }}
                  className="inline-flex min-h-11 items-center justify-center rounded-[11px] bg-secondary px-4 text-sm font-medium text-chat-foreground"
                >
                  Cancel
                </button>
              </div>
            </div>
          ) : (
            <button
              type="button"
              onClick={() => setAdding(true)}
              className="flex min-h-[52px] w-full items-center gap-3 px-4 py-2.5 text-left text-[16px] text-chat-link transition-colors hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            >
              <Plus aria-hidden className="size-4 shrink-0" />
              <span>Add a rule in your own words</span>
            </button>
          )}
        </div>
      </section>

      {error ? (
        <p role="alert" className="px-3.5 text-sm text-status-warning">
          {error}
        </p>
      ) : null}
    </div>
  );
}
