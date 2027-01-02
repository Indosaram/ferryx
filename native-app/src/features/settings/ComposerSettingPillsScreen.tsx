import { useEffect, useMemo, useRef, useState } from "react";
import { Modal, StyleSheet, useWindowDimensions, View } from "react-native";

import { Button } from "../../ui/Button";
import { EmptyState } from "../../ui/EmptyState";
import { ErrorNote } from "../../ui/ErrorNote";
import { Loading } from "../../ui/Loading";
import { Row, RowGroup } from "../../ui/Row";
import { Sheet } from "../../ui/Sheet";
import { Status } from "../../ui/Status";
import { Text } from "../../ui/Text";
import { useTheme } from "../../ui/theme/ThemeProvider";
import { LARGE_TEXT, space, TOUCH } from "../../ui/tokens";
import { Touch } from "../../ui/Touch";
import type {
  ComposerAccessMode,
  ComposerOptionSection,
  ComposerSettingPillsProps,
  ComposerSettingPillsStrings,
} from "./types";

const DEFAULT_STRINGS: ComposerSettingPillsStrings = {
  accessPillLabel: "Mode and permission",
  permissionSectionLabel: "Permission",
  defaultModelLabel: "Model",
  defaultModelPlaceholder: "Choose a model",
  tunePillLabel: "Session options",
  loadingLabel: "Loading composer settings",
  offlineLabel: "Offline",
  emptyOptionsTitle: "No options available",
  emptyOptionsMessage: "There are no configurable options for this section.",
  retryLabel: "Try again",
  accessChoices: {
    supervised: { label: "Supervised", description: "Ask before commands and file changes." },
    "auto-accept-edits": { label: "Auto-accept edits", description: "Auto-approve edits, ask before other actions." },
    auto: { label: "Auto", description: "Approve routine actions; ask before others." },
    "full-access": { label: "Full access", description: "Allow commands and edits without prompts." },
    plan: { label: "Plan", description: "Plan only; change nothing." },
  },
};

type ActiveSheet = "access" | "model" | "tune" | null;

function isKnownAccessMode(mode: string, choices: ComposerSettingPillsStrings["accessChoices"]): mode is ComposerAccessMode {
  return Object.prototype.hasOwnProperty.call(choices, mode);
}

