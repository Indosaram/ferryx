import { useEffect, useState } from "react";
import { ArrowRightLeft, Layers, Terminal } from "lucide-react";
import { cn } from "../lib/cn";
import { agentDisplayNameForType } from "../lib/agentTitle";
import {
  formatStructuredUsageSummary,
  isStructuredExecutionMode,
  resolvePaneExecutionMode,
  type MidThreadSwitchRequest,
  type PaneExecutionMode,
  type StructuredTurnUsage,
} from "../lib/paneExecutionMode";
import { tr } from "../mail/app/i18n/language";

export interface HarnessOption {
  readonly id: string;
  readonly label: string;
}

export interface PaneExecutionModeControlsProps {
  readonly mode?: PaneExecutionMode | null;
  readonly currentHarness: string;
  readonly availableHarnesses?: readonly HarnessOption[];
  readonly usage?: StructuredTurnUsage | null;
  readonly disabled?: boolean;
  readonly onModeChange: (mode: PaneExecutionMode) => void;
  readonly onRequestHarnessSwitch?: (toHarness: string) => void;
  readonly onDropToRawTerminal?: () => void;
}

/**
 * Compact header controls for dual-mode panes:
 * - Segmented `Terminal PTY` / `Structured` execution mode pill (PTY-first default).
 * - In Structured mode: optional harness switcher, token/cost usage badge, and one-click
 *   `Drop to raw terminal` action.
 */
export function PaneExecutionModeControls({
  mode,
  currentHarness,
  availableHarnesses = [],
  usage = null,
  disabled = false,
  onModeChange,
  onRequestHarnessSwitch,
  onDropToRawTerminal,
}: PaneExecutionModeControlsProps) {
  const resolved = resolvePaneExecutionMode(mode);
  const structured = isStructuredExecutionMode(resolved);
  const activeHarness = structured ? resolved.harnessId : currentHarness;
  const switchableHarnesses = availableHarnesses.filter(
    (item) => item.id.trim().toLowerCase() !== activeHarness.trim().toLowerCase(),
  );

  const handleSelectPty = () => {
    if (!structured) return;
    onModeChange({ mode: "pty" });
  };

  const handleSelectStructured = () => {
    if (structured) return;
    const harnessId = currentHarness.trim().toLowerCase() || "claude";
    onModeChange({
      mode: "structured",
      harnessId,
      modelId: null,
      effort: null,
      threadId: null,
    });
  };

  return (
    <div
      data-testid="pane-execution-mode-controls"
      data-execution-mode={resolved.mode}
      className="flex shrink-0 items-center gap-1.5"
    >
      <div
        role="group"
        aria-label={tr("Pane execution mode", "패널 실행 모드")}
        data-testid="pane-execution-mode-switcher"
        className="inline-flex h-6 items-center rounded-md border border-chat-border bg-chat-surface p-0.5 text-[11px]"
      >
        <button
          type="button"
          data-testid="pane-mode-pty"
          aria-pressed={!structured}
          disabled={disabled}
          onClick={handleSelectPty}
          className={cn(
            "inline-flex h-5 items-center gap-1 rounded px-1.5 font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50",
            !structured
              ? "bg-chat-surface-hover text-chat-foreground shadow-sm"
              : "text-chat-foreground-secondary hover:text-chat-foreground",
          )}
        >
          <Terminal aria-hidden="true" className="size-3 shrink-0" />
          <span>{tr("Terminal PTY", "터미널 PTY")}</span>
        </button>
        <button
          type="button"
          data-testid="pane-mode-structured"
          aria-pressed={structured}
          disabled={disabled}
          onClick={handleSelectStructured}
          className={cn(
            "inline-flex h-5 items-center gap-1 rounded px-1.5 font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50",
            structured
              ? "bg-chat-surface-hover text-chat-foreground shadow-sm"
              : "text-chat-foreground-secondary hover:text-chat-foreground",
          )}
        >
          <Layers aria-hidden="true" className="size-3 shrink-0" />
          <span>{tr("Structured", "구조화")}</span>
        </button>
      </div>

      {structured && switchableHarnesses.length > 0 && onRequestHarnessSwitch ? (
        <label className="inline-flex h-6 items-center gap-1 rounded-md border border-chat-border bg-chat-surface px-1.5 text-[11px] text-chat-foreground-secondary">
          <ArrowRightLeft aria-hidden="true" className="size-3 shrink-0" />
          <select
            aria-label={tr("Switch structured harness mid-thread", "스레드 도중 하네스 전환")}
            data-testid="pane-structured-harness-select"
            value={activeHarness}
            disabled={disabled}
            onChange={(event) => {
              const next = event.target.value;
              if (next && next !== activeHarness) {
                onRequestHarnessSwitch(next);
              }
            }}
            className="bg-transparent text-[11px] font-medium text-chat-foreground focus:outline-none"
          >
            <option value={activeHarness}>
              {agentDisplayNameForType(activeHarness) ?? activeHarness}
            </option>
            {switchableHarnesses.map((item) => (
              <option key={item.id} value={item.id}>
                {item.label}
              </option>
            ))}
          </select>
        </label>
      ) : null}

      {structured && usage ? (
        <span
          data-testid="pane-structured-usage"
          title={tr("Cumulative structured session usage", "누적 구조화 세션 사용량")}
          className="inline-flex h-6 items-center rounded-md border border-chat-border bg-chat-surface px-1.5 font-mono text-[11px] text-chat-foreground-secondary"
        >
          {formatStructuredUsageSummary(usage)}
        </span>
      ) : null}

      {structured && onDropToRawTerminal ? (
        <button
          type="button"
          data-testid="pane-drop-to-raw-terminal"
          disabled={disabled}
          onClick={onDropToRawTerminal}
          title={tr(
            "Drop into a live raw terminal PTY in this worktree",
            "이 워크트리의 라이브 원시 터미널 PTY로 전환",
          )}
          className="inline-flex h-6 items-center gap-1 rounded-md border border-chat-border bg-chat-surface px-2 text-[11px] font-medium text-chat-foreground transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50"
        >
          <Terminal aria-hidden="true" className="size-3 shrink-0" />
          <span>{tr("Drop to raw terminal", "원시 터미널로 전환")}</span>
        </button>
      ) : null}
    </div>
  );
}

