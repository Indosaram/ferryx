import { useEffect, useState } from "react";
import type { PickerHarness } from "../../../components/supervisorChat/SupervisorModelPicker";
import { agentDisplayNameForType } from "../../../lib/agentTitle";
import { supportsLaunchEffort } from "../../../lib/chatLaunchTypes";
import { useChatDensity } from "../ChatDensityContext";
import { REFERENCE_CONTROL_EFFORT_ID, REFERENCE_CONTROL_MODEL_ID } from "../referenceControl";
import type { ReferenceComposerCapabilities } from "../referenceTypes";
import type { ExecutionModeControl, PermissionControl, PermissionMode, ThinkingControl } from "./chipTypes";
import type { ComposerPillSection } from "./ComposerControlPill";
import { ComposerSettingPills, type ComposerLevelSetting, type ComposerModelSetting } from "./ComposerSettingPills";
import type { ComposerControlChange } from "../MobileChatComposer";
import type { ComposerHarnessChoices } from "./composerTypes";

import { tr } from "../../../mail/app/i18n/language";
const plain = (values: readonly string[]) => values.map((value) => ({ value, label: value }));

const pickerHarness = (id: string, label: string, models: PickerHarness["models"] = []): PickerHarness => ({
  id,
  label,
  available: true,
  unavailableReason: null,
  defaultModel: null,
  models,
  permissionModes: [],
  images: false,
  logo: id,
});

export interface ComposerSessionOptionsProps {
  /** The desktop toolbar draws access on its left and the model on its right; absent draws both. */
  readonly only?: "access" | "model";
  readonly hidesModel?: boolean;
  readonly composerCapabilities?: ReferenceComposerCapabilities | null;
  readonly onApplyControl?: (change: ComposerControlChange) => void;
  readonly agentType?: string | null;
  readonly harnessChoices?: ComposerHarnessChoices;
  readonly permissionControl?: PermissionControl;
  readonly executionModeControl?: ExecutionModeControl;
  readonly thinkingControl?: ThinkingControl;
}

/** The settings of a chat with a running agent, read from what the agent says it can change. */
export function ComposerSessionOptions({
  only,
  hidesModel = false,
  composerCapabilities,
  onApplyControl,
  agentType,
  harnessChoices,
  permissionControl,
  executionModeControl,
  thinkingControl,
}: ComposerSessionOptionsProps) {
  const desktop = useChatDensity() === "desktop";
  const models = composerCapabilities?.models ?? null;
  const modelChoices = models?.choices ?? [];
  const selectedModel = modelChoices.find((choice) => choice.id === models?.current) ?? null;
  const effortChoices = selectedModel?.efforts.filter((effort) => effort.length > 0) ?? [];
  const [effort, setEffort] = useState<string | null>(null);
  useEffect(() => setEffort(null), [models?.current]);
  const harnessId = agentType || "agent";
  const otherHarnesses = harnessChoices?.others ?? [];

  // The reasoning level has one control: the model sheet's slider where it has one, else the
  // agent's own option, which knows the current level, else the plain list of levels.
  const sheetSetsEffort = hidesModel && supportsLaunchEffort(agentType);
  const tuneOptions = (composerCapabilities?.options ?? []).filter(
    (option) =>
      option.apply !== "start-only" &&
      option.values.length > 0 &&
      !(sheetSetsEffort && option.id === REFERENCE_CONTROL_EFFORT_ID),
  );
  const effortOption = tuneOptions.find((option) => option.id === REFERENCE_CONTROL_EFFORT_ID);
  const level: ComposerLevelSetting | undefined = effortOption
    ? {
        testId: `composer-option-${effortOption.id}`,
        label: effortOption.label,
        levels: effortOption.values,
        current: effortOption.current,
        onChange: (valueId: string) =>
          onApplyControl?.({ controlId: effortOption.id, valueId, label: valueId, apply: effortOption.apply }),
      }
    : thinkingControl !== undefined && thinkingControl.levels.length > 0 && !sheetSetsEffort
      ? { testId: "composer-thinking-control", label: tr("Thinking", "생각"), levels: thinkingControl.levels, current: thinkingControl.current, onChange: thinkingControl.onChange }
      : undefined;
  const modelEffort =
    models !== null && effortChoices.length > 0
      ? {
          levels: effortChoices,
          current: effort,
          onChange: (valueId: string) => {
            setEffort(valueId);
            onApplyControl?.({ controlId: REFERENCE_CONTROL_EFFORT_ID, valueId, label: valueId, apply: models.apply });
          },
        }
      : null;
  const pickerEffort = level ?? modelEffort;

  const model: ComposerModelSetting | undefined =
    !hidesModel && (modelChoices.length > 0 || otherHarnesses.length > 0)
      ? {
          harnesses: [
            pickerHarness(
              harnessId,
              agentDisplayNameForType(harnessId) ?? harnessId,
              modelChoices.map((choice) => ({
                id: choice.id,
                name: choice.label,
                ...(choice.id === models?.current && pickerEffort !== null ? { efforts: pickerEffort.levels } : {}),
              })),
            ),
            ...otherHarnesses.map((harness) => pickerHarness(harness.id, harness.label)),
          ],
          harnessId,
          modelId: models?.current ?? null,
          modelName: selectedModel ? (selectedModel.label.split("/").pop() ?? selectedModel.label) : null,
          logo: models?.current || !desktop ? harnessId : null,
          onSelect: (id, modelId, close) => {
            close();
            if (id !== harnessId) {
              harnessChoices?.onOpen(id);
              return;
            }
            const choice = modelChoices.find((item) => item.id === modelId);
            if (!choice || !models) return;
            onApplyControl?.({ controlId: REFERENCE_CONTROL_MODEL_ID, valueId: choice.id, label: choice.label, apply: models.apply });
          },
          effort: pickerEffort?.current ?? null,
          onEffortChange: (value) => pickerEffort?.onChange(value),
          notice: otherHarnesses.length > 0 ? tr("Another agent opens in a new chat beside this one.", "다른 에이전트는 이 대화 옆의 새 대화에서 열립니다.") : null,
        }
      : undefined;

  const modeSections: ComposerPillSection[] =
    executionModeControl !== undefined && executionModeControl.modes.length > 0
      ? [
          {
            testId: "composer-execution-mode-control",
            label: tr("Mode", "모드"),
            value: executionModeControl.current,
            options: plain(executionModeControl.modes),
            onSelect: (mode) => executionModeControl.onChange(mode),
          },
        ]
      : [];

  return (
    <ComposerSettingPills
      only={only}
      access={
        permissionControl != null && permissionControl.modes.length > 0
          ? {
              modes: permissionControl.modes,
              current: permissionControl.current,
              onChange: (mode) => permissionControl.onChange(mode as PermissionMode),
            }
          : undefined
      }
      model={model}
      level={level}
      modeSections={modeSections}
      tuneSections={tuneOptions
        .filter((option) => option !== effortOption)
        .map((option) => ({
          testId: `composer-option-${option.id}`,
          label: option.label,
          value: option.current,
          inTrigger: false,
          options: plain(option.values),
          onSelect: (valueId) => onApplyControl?.({ controlId: option.id, valueId, label: valueId, apply: option.apply }),
        }))}
    />
  );
}