export function ComposerSettingPillsScreen({
  only,
  disabled = false,
  loading = false,
  offline = false,
  error,
  onRetry,
  access,
  modeSections = [],
  model,
  level,
  tuneSections = [],
  favorites: controlledFavorites,
  favoritesStore,
  onFavoritesChange,
  renderModelPicker,
  renderHarnessLogo,
  strings: stringOverrides,
}: ComposerSettingPillsProps) {
  const { colors } = useTheme();
  const { fontScale } = useWindowDimensions();
  const isLargeText = fontScale >= LARGE_TEXT;

  const copy: ComposerSettingPillsStrings = useMemo(
    () => ({
      ...DEFAULT_STRINGS,
      ...stringOverrides,
      accessChoices: {
        ...DEFAULT_STRINGS.accessChoices,
        ...stringOverrides?.accessChoices,
      },
    }),
    [stringOverrides],
  );

  const [activeSheet, setActiveSheet] = useState<ActiveSheet>(null);
  const [localFavorites, setLocalFavorites] = useState<readonly string[]>([]);
  const favoritesRef = useRef<readonly string[]>(controlledFavorites ?? localFavorites);
  favoritesRef.current = controlledFavorites ?? localFavorites;
  const favoritesLoadedRef = useRef<boolean>(controlledFavorites !== undefined || !favoritesStore);
  const pendingFavoriteTogglesRef = useRef<string[]>([]);
  const onFavoritesChangeRef = useRef(onFavoritesChange);
  onFavoritesChangeRef.current = onFavoritesChange;

  useEffect(() => {
    if (controlledFavorites !== undefined || !favoritesStore) {
      favoritesLoadedRef.current = true;
      pendingFavoriteTogglesRef.current = [];
      return;
    }
    let mounted = true;
    favoritesLoadedRef.current = false;
    pendingFavoriteTogglesRef.current = [];
    const applyLoaded = (base: readonly string[]) => {
      let merged: readonly string[] = base;
      const pending = pendingFavoriteTogglesRef.current;
      for (const key of pending) {
        merged = merged.includes(key) ? merged.filter((entry) => entry !== key) : [...merged, key];
      }
      pendingFavoriteTogglesRef.current = [];
      favoritesLoadedRef.current = true;
      favoritesRef.current = merged;
      setLocalFavorites(merged);
      if (pending.length > 0) {
        void Promise.resolve(favoritesStore.write(merged)).catch(() => undefined);
        onFavoritesChangeRef.current?.(merged);
      }
    };
    const load = async () => {
      try {
        const stored = await favoritesStore.read();
        if (mounted) applyLoaded(stored);
      } catch {
        if (mounted) applyLoaded([]);
      }
    };
    void load();
    return () => {
      mounted = false;
    };
  }, [controlledFavorites, favoritesStore]);

  const effectiveFavorites = controlledFavorites ?? localFavorites;

  const toggleFavorite = (key: string) => {
    const current = favoritesRef.current;
    const next = current.includes(key) ? current.filter((entry) => entry !== key) : [...current, key];
    favoritesRef.current = next;
    if (controlledFavorites === undefined) {
      setLocalFavorites(next);
      if (favoritesStore && !favoritesLoadedRef.current) {
        pendingFavoriteTogglesRef.current.push(key);
        return;
      }
    }
    if (favoritesStore) {
      void Promise.resolve(favoritesStore.write(next)).catch(() => undefined);
    }
    onFavoritesChange?.(next);
  };

  const hasSelectedModel = model?.modelId != null && model.modelId !== "";
  const ownLevel = hasSelectedModel ? undefined : level;

  const accessSections: readonly ComposerOptionSection[] = useMemo(() => {
    const sections: ComposerOptionSection[] = [];
    if (access) {
      const options = access.modes
        .filter((mode) => isKnownAccessMode(mode, copy.accessChoices))
        .map((mode) => ({
          value: mode,
          label: copy.accessChoices[mode].label,
          description: copy.accessChoices[mode].description,
        }));
      sections.push({
        testId: "composer-permission-control",
        label: copy.permissionSectionLabel,
        current: access.current,
        options,
        onSelect: (mode) => {
          if (isKnownAccessMode(mode, copy.accessChoices)) {
            access.onChange(mode);
          }
        },
      });
    }
    return [...sections, ...modeSections];
  }, [access, copy.accessChoices, copy.permissionSectionLabel, modeSections]);

  const levelSections: readonly ComposerOptionSection[] = useMemo(() => {
    const sections: ComposerOptionSection[] = [];
    if (ownLevel) {
      const format = ownLevel.formatLevel ?? ((val: string) => val);
      sections.push({
        testId: ownLevel.testId,
        label: ownLevel.label,
        current: ownLevel.current,
        options: ownLevel.levels.map((lv) => ({ value: lv, label: format(lv) })),
        onSelect: ownLevel.onChange,
      });
    }
    return [...sections, ...tuneSections];
  }, [ownLevel, tuneSections]);

  const showsAccess = only !== "model" && accessSections.length > 0;
  const showsModel = only !== "access" && model !== undefined;
  const showsTune = only !== "access" && levelSections.length > 0;
  const isSheetAvailable =
    (activeSheet === "access" && showsAccess) ||
    (activeSheet === "model" && showsModel && model !== undefined) ||
    (activeSheet === "tune" && showsTune);

  useEffect(() => {
    if (activeSheet !== null && !isSheetAvailable) {
      setActiveSheet(null);
    }
  }, [activeSheet, isSheetAvailable]);

  if (loading) {
    return (
      <View testID={only === "access" ? "composer-access-options" : "composer-session-options"}>
        <Loading label={copy.loadingLabel} inline />
      </View>
    );
  }

  if (error) {
    return (
      <View testID={only === "access" ? "composer-access-options" : "composer-session-options"}>
        <ErrorNote message={error} action={onRetry ? { label: copy.retryLabel, onPress: onRetry } : undefined} />
      </View>
    );
  }

  if (!showsModel && !showsAccess && !showsTune) {
    return null;
  }

  const accessValueLabel =
    access && isKnownAccessMode(access.current, copy.accessChoices) ? copy.accessChoices[access.current].label : undefined;

  const modelPillLabel = model?.label ?? copy.defaultModelLabel;
  const modelPillValue = hasSelectedModel
    ? (model?.valueLabel ?? model?.modelId ?? undefined)
    : (model?.placeholder ?? copy.defaultModelPlaceholder);

  const tuneValueText = ownLevel
    ? `${ownLevel.label} ${(ownLevel.formatLevel ?? ((val: string) => val))(ownLevel.current)}`
    : undefined;

  const closeSheet = () => setActiveSheet(null);

  return (
    <View
      testID={only === "access" ? "composer-access-options" : "composer-session-options"}
      style={styles.wrapper}
    >
      {offline ? (
        <View style={styles.offlineRow}>
          <Status kind="offline" label={copy.offlineLabel} />
        </View>
      ) : null}

      <View testID="composer-pills-row" style={[styles.pillsRow, isLargeText && styles.pillsStacked]}>
        {showsAccess ? (
          <Touch
            testID="composer-mode-pill"
            accessibilityRole="button"
            accessibilityLabel={accessValueLabel ? `${copy.accessPillLabel}: ${accessValueLabel}` : copy.accessPillLabel}
            accessibilityState={{ disabled, expanded: activeSheet === "access" }}
            disabled={disabled}
            feedback="dim"
            onPress={() => setActiveSheet("access")}
            style={[
              styles.pill,
              isLargeText && styles.pillFullWidth,
              { backgroundColor: colors.surface, borderColor: colors.border },
              disabled && styles.disabled,
            ]}
          >
            <Text variant="secondary" color="text" style={styles.pillText}>
              {accessValueLabel ?? copy.accessPillLabel}
            </Text>
          </Touch>
        ) : null}

        {showsModel && model ? (
          <Touch
            testID="composer-model-pill"
            accessibilityRole="button"
            accessibilityLabel={`${modelPillLabel}: ${modelPillValue ?? ""}`}
            accessibilityState={{ disabled, expanded: activeSheet === "model" }}
            disabled={disabled}
            feedback="dim"
            onPress={() => setActiveSheet("model")}
            style={[
              styles.pill,
              isLargeText && styles.pillFullWidth,
              { backgroundColor: colors.surface, borderColor: colors.border },
              disabled && styles.disabled,
            ]}
          >
            {model.logo !== null && renderHarnessLogo ? renderHarnessLogo(model.logo) : null}
            <Text
              variant="secondary"
              color={hasSelectedModel ? "text" : "textSecondary"}
              numberOfLines={isLargeText ? undefined : 1}
              style={[styles.pillText, styles.shrinkText]}
            >
              {modelPillValue}
            </Text>
          </Touch>
        ) : null}

        {showsTune ? (
          <Touch
            testID="composer-tune-pill"
            accessibilityRole="button"
            accessibilityLabel={tuneValueText ? `${copy.tunePillLabel}: ${tuneValueText}` : copy.tunePillLabel}
            accessibilityState={{ disabled, expanded: activeSheet === "tune" }}
            disabled={disabled}
            feedback="dim"
            onPress={() => setActiveSheet("tune")}
            style={[
              styles.pill,
              isLargeText && styles.pillFullWidth,
              { backgroundColor: colors.surface, borderColor: colors.border },
              disabled && styles.disabled,
            ]}
          >
            <Text variant="secondary" color="text" style={styles.pillText}>
              {tuneValueText ?? copy.tunePillLabel}
            </Text>
          </Touch>
        ) : null}
      </View>

      <Modal
        testID="composer-sheet-modal"
        visible={isSheetAvailable}
        animationType="slide"
        transparent={false}
        onRequestClose={closeSheet}
      >
        <View style={[styles.modalSurface, { backgroundColor: colors.surface }]}>
          {activeSheet === "access" ? (
            <Sheet title={copy.accessPillLabel} onClose={closeSheet}>
              <OptionSectionsList
                sections={accessSections}
                emptyTitle={copy.emptyOptionsTitle}
                emptyMessage={copy.emptyOptionsMessage}
                onDidSelect={closeSheet}
              />
            </Sheet>
          ) : null}

          {activeSheet === "model" && model ? (
            <Sheet title={modelPillLabel} onClose={closeSheet}>
              {renderModelPicker ? (
                renderModelPicker({
                  modelId: model.modelId,
                  effort: model.effort,
                  onEffortChange: model.onEffortChange,
                  favorites: effectiveFavorites,
                  onToggleFavorite: toggleFavorite,
                  notice: model.notice,
                  mobile: true,
                  onSelect: (harnessId, modelId, close) =>
                    model.onSelect(harnessId, modelId, () => {
                      close();
                      closeSheet();
                    }),
                })
              ) : (
                <View style={styles.fallbackModelBody}>
                  <EmptyState title={modelPillValue ?? copy.defaultModelPlaceholder} message={model.notice} />
                  <View style={styles.fallbackClose}>
                    <Button label={copy.defaultModelLabel} onPress={closeSheet} wide />
                  </View>
                </View>
              )}
            </Sheet>
          ) : null}

          {activeSheet === "tune" ? (
            <Sheet title={copy.tunePillLabel} onClose={closeSheet}>
              <OptionSectionsList
                sections={levelSections}
                emptyTitle={copy.emptyOptionsTitle}
                emptyMessage={copy.emptyOptionsMessage}
                onDidSelect={closeSheet}
              />
            </Sheet>
          ) : null}
        </View>
      </Modal>
    </View>
  );
}

