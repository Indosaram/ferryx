import { Pencil, Plus } from "lucide-react";
import { useEffect, useState } from "react";

import { cn } from "../../lib/cn";
import type { PanelActionResult } from "../../lib/supervisorPanel/actions";
import type { RuleKind, StandingRule } from "../../lib/supervisorPanel/contract";
import { localized, tr } from "../../mail/app/i18n/language";
import { ErrorNote } from "../ui/ErrorNote";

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

const RULES_COPY = localized({
  en: {
    off: "Off",
    every: (minutes: number) => `Every ${minutes} min`,
    backoff: "1, 2, 5, 10 min, then every 10 min",
    afterSilence: (minutes: number) => `After ${minutes} min with no output`,
    retryTitle: "Retry server errors",
    retryEvery: "Retry every",
    stallTitle: "Restart silent sessions",
    stallAfter: "Restart after",
    quotaTitle: "Resume after usage limits",
    quotaDetail: "When the limit resets",
    irreversibleTitle: "Before anything irreversible",
    irreversibleDetail: "Deleting, pushing, migrating a database",
    minutesRange: "Enter a number of minutes from 1 to 1440.",
    change: (title: string, detail: string) => `Change: ${title}, ${detail}`,
    recovery: "When something goes wrong",
    recoveryNote: "Every automatic action appears in Done automatically, with Undo when it can be taken back.",
    alwaysAsk: "Always ask me",
    ownRules: "Your own rules",
    newRule: "New rule",
    newRuleExample: "e.g. Never retry more than 3 times",
    saveRule: "Save rule",
    addRule: "Add a rule in your own words",
  },
  ko: {
    off: "꺼짐",
    every: (minutes: number) => `${minutes}분마다`,
    backoff: "1, 2, 5, 10분 뒤, 이후 10분마다",
    afterSilence: (minutes: number) => `출력 없이 ${minutes}분이 지나면`,
    retryTitle: "서버 오류 재시도",
    retryEvery: "재시도 간격",
    stallTitle: "응답 없는 세션 다시 시작",
    stallAfter: "다시 시작 대기 시간",
    quotaTitle: "사용량 한도가 풀리면 재개",
    quotaDetail: "한도가 초기화되면",
    irreversibleTitle: "되돌릴 수 없는 작업 전",
    irreversibleDetail: "삭제, 푸시, 데이터베이스 마이그레이션",
    minutesRange: "1~1440 사이의 분 단위 숫자를 입력하세요.",
    change: (title: string, detail: string) => `변경: ${title}, ${detail}`,
    recovery: "문제가 생기면",
    recoveryNote: "자동으로 한 일은 모두 '오늘 자동으로 처리함'에 표시되고, 되돌릴 수 있으면 되돌리기 버튼이 함께 나옵니다.",
    alwaysAsk: "항상 나에게 묻기",
    ownRules: "내 규칙",
    newRule: "새 규칙",
    newRuleExample: "예: 재시도는 3번까지만",
    saveRule: "규칙 저장",
    addRule: "내 말로 규칙 추가",
  },
});

function formatRetryDetail(rule: StandingRule | undefined): string {
  if (!rule) return RULES_COPY.off;
  const every = retryEveryMinutes(rule);
  return every !== null ? RULES_COPY.every(every) : RULES_COPY.backoff;
}

function stallMinutes(rule: StandingRule | undefined): number {
  const secs = typeof rule?.params.thresholdSecs === "number" ? rule.params.thresholdSecs : 300;
  return Math.max(1, Math.round(secs / 60));
}

function formatStallDetail(rule: StandingRule | undefined): string {
  if (!rule) return RULES_COPY.off;
  return RULES_COPY.afterSilence(stallMinutes(rule));
}

