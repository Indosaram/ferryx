import { useEffect, useState } from "react";
import { Plus, SlidersHorizontal, X } from "lucide-react";
import { cn } from "../../../lib/cn";
import { useChatDensity } from "../ChatDensityContext";
import { isImeConfirmingKey } from "../imeKeys";
import { REFERENCE_CONTROL_EFFORT_ID, REFERENCE_CONTROL_MODEL_ID } from "../referenceControl";
import type { ReferenceComposerCapabilities } from "../referenceTypes";
import type {
  AdditionalDirsControl,
  AgentControl,
  ExecutionModeControl,
  FastModeControl,
  PermissionControl,
  PermissionMode,
  QueueDeliveryMode,
  QueueModeControl,
  ThinkingControl,
} from "./chipTypes";
import { ComposerControlPill, type ComposerPillSection, type ComposerPillTone } from "./ComposerControlPill";
import type { ComposerControlChange } from "../MobileChatComposer";

const PERMISSION_LABELS: Record<PermissionMode, string> = {
  supervised: "Ask",
  "auto-accept-edits": "Auto-edit",
  auto: "Auto",
  "full-access": "Full access",
};

const PERMISSION_TONES: Record<PermissionMode, ComposerPillTone> = {
  supervised: null,
  "auto-accept-edits": "warning",
  auto: "warning",
  "full-access": "danger",
};

const DELIVERY_MODES: readonly QueueDeliveryMode[] = ["all", "one-at-a-time"];

const plain = (values: readonly string[]) => values.map((value) => ({ value, label: value }));

export interface ComposerSessionOptionsProps {
  readonly composerCapabilities?: ReferenceComposerCapabilities | null;
  readonly onApplyControl?: (change: ComposerControlChange) => void;
  readonly permissionControl?: PermissionControl;
  readonly executionModeControl?: ExecutionModeControl;
  readonly agentControl?: AgentControl;
  readonly thinkingControl?: ThinkingControl;
  readonly fastModeControl?: FastModeControl;
  readonly additionalDirsControl?: AdditionalDirsControl;
  readonly queueModeControl?: QueueModeControl;
}

