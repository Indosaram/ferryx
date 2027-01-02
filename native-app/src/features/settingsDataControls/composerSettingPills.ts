import { defaultEnglishTranslator, type Translator } from "./shared";

export type ComposerAccessMode =
  | "supervised"
  | "auto-accept-edits"
  | "auto"
  | "full-access"
  | "plan";

export type ComposerSettingPillsOnly = "access" | "model";

export type ComposerIconName =
  | "Lock"
  | "PencilLine"
  | "SlidersHorizontal"
  | "ShieldAlert"
  | "ListChecks"
  | "Gauge";

export interface ComposerPillOption {
  readonly value: string;
  readonly label: string;
  readonly description?: string;
  readonly icon?: ComposerIconName;
}

export interface ComposerPillSection {
  readonly testId: string;
  readonly label: string;
  readonly current?: string;
  readonly options: readonly ComposerPillOption[];
  readonly onSelect?: (value: string) => void;
  /** Desktop-only horizontal slider mode for ownLevel. */
  readonly useHorizontalSlider?: boolean;
}

export interface ComposerAccessConfig {
  readonly current: ComposerAccessMode;
  readonly modes: readonly ComposerAccessMode[];
  readonly onChange: (mode: ComposerAccessMode) => void;
}

export interface ComposerModelConfig {
  readonly label?: string;
  readonly placeholder?: string;
  readonly logo?: unknown | null;
  readonly modelId: string | null;
  readonly notice?: string;
  readonly effort?: string;
  readonly onSelect: (harnessId: string, modelId: string, close: () => void) => void;
  readonly onEffortChange?: (effort: string) => void;
}

export interface ComposerLevelConfig {
  readonly testId: string;
  readonly label: string;
  readonly current: string;
  readonly levels: readonly string[];
  readonly onChange: (level: string) => void;
}

export interface ComposerSettingPillsInput {
  readonly only?: ComposerSettingPillsOnly;
  readonly disabled?: boolean;
  readonly desktop: boolean;
  readonly access?: ComposerAccessConfig;
  readonly modeSections?: readonly ComposerPillSection[];
  readonly model?: ComposerModelConfig;
  readonly level?: ComposerLevelConfig;
  readonly tuneSections?: readonly ComposerPillSection[];
}

export interface EffortLabelFormatter {
  formatEffortLabel(level: string): string;
}

export interface ModelFavoritesStore {
  readModelFavorites(): readonly string[];
  writeModelFavorites(next: readonly string[]): void;
  subscribe?(listener: (next: readonly string[]) => void): () => void;
}

export interface ComposerSettingPillsState {
  readonly modelOpen: boolean;
  readonly favorites: readonly string[];
}

export type ComposerSettingPillsAction =
  | { readonly type: "SET_MODEL_OPEN"; readonly open: boolean }
  | { readonly type: "TOGGLE_MODEL_OPEN" }
  | { readonly type: "TOGGLE_FAVORITE"; readonly key: string }
  | { readonly type: "SYNC_FAVORITES"; readonly favorites: readonly string[] };

export interface AccessChoiceDescriptor {
  readonly mode: ComposerAccessMode;
  readonly label: string;
  readonly description: string;
  readonly icon: ComposerIconName;
}

export function getAccessChoice(
  mode: string,
  translator: Translator = defaultEnglishTranslator,
): AccessChoiceDescriptor | null {
  // CHECK: Contract notes all strings in ComposerSettingPills.tsx were hardcoded English (defect).
  // Korean translations here are inferred placeholders and should be verified against app i18n strings.
  switch (mode) {
    case "supervised":
      return {
        mode,
        label: translator.tr("Supervised", "감독 모드"),
        description: translator.tr(
          "Ask before commands and file changes.",
          "명령 실행과 파일 변경 전에 확인합니다.",
        ),
        icon: "Lock",
      };
    case "auto-accept-edits":
      return {
        mode,
        label: translator.tr("Auto-accept edits", "편집 자동 승인"),
        description: translator.tr(
          "Auto-approve edits, ask before other actions.",
          "편집은 자동 승인하고 다른 작업 전에 확인합니다.",
        ),
        icon: "PencilLine",
      };
    case "auto":
      return {
        mode,
        label: translator.tr("Auto", "자동"),
        description: translator.tr(
          "Approve routine actions; ask before others.",
          "일반 작업은 승인하고 그 외에는 확인합니다.",
        ),
        icon: "SlidersHorizontal",
      };
    case "full-access":
      return {
        mode,
        label: translator.tr("Full access", "전체 권한"),
        description: translator.tr(
          "Allow commands and edits without prompts.",
          "확인 없이 명령과 편집을 허용합니다.",
        ),
        icon: "ShieldAlert",
      };
    case "plan":
      return {
        mode,
        label: translator.tr("Plan", "계획"),
        description: translator.tr(
          "Plan only; change nothing.",
          "계획만 세우고 아무것도 변경하지 않습니다.",
        ),
        icon: "ListChecks",
      };
    default:
      return null;
  }
}