const RULE_SPECS: readonly RuleToggleSpec[] = [
  {
    kind: "upstreamRetry",
    get title() {
      return RULES_COPY.retryTitle;
    },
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
      get label() {
        return RULES_COPY.retryEvery;
      },
      minutes: (rule) => retryEveryMinutes(rule) ?? 10,
      prompt: (minutes) => `Retry upstream server errors every ${minutes} min`,
    },
  },
  {
    kind: "stallRestart",
    get title() {
      return RULES_COPY.stallTitle;
    },
    group: "recovery",
    detail: formatStallDetail,
    // Turning it back on keeps the owner's threshold instead of resetting it to five minutes.
    togglePrompt: (on, rule) =>
      on ? `Enable restarting silent sessions after ${stallMinutes(rule)} min` : "Disable restarting silent sessions",
    value: {
      get label() {
        return RULES_COPY.stallAfter;
      },
      minutes: stallMinutes,
      prompt: (minutes) => `Restart silent sessions after ${minutes} min with no output`,
    },
  },
  {
    kind: "quotaResume",
    get title() {
      return RULES_COPY.quotaTitle;
    },
    group: "recovery",
    detail: () => RULES_COPY.quotaDetail,
    togglePrompt: (on) => (on ? "Enable resuming sessions after usage limits reset" : "Disable resuming sessions after usage limits reset"),
  },
  {
    kind: "askBeforeIrreversible",
    get title() {
      return RULES_COPY.irreversibleTitle;
    },
    group: "safety",
    detail: () => RULES_COPY.irreversibleDetail,
    togglePrompt: (on) => (on ? "Always ask before anything irreversible" : "Do not ask before irreversible actions"),
  },
];

export function activeRuleCount(rules: readonly StandingRule[]): number {
  return RULE_SPECS.filter((spec) => isRuleEnabled(latestGlobalRule(rules, spec.kind))).length;
}

