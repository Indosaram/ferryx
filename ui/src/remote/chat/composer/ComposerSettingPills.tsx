import { useCallback, useState } from "react";
import { Gauge, ListChecks, Lock, PencilLine, ShieldAlert, SlidersHorizontal } from "lucide-react";
import { EffortSlider, HarnessLogo, SupervisorModelPicker, effortLabel, type PickerHarness } from "../../../components/supervisorChat/SupervisorModelPicker";
import { cn } from "../../../lib/cn";
import { readModelFavorites, writeModelFavorites } from "../../../lib/supervisorModelFavorites";
import { chatDensityClasses, useChatDensity } from "../ChatDensityContext";
import type { PermissionMode } from "./chipTypes";
import { ComposerControlPill, type ComposerPillSection } from "./ComposerControlPill";

/** A supervisor thread can also be stored as plan only. */
export type ComposerAccessMode = PermissionMode | "plan";

const ACCESS_CHOICES: Record<ComposerAccessMode, { readonly label: string; readonly description: string; readonly Icon: typeof Lock }> = {
  supervised: { label: "Supervised", description: "Ask before commands and file changes.", Icon: Lock },
  "auto-accept-edits": { label: "Auto-accept edits", description: "Auto-approve edits, ask before other actions.", Icon: PencilLine },
  auto: { label: "Auto", description: "Approve routine actions; ask before others.", Icon: SlidersHorizontal },
  "full-access": { label: "Full access", description: "Allow commands and edits without prompts.", Icon: ShieldAlert },
  plan: { label: "Plan", description: "Plan only; change nothing.", Icon: ListChecks },
};

export interface ComposerAccessSetting {
  readonly modes: readonly ComposerAccessMode[];
  readonly current: ComposerAccessMode | null;
  readonly onChange: (mode: ComposerAccessMode) => void;
}

export interface ComposerModelSetting {
  readonly harnesses: readonly PickerHarness[];
  readonly harnessId: string;
  readonly modelId: string | null;
  /** The chosen model as the button names it. */
  readonly modelName: string | null;
  /** Leads the button; a phone draws nothing else. */
  readonly logo: string | null;
  /** Names the button and its menu. */
  readonly label?: string;
  readonly placeholder?: string;
  /** `close` shuts the picker, which otherwise stays open for the next choice. */
  readonly onSelect: (harnessId: string, modelId: string | null, close: () => void) => void;
  /** The level the picker's own column shows. */
  readonly effort: string | null;
  readonly onEffortChange: (effort: string) => void;
  readonly notice?: string | null;
}

export interface ComposerLevelSetting {
  readonly testId: string;
  readonly label: string;
  readonly levels: readonly string[];
  readonly current: string | null;
  readonly onChange: (level: string) => void;
}

/** What a chat lets its composer set. Every chat hands its choices over in this one form. */
export interface ComposerSettings {
  readonly access?: ComposerAccessSetting;
  readonly model?: ComposerModelSetting;
  readonly level?: ComposerLevelSetting;
  /** Further choices beside access, and beside the level. */
  readonly modeSections?: readonly ComposerPillSection[];
  readonly tuneSections?: readonly ComposerPillSection[];
  readonly disabled?: boolean;
}

export interface ComposerSettingPillsProps extends ComposerSettings {
  /** The desktop toolbar draws access on its left and the model on its right; absent draws both. */
  readonly only?: "access" | "model";
}