export interface MidThreadSwitchConfirmationProps {
  readonly request: MidThreadSwitchRequest;
  readonly worktreePath?: string | null;
  readonly busy?: boolean;
  readonly onCancel: () => void;
  readonly onConfirm: (confirmed: MidThreadSwitchRequest) => void;
}

/**
 * Confirmation banner for mid-thread model/harness switching.
 * Displays the worktree context, optional target model override, and editable bounded
 * handoff summary when crossing harnesses (e.g. Claude -> Codex).
 */
export function MidThreadSwitchConfirmation({
  request,
  worktreePath,
  busy = false,
  onCancel,
  onConfirm,
}: MidThreadSwitchConfirmationProps) {
  const [modelInput, setModelInput] = useState(request.toModel ?? "");
  const [summary, setSummary] = useState(request.handoffSummary);

  useEffect(() => {
    setModelInput(request.toModel ?? "");
    setSummary(request.handoffSummary);
  }, [request]);

  const crossHarness =
    request.fromHarness.trim().toLowerCase() !== request.toHarness.trim().toLowerCase();
  const fromLabel = agentDisplayNameForType(request.fromHarness) ?? request.fromHarness;
  const toLabel = agentDisplayNameForType(request.toHarness) ?? request.toHarness;

  return (
    <section
      role="dialog"
      aria-label={tr("Confirm mid-thread switch", "스레드 도중 전환 확인")}
      data-testid="mid-thread-switch-confirm"
      className="flex flex-col gap-2 border-b border-chat-border bg-chat-surface px-3 py-2.5 text-xs text-chat-foreground"
    >
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex min-w-0 items-center gap-1.5 font-medium">
          <ArrowRightLeft aria-hidden="true" className="size-3.5 shrink-0 text-chat-foreground-secondary" />
          <span>
            {crossHarness
              ? tr(
                  `Switch harness mid-thread: ${fromLabel} → ${toLabel}`,
                  `스레드 도중 하네스 전환: ${fromLabel} → ${toLabel}`,
                )
              : tr(
                  `Switch model on ${fromLabel}`,
                  `${fromLabel} 모델 전환`,
                )}
          </span>
        </div>
        {worktreePath ? (
          <span
            data-testid="mid-thread-switch-worktree"
            className="max-w-[18rem] truncate font-mono text-[11px] text-chat-foreground-tertiary"
            title={worktreePath}
          >
            {worktreePath}
          </span>
        ) : null}
      </div>

      <p className="text-[11px] text-chat-foreground-secondary">
        {crossHarness
          ? tr(
              "Your existing turn history stays intact in this worktree. A bounded handoff summary will seed the first turn on the new harness.",
              "이 워크트리의 기존 대화 기록은 유지되며, 요약된 인수인계 컨텍스트가 새 하네스의 첫 턴에 전달됩니다.",
            )
          : tr(
              "Switching models on the same harness keeps your active thread and history intact.",
              "같은 하네스에서 모델을 바꾸면 현재 스레드와 기록이 그대로 유지됩니다.",
            )}
      </p>

      <div className="flex flex-wrap items-center gap-2">
        <label className="flex items-center gap-1.5 text-[11px] text-chat-foreground-secondary">
          <span>{tr("Target model", "대상 모델")}</span>
          <input
            type="text"
            data-testid="mid-thread-switch-model-input"
            value={modelInput}
            disabled={busy}
            placeholder={tr("Harness default", "하네스 기본값")}
            onChange={(event) => setModelInput(event.target.value)}
            className="h-6 w-48 rounded border border-chat-border bg-chat-screen px-2 font-mono text-[11px] text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          />
        </label>
      </div>

      {crossHarness ? (
        <label className="flex flex-col gap-1 text-[11px] text-chat-foreground-secondary">
          <span>{tr("Handoff summary", "인수인계 요약")}</span>
          <textarea
            data-testid="mid-thread-handoff-summary"
            rows={3}
            disabled={busy}
            value={summary}
            onChange={(event) => setSummary(event.target.value)}
            className="w-full resize-y rounded border border-chat-border bg-chat-screen p-2 font-mono text-[11px] text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          />
        </label>
      ) : null}

      <div className="flex items-center justify-end gap-2">
        <button
          type="button"
          data-testid="mid-thread-switch-cancel"
          disabled={busy}
          onClick={onCancel}
          className="inline-flex h-6 items-center rounded-md border border-chat-border bg-chat-screen px-2.5 text-[11px] font-medium text-chat-foreground-secondary hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50"
        >
          {tr("Cancel", "취소")}
        </button>
        <button
          type="button"
          data-testid="mid-thread-switch-submit"
          disabled={busy}
          onClick={() =>
            onConfirm({
              fromHarness: request.fromHarness,
              toHarness: request.toHarness,
              toModel: modelInput.trim() || null,
              handoffSummary: crossHarness ? summary.trim() : "",
            })
          }
          className="inline-flex h-6 items-center rounded-md border border-chat-border bg-chat-surface-hover px-2.5 text-[11px] font-medium text-chat-foreground hover:opacity-90 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50"
        >
          {tr("Confirm switch", "전환 확인")}
        </button>
      </div>
    </section>
  );
}