function OptionSectionsList({
  sections,
  emptyTitle,
  emptyMessage,
  onDidSelect,
}: {
  readonly sections: readonly ComposerOptionSection[];
  readonly emptyTitle: string;
  readonly emptyMessage: string;
  readonly onDidSelect: () => void;
}) {
  const hasAnyOptions = sections.some((section) => section.options.length > 0);
  if (!hasAnyOptions) {
    return <EmptyState title={emptyTitle} message={emptyMessage} />;
  }
  return (
    <>
      {sections.map((section) => (
        <View key={section.testId} testID={section.testId}>
          <RowGroup title={section.label}>
            {section.options.map((option) => (
              <Row
                key={option.value}
                title={option.label}
                detail={option.description}
                selected={section.current === option.value}
                disabled={option.disabled}
                onPress={() => {
                  section.onSelect(option.value);
                  onDidSelect();
                }}
              />
            ))}
          </RowGroup>
        </View>
      ))}
    </>
  );
}

const styles = StyleSheet.create({
  wrapper: { gap: space.s },
  offlineRow: { paddingHorizontal: space.l },
  pillsRow: { flexDirection: "row", flexWrap: "wrap", alignItems: "center", gap: space.s, paddingHorizontal: space.l },
  pillsStacked: { flexDirection: "column", alignItems: "stretch" },
  pill: {
    minHeight: TOUCH,
    paddingHorizontal: space.m + 2,
    paddingVertical: space.s + 2,
    borderRadius: TOUCH / 2,
    borderWidth: StyleSheet.hairlineWidth,
    flexDirection: "row",
    alignItems: "center",
    gap: space.xs + 2,
  },
  pillFullWidth: { width: "100%", justifyContent: "flex-start" },
  pillText: { fontWeight: "500" },
  shrinkText: { flexShrink: 1 },
  disabled: { opacity: 0.45 },
  modalSurface: { flex: 1 },
  fallbackModelBody: { gap: space.l, paddingBottom: space.l },
  fallbackClose: { paddingHorizontal: space.l },
});