export function createInitialComposerSettingPillsState(
  favorites: readonly string[],
): ComposerSettingPillsState {
  return {
    modelOpen: false,
    favorites: [...favorites],
  };
}

export function toggleFavoriteList(
  current: readonly string[],
  key: string,
): readonly string[] {
  return current.includes(key)
    ? current.filter((entry) => entry !== key)
    : [...current, key];
}

export function composerSettingPillsReducer(
  state: ComposerSettingPillsState,
  action: ComposerSettingPillsAction,
): ComposerSettingPillsState {
  switch (action.type) {
    case "SET_MODEL_OPEN":
      if (state.modelOpen === action.open) {
        return state;
      }
      return { ...state, modelOpen: action.open };
    case "TOGGLE_MODEL_OPEN":
      return { ...state, modelOpen: !state.modelOpen };
    case "TOGGLE_FAVORITE":
      return {
        ...state,
        favorites: toggleFavoriteList(state.favorites, action.key),
      };
    case "SYNC_FAVORITES":
      return {
        ...state,
        favorites: [...action.favorites],
      };
  }
}

export interface AccessPillViewModel {
  readonly kind: "access";
  readonly testId: "composer-mode-pill";
  readonly label: string;
  readonly disabled: boolean;
  readonly sections: readonly ComposerPillSection[];
}

export interface ModelPillViewModel {
  readonly kind: "model";
  readonly testId: "composer-model-pill";
  readonly label: string;
  readonly placeholder: string;
  readonly shrinks: true;
  readonly disabled: boolean;
  readonly showLogo: boolean;
  readonly logo: unknown | undefined;
  readonly open: boolean;
  readonly popoverAlign: "end" | undefined;
  readonly mobilePicker: boolean;
  readonly hasSelectedModel: boolean;
  readonly notice: string | undefined;
  readonly effort: string | undefined;
  readonly favorites: readonly string[];
}

export interface TunePillViewModel {
  readonly kind: "tune";
  readonly testId: "composer-tune-pill";
  readonly label: string;
  readonly disabled: boolean;
  readonly icon: "Gauge" | "SlidersHorizontal";
  readonly valueText: string | undefined;
  readonly sections: readonly ComposerPillSection[];
}

export type ComposerPillViewModel =
  | AccessPillViewModel
  | ModelPillViewModel
  | TunePillViewModel;

export interface ComposerSettingPillsViewModel {
  readonly visible: boolean;
  readonly containerTestId: "composer-access-options" | "composer-session-options";
  readonly disabled: boolean;
  readonly pills: readonly ComposerPillViewModel[];
}

function hasNonEmptyModelId(model: ComposerModelConfig | undefined): boolean {
  // CHECK: Contract flags a defect in ComposerSettingPills.tsx where `model?.modelId` truthiness
  // hides `ownLevel` for `""` while `model.modelId === null` still creates a model option for `""`.
  // Here both checks treat `null` and `""` consistently as "no model selected".
  return model !== undefined && model.modelId !== null && model.modelId !== "";
}