function scopedRuleLabel(rule: StandingRule): string {
  const scopeParts = [rule.scope.hostId, rule.scope.repo, rule.scope.agent].filter(Boolean);
  const scopePrefix = scopeParts.length > 0 ? tr(`On ${scopeParts.join(" · ")}, `, `${scopeParts.join(" · ")}에서 `) : "";
  switch (rule.kind) {
    case "upstreamRetry":
      return `${scopePrefix}${tr("custom server error retry", "사용자 지정 서버 오류 재시도")}`;
    case "stallRestart":
      return `${scopePrefix}${tr("custom silent session restart", "사용자 지정 응답 없는 세션 다시 시작")}`;
    case "quotaResume":
      return `${scopePrefix}${tr("custom usage limit resume", "사용자 지정 사용량 한도 재개")}`;
    case "askBeforeIrreversible":
      return `${scopePrefix}${tr("custom irreversible approval rule", "사용자 지정 되돌릴 수 없는 작업 승인 규칙")}`;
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
      setError(RULES_COPY.minutesRange);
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
          touch ? cn("min-h-[56px] px-4 py-2.5", idx > 0 && DIVIDER) : "rounded-lg bg-card px-2.5 py-2",
        )}
      >
        <div className="flex items-center gap-3">
          <div className="min-w-0 flex-1">
            <p className={cn("text-foreground", touch ? "text-phone-input text-chat-foreground" : "text-[13px] font-medium")}>
              {spec.title}
            </p>
            {valueEditable && !isEditing ? (
              <button
                type="button"
                aria-label={RULES_COPY.change(spec.title, spec.detail(rule))}
                onClick={() => setEditing({ kind: spec.kind, text: String(spec.value!.minutes(rule)) })}
                className={cn(
                  "inline-flex items-center gap-1 rounded-sm text-left underline decoration-dotted underline-offset-2 hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                  touch ? "min-h-11 text-phone-label text-chat-foreground-secondary" : "text-xs text-muted-foreground",
                )}
              >
                {spec.detail(rule)}
                <Pencil aria-hidden className="size-3" />
              </button>
            ) : (
              <p className={cn(touch ? "text-phone-label text-chat-foreground-secondary" : "text-xs text-muted-foreground")}>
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
                aria-label={tr(`${spec.value.label} (minutes)`, `${spec.value.label} (분)`)}
                className={cn(
                  "mx-1.5 w-16 rounded-md border border-input bg-background px-2 text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                  touch ? "min-h-11 text-base" : "h-7 text-xs",
                )}
              />
              {tr("min", "분")}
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
              {tr("Save", "저장")}
            </button>
            <button
              type="button"
              onClick={() => setEditing(null)}
              className={cn(
                "inline-flex items-center rounded-md bg-secondary font-medium text-foreground",
                touch ? "min-h-11 px-3.5 text-sm" : "h-7 px-3 text-xs",
              )}
            >
              {tr("Cancel", "취소")}
            </button>
          </form>
        ) : null}
      </div>
    );
  };

  const recovery = RULE_SPECS.filter((s) => s.group === "recovery");
  const safety = RULE_SPECS.filter((s) => s.group === "safety");
  const heading = touch
    ? "px-3.5 text-phone-label uppercase tracking-[0.02em] text-chat-foreground-secondary"
    : "px-0.5 text-xs font-medium text-muted-foreground";
  const group = touch ? "overflow-hidden rounded-xl bg-chat-surface-raised" : "flex flex-col gap-1.5";

  return (
    <div className={cn("flex flex-col", touch ? "gap-5" : "gap-3")} data-testid="supervisor-rules-list">
      <section aria-label={RULES_COPY.recovery} className="flex flex-col gap-1.5">
        <h3 className={heading}>{RULES_COPY.recovery}</h3>
        <div className={group}>{recovery.map((spec, idx) => renderSwitchRow(spec, idx))}</div>
        <p className={cn(touch ? "px-3.5 text-phone-label text-chat-foreground-secondary" : "px-0.5 text-xs text-muted-foreground")}>
          {RULES_COPY.recoveryNote}
        </p>
      </section>

      <section aria-label={RULES_COPY.alwaysAsk} className="flex flex-col gap-1.5">
        <h3 className={heading}>{RULES_COPY.alwaysAsk}</h3>
        <div className={group}>{safety.map((spec, idx) => renderSwitchRow(spec, idx))}</div>
      </section>

      <section aria-label={RULES_COPY.ownRules} className="flex flex-col gap-1.5">
        <h3 className={heading}>{RULES_COPY.ownRules}</h3>
        <div className={touch ? group : "flex flex-col gap-1.5"}>
          {scopedRules.map((rule, idx) => (
            <p
              key={rule.id}
              data-testid="supervisor-scoped-rule"
              className={cn(
                touch
                  ? cn("flex min-h-[52px] items-center px-4 py-2.5 text-phone-input text-chat-foreground", idx > 0 && DIVIDER)
                  : "rounded-lg bg-card px-2.5 py-2 text-xs text-foreground",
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
                placeholder={RULES_COPY.newRuleExample}
                aria-label={RULES_COPY.newRule}
                className={cn(
                  "w-full rounded-lg border border-input bg-background px-3 text-foreground placeholder:text-muted-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                  touch ? "min-h-11 text-base" : "h-8 text-xs",
                )}
              />
              <div className="flex gap-2">
                <button
                  type="button"
                  disabled={!draft.trim() || pendingKind === "custom"}
                  onClick={() => void submitCustom()}
                  className={cn(
                    "inline-flex flex-1 items-center justify-center rounded-lg bg-primary px-3 font-semibold text-primary-foreground disabled:opacity-50",
                    touch ? "min-h-11 text-sm" : "h-7 text-xs",
                  )}
                >
                  {RULES_COPY.saveRule}
                </button>
                <button
                  type="button"
                  onClick={() => {
                    setAdding(false);
                    setDraft("");
                  }}
                  className={cn(
                    "inline-flex items-center justify-center rounded-lg bg-secondary px-4 font-medium text-foreground",
                    touch ? "min-h-11 text-sm" : "h-7 text-xs",
                  )}
                >
                  {tr("Cancel", "취소")}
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
                  ? cn("min-h-[52px] gap-3 px-4 py-2.5 text-phone-input text-chat-link hover:bg-chat-row-hover", scopedRules.length > 0 && DIVIDER)
                  : "h-8 rounded-lg px-2.5 text-xs text-primary hover:bg-accent",
              )}
            >
              <Plus aria-hidden className="size-4 shrink-0" />
              <span>{RULES_COPY.addRule}</span>
            </button>
          )}
        </div>
      </section>

      {error ? (
        <ErrorNote error={error} className={cn("text-status-warning", touch ? "px-3.5 text-sm" : "text-xs")} />
      ) : null}
    </div>
  );
}