export function ComposerSessionOptions({
  composerCapabilities,
  onApplyControl,
  permissionControl,
  executionModeControl,
  agentControl,
  thinkingControl,
  fastModeControl,
  additionalDirsControl,
  queueModeControl,
}: ComposerSessionOptionsProps) {
  const density = useChatDensity();
  const desktop = density === "desktop";
  const models = composerCapabilities?.models ?? null;
  const modelChoices = models?.choices ?? [];
  const selectedModel = modelChoices.find((choice) => choice.id === models?.current) ?? null;
  const effortChoices = selectedModel?.efforts.filter((effort) => effort.length > 0) ?? [];
  const [effort, setEffort] = useState<string | null>(null);
  const [newDir, setNewDir] = useState("");
  useEffect(() => setEffort(null), [models?.current]);

  const modelSections: ComposerPillSection[] = [];
  if (models !== null && modelChoices.length > 0) {
    modelSections.push({
      testId: "composer-model-control",
      label: "Model",
      value: models.current,
      options: modelChoices.map((choice) => ({ value: choice.id, label: choice.label })),
      onSelect: (valueId) => {
        const choice = modelChoices.find((item) => item.id === valueId);
        if (!choice) return;
        onApplyControl?.({ controlId: REFERENCE_CONTROL_MODEL_ID, valueId: choice.id, label: choice.label, apply: models.apply });
      },
    });
    if (effortChoices.length > 0) {
      modelSections.push({
        testId: "composer-effort-control",
        label: "Effort",
        value: effort,
        muted: true,
        options: plain(effortChoices),
        onSelect: (valueId) => {
          setEffort(valueId);
          onApplyControl?.({ controlId: REFERENCE_CONTROL_EFFORT_ID, valueId, label: valueId, apply: models.apply });
        },
      });
    }
  }

  const modeSections: ComposerPillSection[] = [];
  if (executionModeControl !== undefined && executionModeControl.modes.length > 0) {
    modeSections.push({
      testId: "composer-execution-mode-control",
      label: "Mode",
      value: executionModeControl.current,
      options: plain(executionModeControl.modes),
      onSelect: (mode) => executionModeControl.onChange(mode),
    });
  }
  if (permissionControl != null && permissionControl.modes.length > 0) {
    modeSections.push({
      testId: "composer-permission-control",
      label: "Permission",
      value: permissionControl.current,
      tone: permissionControl.current === null ? null : PERMISSION_TONES[permissionControl.current],
      options: permissionControl.modes.map((mode) => ({ value: mode, label: PERMISSION_LABELS[mode] })),
      onSelect: (mode) => permissionControl.onChange(mode as PermissionMode),
    });
  }

  const tuneSections: ComposerPillSection[] = [];
  if (agentControl !== undefined && agentControl.agents.length > 0) {
    tuneSections.push({
      testId: "composer-agent-control",
      label: "Agent",
      value: agentControl.current,
      inTrigger: false,
      options: plain(agentControl.agents),
      onSelect: (agent) => agentControl.onChange(agent),
    });
  }
  if (thinkingControl !== undefined && thinkingControl.levels.length > 0) {
    tuneSections.push({
      testId: "composer-thinking-control",
      label: "Thinking",
      value: thinkingControl.current,
      inTrigger: false,
      options: plain(thinkingControl.levels),
      onSelect: (level) => thinkingControl.onChange(level),
    });
  }
  for (const option of composerCapabilities?.options ?? []) {
    if (option.apply === "start-only" || option.values.length === 0) continue;
    tuneSections.push({
      testId: `composer-option-${option.id}`,
      label: option.label,
      value: option.current,
      inTrigger: false,
      options: plain(option.values),
      onSelect: (valueId) => onApplyControl?.({ controlId: option.id, valueId, label: valueId, apply: option.apply }),
    });
  }
  if (queueModeControl !== undefined) {
    tuneSections.push(
      {
        testId: "composer-steering-mode-control",
        label: "Steer delivery",
        value: queueModeControl.steeringMode,
        inTrigger: false,
        options: plain(DELIVERY_MODES),
        onSelect: (mode) => queueModeControl.onChangeSteering(mode as QueueDeliveryMode),
      },
      {
        testId: "composer-followup-mode-control",
        label: "Queue delivery",
        value: queueModeControl.followUpMode,
        inTrigger: false,
        options: plain(DELIVERY_MODES),
        onSelect: (mode) => queueModeControl.onChangeFollowUp(mode as QueueDeliveryMode),
      },
    );
  }
  const hasTune = tuneSections.length > 0 || fastModeControl !== undefined || additionalDirsControl !== undefined;
  if (modelSections.length === 0 && modeSections.length === 0 && !hasTune) return null;

  const addDir = () => {
    const trimmed = newDir.trim();
    if (trimmed.length === 0 || additionalDirsControl === undefined) return;
    additionalDirsControl.onAdd(trimmed);
    setNewDir("");
  };
  const rowHeight = desktop ? "min-h-8" : "min-h-11";

  return (
    <div data-testid="composer-session-options" className={cn("flex items-center", desktop ? "min-w-0 flex-wrap gap-1.5" : "shrink-0 flex-nowrap gap-1")}>
      {modelSections.length > 0 && (
        <ComposerControlPill testId="composer-model-pill" label="Model" sections={modelSections} />
      )}
      {modeSections.length > 0 && (
        <ComposerControlPill testId="composer-mode-pill" label="Mode and permission" sections={modeSections} />
      )}
      {hasTune && (
        <ComposerControlPill
          testId="composer-tune-pill"
          label="Session options"
          sections={tuneSections}
          icon={<SlidersHorizontal aria-hidden="true" className="size-3.5 shrink-0" />}
          badge={fastModeControl?.enabled === true || (additionalDirsControl?.dirs.length ?? 0) > 0}
        >
          {fastModeControl !== undefined && (
            <button
              type="button"
              data-testid="composer-fast-mode-toggle"
              aria-pressed={fastModeControl.enabled}
              onClick={() => fastModeControl.onChange(!fastModeControl.enabled)}
              className={cn(
                "flex items-center justify-between gap-3 rounded-lg px-2.5 text-left text-chat-foreground transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                rowHeight,
                desktop ? "text-[13px]" : "text-[15px]",
              )}
            >
              <span>Fast mode</span>
              <span
                aria-hidden="true"
                className={cn(
                  "relative h-4 w-7 shrink-0 rounded-full transition-colors",
                  fastModeControl.enabled ? "bg-chat-primary" : "bg-chat-border",
                )}
              >
                <span
                  className={cn(
                    "absolute top-0.5 size-3 rounded-full bg-chat-screen transition-transform",
                    fastModeControl.enabled ? "translate-x-3.5" : "translate-x-0.5",
                  )}
                />
              </span>
            </button>
          )}
          {additionalDirsControl !== undefined && (
            <div
              data-testid="composer-additional-dirs"
              role="group"
              aria-label="Additional directories"
              className="flex flex-col gap-1 border-t border-chat-border px-1 pt-2"
            >
              <span className="px-1.5 text-[11px] font-medium uppercase tracking-wide text-chat-foreground-tertiary">
                Directories
              </span>
              {additionalDirsControl.dirs.map((dir, index) => (
                <span key={`${dir}-${index}`} data-testid={`composer-additional-dir-${index}`} className="flex items-center gap-1 pl-1.5">
                  <span className="min-w-0 flex-1 truncate font-mono text-xs text-chat-foreground">{dir}</span>
                  <button
                    type="button"
                    data-testid={`composer-additional-dir-remove-${index}`}
                    aria-label={`Remove additional directory ${dir}`}
                    onClick={() => additionalDirsControl.onRemove(dir)}
                    className={cn(
                      "flex shrink-0 items-center justify-center rounded-md text-chat-foreground-secondary transition-colors hover:text-chat-danger focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                      desktop ? "size-7" : "size-11",
                    )}
                  >
                    <X aria-hidden="true" className="size-3.5" />
                  </button>
                </span>
              ))}
              <span className="flex items-center gap-1">
                <input
                  data-testid="composer-additional-dir-input"
                  aria-label="Add an additional directory"
                  placeholder="Add a directory…"
                  value={newDir}
                  onChange={(event) => setNewDir(event.currentTarget.value)}
                  onKeyDown={(event) => {
                    if (event.key === "Enter" && !isImeConfirmingKey(event, false)) {
                      event.preventDefault();
                      addDir();
                    }
                  }}
                  className={cn(
                    "min-w-0 flex-1 rounded-md border border-chat-border bg-chat-screen px-2 font-mono text-chat-foreground placeholder:text-chat-foreground-tertiary focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                    desktop ? "h-8 text-xs" : "min-h-11 text-base",
                  )}
                />
                <button
                  type="button"
                  data-testid="composer-additional-dir-add"
                  aria-label="Add directory"
                  onClick={addDir}
                  className={cn(
                    "flex shrink-0 items-center justify-center rounded-md text-chat-foreground-secondary transition-colors hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                    desktop ? "size-8" : "size-11",
                  )}
                >
                  <Plus aria-hidden="true" className="size-3.5" />
                </button>
              </span>
            </div>
          )}
        </ComposerControlPill>
      )}
    </div>
  );
}