export function selectComposerSettingPillsViewModel(
  input: ComposerSettingPillsInput,
  state: ComposerSettingPillsState,
  deps: {
    readonly effortFormatter: EffortLabelFormatter;
    readonly translator?: Translator;
  },
): ComposerSettingPillsViewModel {
  const tr = deps.translator ?? defaultEnglishTranslator;
  const disabled = input.disabled ?? false;
  const containerTestId =
    input.only === "access"
      ? "composer-access-options"
      : "composer-session-options";

  const accessSections: ComposerPillSection[] = [];
  if (input.access !== undefined) {
    const access = input.access;
    const permissionOptions: ComposerPillOption[] = [];
    for (const mode of access.modes) {
      const choice = getAccessChoice(mode, tr);
      if (choice !== null) {
        permissionOptions.push({
          value: choice.mode,
          label: choice.label,
          description: choice.description,
          icon: choice.icon,
        });
      }
    }
    if (permissionOptions.length > 0) {
      accessSections.push({
        testId: "composer-permission-control",
        label: tr.tr("Permission", "권한"),
        current: access.current,
        options: permissionOptions,
        onSelect: (mode: string) => {
          const valid = getAccessChoice(mode, tr);
          if (valid !== null) {
            access.onChange(valid.mode);
          }
        },
      });
    }
  }
  if (input.modeSections !== undefined) {
    accessSections.push(...input.modeSections);
  }

  const modelSelected = hasNonEmptyModelId(input.model);
  const showsAccess = input.only !== "access" ? input.only !== "model" && accessSections.length > 0 : accessSections.length > 0;
  // CHECK: Contract states `showsModel = only !== "access" && modelSections.length > 0`,
  // but does not show how `modelSections` is derived beyond `model.modelId === null ? [] : [...]`.
  // Here a model pill is shown whenever `only !== "access"` and `input.model` is provided.
  const showsModel = input.only !== "access" && input.model !== undefined;

  const ownLevel = modelSelected ? undefined : input.level;
  const levelSections: ComposerPillSection[] = [];
  if (ownLevel !== undefined) {
    levelSections.push({
      testId: ownLevel.testId,
      label: ownLevel.label,
      current: ownLevel.current,
      options: ownLevel.levels.map((lvl) => ({
        value: lvl,
        label: deps.effortFormatter.formatEffortLabel(lvl),
      })),
      onSelect: ownLevel.onChange,
      useHorizontalSlider: input.desktop,
    });
  }
  if (input.tuneSections !== undefined) {
    levelSections.push(...input.tuneSections);
  }

  const showsTune = input.only !== "access" && levelSections.length > 0;
  const pills: ComposerPillViewModel[] = [];

  if (showsAccess) {
    pills.push({
      kind: "access",
      testId: "composer-mode-pill",
      label: tr.tr("Mode and permission", "모드 및 권한"),
      disabled,
      sections: accessSections,
    });
  }

  if (showsModel && input.model !== undefined) {
    pills.push({
      kind: "model",
      testId: "composer-model-pill",
      label: input.model.label ?? tr.tr("Model", "모델"),
      placeholder: input.model.placeholder ?? tr.tr("Choose a model", "모델 선택"),
      shrinks: true,
      disabled,
      showLogo: input.model.logo !== null,
      logo: input.model.logo === null ? undefined : input.model.logo,
      open: state.modelOpen,
      popoverAlign: input.desktop ? "end" : undefined,
      mobilePicker: !input.desktop,
      hasSelectedModel: modelSelected,
      notice: input.model.notice,
      effort: input.model.effort,
      favorites: state.favorites,
    });
  }

  if (showsTune) {
    pills.push({
      kind: "tune",
      testId: "composer-tune-pill",
      label: tr.tr("Session options", "세션 옵션"),
      disabled,
      icon: ownLevel !== undefined ? "Gauge" : "SlidersHorizontal",
      valueText:
        ownLevel !== undefined
          ? `${ownLevel.label} ${deps.effortFormatter.formatEffortLabel(ownLevel.current)}`
          : undefined,
      sections: levelSections,
    });
  }

  return {
    visible: pills.length > 0,
    containerTestId,
    disabled,
    pills,
  };
}

/**
 * Coordinates pure state transitions with external favorites persistence and cross-instance sync.
 * Keeps side effects (storage writes) outside the reducer.
 */
export class ComposerSettingPillsController {
  private state: ComposerSettingPillsState;
  private readonly store: ModelFavoritesStore;
  private readonly listeners = new Set<(state: ComposerSettingPillsState) => void>();
  private unsubscribeStore: (() => void) | null = null;

  constructor(store: ModelFavoritesStore) {
    this.store = store;
    this.state = createInitialComposerSettingPillsState(store.readModelFavorites());
    if (store.subscribe !== undefined) {
      this.unsubscribeStore = store.subscribe((next) => {
        this.dispatch({ type: "SYNC_FAVORITES", favorites: next });
      });
    }
  }

  getState(): ComposerSettingPillsState {
    return this.state;
  }

  subscribe(listener: (state: ComposerSettingPillsState) => void): () => void {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  }

  setModelOpen(open: boolean): void {
    this.dispatch({ type: "SET_MODEL_OPEN", open });
  }

  toggleFavorite(key: string): void {
    const nextState = composerSettingPillsReducer(this.state, {
      type: "TOGGLE_FAVORITE",
      key,
    });
    this.state = nextState;
    this.store.writeModelFavorites(nextState.favorites);
    this.emit();
  }

  selectModel(
    model: ComposerModelConfig,
    harnessId: string,
    modelId: string,
  ): void {
    const close = (): void => {
      this.setModelOpen(false);
    };
    model.onSelect(harnessId, modelId, close);
  }

  dispose(): void {
    if (this.unsubscribeStore !== null) {
      this.unsubscribeStore();
      this.unsubscribeStore = null;
    }
    this.listeners.clear();
  }

  private dispatch(action: ComposerSettingPillsAction): void {
    const next = composerSettingPillsReducer(this.state, action);
    if (next !== this.state) {
      this.state = next;
      this.emit();
    }
  }

  private emit(): void {
    for (const listener of this.listeners) {
      try {
        listener(this.state);
      } catch {
        // Isolate listener failures.
      }
    }
  }
}
