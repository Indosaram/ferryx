import { useCallback, useEffect, useState } from "react";
import { ChevronRight, Gauge, Lock, PencilLine, ShieldAlert, SlidersHorizontal } from "lucide-react";
import { EffortSlider, HarnessLogo, SupervisorModelPicker, effortLabel, type PickerHarness } from "../../../components/supervisorChat/SupervisorModelPicker";
import { agentDisplayNameForType } from "../../../lib/agentTitle";
import { supportsLaunchEffort } from "../../../lib/chatLaunchTypes";
import { cn } from "../../../lib/cn";
import { readModelFavorites, writeModelFavorites } from "../../../lib/supervisorModelFavorites";
import { chatDensityClasses, useChatDensity } from "../ChatDensityContext";
import { REFERENCE_CONTROL_EFFORT_ID, REFERENCE_CONTROL_MODEL_ID } from "../referenceControl";
import type { ReferenceComposerCapabilities } from "../referenceTypes";
import type {
  ExecutionModeControl,
  PermissionControl,
  PermissionMode,
  ThinkingControl,
} from "./chipTypes";
import { ComposerControlPill, type ComposerPillSection } from "./ComposerControlPill";
import type { ComposerControlChange } from "../MobileChatComposer";
import type { ComposerHarnessChoices } from "./composerTypes";

