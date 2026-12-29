import { useEffect, useState } from "react";
import { SlidersHorizontal } from "lucide-react";
import { cn } from "../../../lib/cn";
import { chatDensityClasses, useChatDensity } from "../ChatDensityContext";
import { REFERENCE_CONTROL_EFFORT_ID, REFERENCE_CONTROL_MODEL_ID } from "../referenceControl";
import type { ReferenceComposerCapabilities } from "../referenceTypes";
import type {
  ExecutionModeControl,
  PermissionControl,
  PermissionMode,
  ThinkingControl,
} from "./chipTypes";
import { ComposerControlPill, type ComposerPillSection, type ComposerPillTone } from "./ComposerControlPill";
import type { ComposerControlChange } from "../MobileChatComposer";

import { tr } from "../../../mail/app/i18n/language";
const PERMISSION_LABELS: Record<PermissionMode, string> = {
  get supervised() { return tr("Ask", "묻기"); },
  "auto-accept-edits": tr("Auto-edit", "자동 편집"),
  auto: "Auto",
  "full-access": "Full access",
};

const PERMISSION_TONES: Record<PermissionMode, ComposerPillTone> = {
  supervised: null,
  "auto-accept-edits": "warning",
  auto: "warning",
  "full-access": "danger",
};

const plain = (values: readonly string[]) => values.map((value) => ({ value, label: value }));

export interface ComposerSessionOptionsProps {
  readonly composerCapabilities?: ReferenceComposerCapabilities | null;
  readonly onApplyControl?: (change: ComposerControlChange) => void;
  readonly permissionControl?: PermissionControl;
  readonly executionModeControl?: ExecutionModeControl;
  readonly thinkingControl?: ThinkingControl;
}

export function ComposerSessionOptions({
  composerCapabilities,
  onApplyControl,
  permissionControl,
  executionModeControl,
  thinkingControl,
}: ComposerSessionOptionsProps) {
  const density = useChatDensity();
  const dc = chatDensityClasses(density);
  const popoverAlign = density === "desktop" ? "end" : undefined;
  const models = composerCapabilities?.models ?? null;
  const modelChoices = models?.choices ?? [];
  const selectedModel = modelChoices.find((choice) => choice.id === models?.current) ?? null;
  const effortChoices = selectedModel?.efforts.filter((effort) => effort.length > 0) ?? [];
  const [effort, setEffort] = useState<string | null>(null);
  useEffect(() => setEffort(null), [models?.current]);

  const modelSections: ComposerPillSection[] = [];
  if (models !== null && modelChoices.length > 0) {
    modelSections.push({
      testId: "composer-model-control",
      get label() { return tr("Model", "모델"); },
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
        get label() { return tr("Effort", "추론 강도"); },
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
      get label() { return tr("Mode", "모드"); },
      value: executionModeControl.current,
      options: plain(executionModeControl.modes),
      onSelect: (mode) => executionModeControl.onChange(mode),
    });
  }
  if (permissionControl != null && permissionControl.modes.length > 0) {
    modeSections.push({
      testId: "composer-permission-control",
      get label() { return tr("Permission", "권한"); },
      value: permissionControl.current,
      tone: permissionControl.current === null ? null : PERMISSION_TONES[permissionControl.current],
      options: permissionControl.modes.map((mode) => ({ value: mode, label: PERMISSION_LABELS[mode] })),
      onSelect: (mode) => permissionControl.onChange(mode as PermissionMode),
    });
  }

  const tuneSections: ComposerPillSection[] = [];
  if (thinkingControl !== undefined && thinkingControl.levels.length > 0) {
    tuneSections.push({
      testId: "composer-thinking-control",
      get label() { return tr("Thinking", "사고"); },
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
  if (modelSections.length === 0 && modeSections.length === 0 && tuneSections.length === 0) return null;

  return (
    <div data-testid="composer-session-options" className={cn("flex items-center", dc.sessionOptionsWrap)}>
      {modelSections.length > 0 && (
        <ComposerControlPill testId="composer-model-pill" label={tr("Model", "모델")} sections={modelSections} align={popoverAlign} />
      )}
      {modeSections.length > 0 && (
        <ComposerControlPill testId="composer-mode-pill" label={tr("Mode and permission", "모드 및 권한")} sections={modeSections} align={popoverAlign} />
      )}
      {tuneSections.length > 0 && (
        <ComposerControlPill
          testId="composer-tune-pill"
          label={tr("Session options", "세션 옵션")}
          sections={tuneSections}
          align={popoverAlign}
          icon={<SlidersHorizontal aria-hidden="true" className="size-3.5 shrink-0" />}
        />
      )}
    </div>
  );
}