/** The composer's access, model and level buttons, shared by the pane chat, the phone and the supervisor. */
export function ComposerSettingPills({ only, access, model, level, modeSections = [], tuneSections = [], disabled = false }: ComposerSettingPillsProps) {
  const density = useChatDensity();
  const dc = chatDensityClasses(density);
  const desktop = density === "desktop";
  const popoverAlign = desktop ? "end" : undefined;
  const [modelOpen, setModelOpen] = useState(false);
  const [favorites, setFavorites] = useState(readModelFavorites);
  const toggleFavorite = useCallback((key: string) => {
    setFavorites((current) => {
      const next = current.includes(key) ? current.filter((entry) => entry !== key) : [...current, key];
      writeModelFavorites(next);
      return next;
    });
  }, []);

  const accessSections: ComposerPillSection[] = access
    ? [
        {
          testId: "composer-permission-control",
          label: "Permission",
          value: access.current,
          options: access.modes.map((mode) => {
            const { label, description, Icon } = ACCESS_CHOICES[mode];
            return { value: mode, label, description, icon: <Icon aria-hidden="true" className={cn("shrink-0", dc.composerIcon)} /> };
          }),
          onSelect: (mode) => access.onChange(mode as ComposerAccessMode),
        },
        ...modeSections,
      ]
    : [...modeSections];

  const modelSections: ComposerPillSection[] =
    model
      ? [
          {
            testId: "composer-model-control",
            label: "Model",
            value: model.modelId,
            options: model.modelId === null ? [] : [{ value: model.modelId, label: model.modelName ?? model.modelId }],
            onSelect: (id) => model.onSelect(model.harnessId, id, () => setModelOpen(false)),
            content: (close) => (
              <SupervisorModelPicker
                harnesses={model.harnesses}
                selectedHarnessId={model.harnessId}
                selectedModelId={model.modelId}
                onSelect={(harnessId, modelId) => model.onSelect(harnessId, modelId, close)}
                effort={model.effort}
                onEffortChange={model.onEffortChange}
                favorites={favorites}
                onToggleFavorite={toggleFavorite}
                notice={model.notice}
                mobile={!desktop}
                className={desktop ? "border-0 bg-transparent shadow-none" : undefined}
              />
            ),
          },
        ]
      : [];

  // The model picker sets the level of the model in use; a button beside it would repeat that.
  const ownLevel = model?.modelId ? undefined : level;
  const levelSections: ComposerPillSection[] = ownLevel
    ? [
        {
          testId: ownLevel.testId,
          label: ownLevel.label,
          value: ownLevel.current,
          inTrigger: false,
          options: ownLevel.levels.map((value) => ({ value, label: effortLabel(value) })),
          onSelect: ownLevel.onChange,
          narrow: true,
          content: desktop
            ? () => (
                <div className="flex w-64 max-w-full flex-col items-center gap-3 px-3 pb-3 pt-2 text-chat-foreground">
                  <div className="flex flex-col items-center">
                    <span aria-live="polite" className="text-sm font-semibold">{effortLabel(ownLevel.current)}</span>
                  </div>
                  <EffortSlider efforts={ownLevel.levels} effort={ownLevel.current} onEffortChange={ownLevel.onChange} orientation="horizontal" />
                </div>
              )
            : undefined,
        },
        ...tuneSections,
      ]
    : [...tuneSections];

  const showsModel = only !== "access" && modelSections.length > 0;
  const showsAccess = only !== "model" && accessSections.length > 0;
  const showsTune = only !== "access" && levelSections.length > 0;
  if (!showsModel && !showsAccess && !showsTune) return null;
  const TuneIcon = ownLevel ? Gauge : SlidersHorizontal;

  return (
    <div
      data-testid={only === "access" ? "composer-access-options" : "composer-session-options"}
      className={cn("flex items-center", dc.sessionOptionsWrap)}
    >
      {showsAccess && (
        <ComposerControlPill testId="composer-mode-pill" label="Mode and permission" sections={accessSections} disabled={disabled} />
      )}
      {showsModel && model && (
        <ComposerControlPill
          testId="composer-model-pill"
          label={model.label ?? "Model"}
          sections={modelSections}
          align={popoverAlign}
          icon={model.logo === null ? undefined : <HarnessLogo logo={model.logo} className="size-4 shrink-0" />}
          shrinks
          placeholder={model.placeholder ?? "Choose a model"}
          open={modelOpen}
          onOpenChange={setModelOpen}
          disabled={disabled}
        />
      )}
      {showsTune && (
        <ComposerControlPill
          testId="composer-tune-pill"
          label="Session options"
          valueText={ownLevel ? `${ownLevel.label} ${effortLabel(ownLevel.current)}` : undefined}
          sections={levelSections}
          align={popoverAlign}
          icon={<TuneIcon aria-hidden="true" className={cn("shrink-0", dc.composerIcon)} />}
          disabled={disabled}
        />
      )}
    </div>
  );
}