const PERMISSION_CHOICES: Record<PermissionMode, { readonly label: string; readonly description: string; readonly Icon: typeof Lock }> = {
  supervised: { label: "Supervised", description: "Ask before commands and file changes.", Icon: Lock },
  "auto-accept-edits": { label: "Auto-accept edits", description: "Auto-approve edits, ask before other actions.", Icon: PencilLine },
  auto: { label: "Auto", description: "Approve routine actions; ask before others.", Icon: SlidersHorizontal },
  "full-access": { label: "Full access", description: "Allow commands and edits without prompts.", Icon: ShieldAlert },
};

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
  const density = useChatDensity();
  const dc = chatDensityClasses(density);
  const desktop = density === "desktop";
  const popoverAlign = desktop ? "end" : undefined;
  const [modelOpen, setModelOpen] = useState(false);
  const models = composerCapabilities?.models ?? null;
  const modelChoices = models?.choices ?? [];
  const selectedModel = modelChoices.find((choice) => choice.id === models?.current) ?? null;
  const effortChoices = selectedModel?.efforts.filter((effort) => effort.length > 0) ?? [];
  const [effort, setEffort] = useState<string | null>(null);
  useEffect(() => setEffort(null), [models?.current]);
  const [favorites, setFavorites] = useState(readModelFavorites);
  const toggleFavorite = useCallback((key: string) => {
    setFavorites((current) => {
      const next = current.includes(key) ? current.filter((entry) => entry !== key) : [...current, key];
      writeModelFavorites(next);
      return next;
    });
  }, []);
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
  const level = effortOption
    ? {
        levels: effortOption.values,
        current: effortOption.current,
        onChange: (valueId: string) =>
          onApplyControl?.({ controlId: effortOption.id, valueId, label: valueId, apply: effortOption.apply }),
      }
    : thinkingControl !== undefined && thinkingControl.levels.length > 0 && !sheetSetsEffort
      ? { levels: thinkingControl.levels, current: thinkingControl.current, onChange: thinkingControl.onChange }
      : null;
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
  // The picker's column repeats the level button on a desktop; a phone keeps one place for it.
  const pickerEffort = (desktop ? level : null) ?? (level === null ? modelEffort : null);

  const modelSections: ComposerPillSection[] = [];
  if (!hidesModel && (modelChoices.length > 0 || otherHarnesses.length > 0)) {
    const selectModel = (valueId: string) => {
      const choice = modelChoices.find((item) => item.id === valueId);
      if (!choice || !models) return;
      onApplyControl?.({ controlId: REFERENCE_CONTROL_MODEL_ID, valueId: choice.id, label: choice.label, apply: models.apply });
    };
    modelSections.push({
      testId: "composer-model-control",
      label: "Model",
      value: models?.current ?? null,
      options: modelChoices.map((choice) => ({ value: choice.id, label: choice.label.split("/").pop() ?? choice.label })),
      onSelect: selectModel,
      content: (close) => (
        <SupervisorModelPicker
          harnesses={[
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
          ]}
          selectedHarnessId={harnessId}
          selectedModelId={models?.current ?? null}
          onSelect={(id, modelId) => {
            close();
            if (id !== harnessId) harnessChoices?.onOpen(id);
            else if (modelId !== null) selectModel(modelId);
          }}
          effort={pickerEffort?.current ?? null}
          onEffortChange={(value) => pickerEffort?.onChange(value)}
          favorites={favorites}
          onToggleFavorite={toggleFavorite}
          notice={otherHarnesses.length > 0 ? "Another agent opens in a new chat beside this one." : null}
          mobile={!desktop}
          className={desktop ? "border-0 bg-transparent shadow-none" : undefined}
        />
      ),
    });
  }

  const modeSections: ComposerPillSection[] = [];
  if (permissionControl != null && permissionControl.modes.length > 0) {
    modeSections.push({
      testId: "composer-permission-control",
      label: "Permission",
      value: permissionControl.current,
      options: permissionControl.modes.map((mode) => {
        const { label, description, Icon } = PERMISSION_CHOICES[mode];
        return { value: mode, label, description, icon: <Icon aria-hidden="true" className={cn("shrink-0", dc.composerIcon)} /> };
      }),
      onSelect: (mode) => permissionControl.onChange(mode as PermissionMode),
    });
  }
  if (executionModeControl !== undefined && executionModeControl.modes.length > 0) {
    modeSections.push({
      testId: "composer-execution-mode-control",
      label: "Mode",
      value: executionModeControl.current,
      options: plain(executionModeControl.modes),
      onSelect: (mode) => executionModeControl.onChange(mode),
    });
  }

  const tuneSections: ComposerPillSection[] = [];
  const currentModelName = modelSections[0]?.options.find((option) => option.value === models?.current)?.label;
  if (level !== null) {
    tuneSections.push({
      testId: effortOption ? `composer-option-${effortOption.id}` : "composer-thinking-control",
      label: effortOption?.label ?? "Thinking",
      value: level.current,
      inTrigger: false,
      options: level.levels.map((value) => ({ value, label: effortLabel(value) })),
      onSelect: level.onChange,
      narrow: true,
      content: desktop
        ? (close) => (
            <div className="flex w-64 max-w-full flex-col items-center gap-3 px-3 pb-3 pt-2 text-chat-foreground">
              <div className="flex flex-col items-center">
                <span aria-live="polite" className="text-sm font-semibold">{effortLabel(level.current)}</span>
                {currentModelName ? (
                  <button
                    type="button"
                    onClick={() => {
                      close();
                      setModelOpen(true);
                    }}
                    className="flex items-center gap-0.5 rounded px-1.5 py-0.5 text-xs text-chat-foreground-secondary hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                  >
                    {currentModelName}
                    <ChevronRight aria-hidden="true" className="size-3" />
                  </button>
                ) : null}
              </div>
              <EffortSlider efforts={level.levels} effort={level.current} onEffortChange={level.onChange} orientation="horizontal" />
            </div>
          )
        : undefined,
    });
  }
  for (const option of tuneOptions) {
    if (option === effortOption) continue;
    tuneSections.push({
      testId: `composer-option-${option.id}`,
      label: option.label,
      value: option.current,
      inTrigger: false,
      options: plain(option.values),
      onSelect: (valueId) => onApplyControl?.({ controlId: option.id, valueId, label: valueId, apply: option.apply }),
    });
  }
  const showsModel = only !== "access" && modelSections.length > 0;
  const showsAccess = only !== "model" && modeSections.length > 0;
  const showsTune = only !== "access" && tuneSections.length > 0;
  if (!showsModel && !showsAccess && !showsTune) return null;
  const TuneIcon = level === null ? SlidersHorizontal : Gauge;

  return (
    <div
      data-testid={only === "access" ? "composer-access-options" : "composer-session-options"}
      className={cn("flex items-center", dc.sessionOptionsWrap)}
    >
      {showsAccess && (
        <ComposerControlPill testId="composer-mode-pill" label="Mode and permission" sections={modeSections} />
      )}
      {showsModel && (
        <ComposerControlPill
          testId="composer-model-pill"
          label="Model"
          sections={modelSections}
          align={popoverAlign}
          icon={models?.current || !desktop ? <HarnessLogo logo={harnessId} className={cn("shrink-0", dc.composerIcon)} /> : undefined}
          iconOnly={!desktop}
          placeholder="Choose a model"
          open={modelOpen}
          onOpenChange={setModelOpen}
        />
      )}
      {showsTune && (
        <ComposerControlPill
          testId="composer-tune-pill"
          label="Session options"
          sections={tuneSections}
          align={popoverAlign}
          icon={<TuneIcon aria-hidden="true" className={cn("shrink-0", dc.composerIcon)} />}
        />
      )}
    </div>
  );
}
