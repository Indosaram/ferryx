// The supervisor's rolling session summary: off until the owner turns it on, and turned on only
// after a dry run has shown what a live pass would read and cost.
import { useState } from "react";

import {
  summaryDryRunEstimate,
  summarySetEnabled,
  type SummaryDryRunResult,
  type SummaryOptInState,
} from "../../lib/tauri";
import { plainError, type PlainError } from "../../lib/userFacingError";
import { tr } from "../../mail/app/i18n/language";
import { Button } from "../ui/button";
import { ErrorNote } from "../ui/ErrorNote";
import { SettingRow, SettingsGroup } from "./primitives";

function usdLabel(usd: number): string {
  return `$${usd.toFixed(2)}`;
}

function plural(count: number, noun: string): string {
  return `${count} ${noun}${count === 1 ? "" : "s"}`;
}

/** One line for `cmd_summary_dry_run_estimate`'s result, summed over the estimated sessions. */
export function estimateSummaryLine(result: SummaryDryRunResult): string {
  if (result.reason === "no_sessions" || result.sessions.length === 0) {
    return "Nothing to summarize yet: there are no agent sessions on this computer.";
  }
  const estimates = result.sessions.map((session) => session.estimate);
  const newMessages = estimates.reduce((sum, estimate) => sum + estimate.newMessages, 0);
  const tokens = estimates.reduce(
    (sum, estimate) => sum + estimate.estimatedInputTokens + estimate.estimatedOutputTokens,
    0,
  );
  const line = `${plural(result.sessionCount, "session")}, ${plural(newMessages, "new message")}, ~${tokens.toLocaleString("en-US")} tokens; at most ${usdLabel(result.estimatedDailyUsd)} a day (cap ${usdLabel(result.dailyCapUsd)}).`;
  if (result.reason === "model_unavailable") return `${line} No summary model is available, so no pass would run.`;
  if (result.reason === "unknown_pricing") return `${line} Some sessions' model price is unknown and is not counted.`;
  return line;
}

/** One line for `cmd_summary_set_enabled`'s state. */
export function optInSummaryLine(state: SummaryOptInState): string {
  const spend = `${usdLabel(state.estimatedDailyUsd)} of ${usdLabel(state.dailyCapUsd)} spent today`;
  switch (state.reason) {
    case "hub_unavailable":
      return "The supervisor's database could not be read, so today's spend is unknown.";
    case "dry_run_required":
      return `On, but passes wait for a dry run. ${spend}.`;
    case "enabled":
      return `${plural(state.sessionCount, "session")} summarized; ${spend}.`;
    case "disabled":
      return `Off. ${spend}.`;
  }
}

export function SessionSummarySettings({
  estimate = summaryDryRunEstimate,
  setEnabled = summarySetEnabled,
}: {
  estimate?: (sessionId?: string | null) => Promise<SummaryDryRunResult>;
  setEnabled?: (enabled: boolean) => Promise<SummaryOptInState>;
}) {
  const [enabled, setEnabledState] = useState(false);
  const [dryRun, setDryRun] = useState<SummaryDryRunResult | null>(null);
  const [optIn, setOptIn] = useState<SummaryOptInState | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<PlainError | null>(null);

  const run = async (call: () => Promise<void>, lead: string) => {
    setBusy(true);
    setError(null);
    try {
      await call();
    } catch (failure) {
      setError(plainError(failure, lead));
    } finally {
      setBusy(false);
    }
  };

  const toggle = (next: boolean) =>
    void run(
      async () => {
        const state = await setEnabled(next);
        setOptIn(state);
        setEnabledState(state.enabled);
      },
      next
        ? tr("Couldn't turn on session summaries.", "세션 요약을 켜지 못했습니다.")
        : tr("Couldn't turn off session summaries.", "세션 요약을 끄지 못했습니다."),
    );

  return (
    <SettingsGroup
      title="Rolling session summary"
      description="The supervisor can keep a short summary of each agent session. It calls a model, so it stays off until you turn it on."
    >
      <SettingRow
        label={enabled ? "Summaries are on" : "Summaries are off"}
        description={
          <>
            Run a dry run first: it counts what a pass would read and estimates its cost without calling a model.
            {dryRun ? (
              <span data-testid="summary-dry-run-result" className="mt-1 block text-foreground">
                {estimateSummaryLine(dryRun)}
              </span>
            ) : null}
            {optIn ? (
              <span data-testid="summary-opt-in-state" className="mt-1 block text-foreground">
                {optInSummaryLine(optIn)}
              </span>
            ) : null}
            {error ? (
              <ErrorNote error={error} className="mt-1 text-[13px]" />
            ) : null}
          </>
        }
      >
        <div className="flex items-center gap-2">
          <Button
            type="button"
            variant="outline"
            size="sm"
            disabled={busy}
            onClick={() =>
              void run(
                async () => {
                  const result = await estimate(null);
                  setDryRun(result);
                  setEnabledState(result.enabled);
                },
                tr("Couldn't run the dry-run estimate.", "사전 추정을 실행하지 못했습니다."),
              )
            }
          >
            Run dry-run estimate
          </Button>
          {enabled ? (
            <Button type="button" variant="outline" size="sm" disabled={busy} onClick={() => toggle(false)}>
              Turn off
            </Button>
          ) : (
            <Button
              type="button"
              size="sm"
              disabled={busy || dryRun === null}
              title={dryRun === null ? "Run the dry-run estimate first" : undefined}
              onClick={() => toggle(true)}
            >
              Turn on
            </Button>
          )}
        </div>
      </SettingRow>
    </SettingsGroup>
  );
}
