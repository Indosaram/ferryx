import { useEffect, useMemo, useRef, useState } from "react";
import { Modal, StyleSheet, Text, useWindowDimensions, View } from "react-native";

import { Button } from "../../ui/Button";
import { EmptyState } from "../../ui/EmptyState";
import { ErrorNote } from "../../ui/ErrorNote";
import { Loading } from "../../ui/Loading";
import { Row, RowGroup } from "../../ui/Row";
import { Sheet } from "../../ui/Sheet";
import { Status } from "../../ui/Status";
import { Touch } from "../../ui/Touch";
import {
  type ComposerAccessMode,
  type ComposerOptionSection,
  type ComposerSettingPillsProps,
  type ComposerSettingPillsStrings,
  DEFAULT_SURFACE_COLORS,
  LARGE_TEXT_SCALE,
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

/**
 * Native Composer Setting Pills (Access -> Model -> Tune) with sheet pickers.
 * Fixes contract defects: no storage writes inside React state updaters, safe lookup
 * for unknown access modes, consistent `modelId` non-empty check, and i18n-ready strings.
 */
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
  colors = DEFAULT_SURFACE_COLORS,
}: ComposerSettingPillsProps) {
  const { fontScale } = useWindowDimensions();
  const isLargeText = fontScale >= LARGE_TEXT_SCALE;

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

  useEffect(() => {
    if (controlledFavorites !== undefined || !favoritesStore) return;
    let mounted = true;
    const load = async () => {
      try {
        const stored = await favoritesStore.read();
        if (mounted) setLocalFavorites(stored);
      } catch {
        // Leave favorites empty if storage read fails.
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
    }
    // Persist outside React state updater so Strict Mode never double-writes.
    if (favoritesStore) {
      void Promise.resolve(favoritesStore.write(next)).catch(() => undefined);
    }
    onFavoritesChange?.(next);
  };

  // CHECK: Contract noted a truthiness vs `null` mismatch when `model.modelId === ""`.
  // Treating non-empty string consistently for both `hasSelectedModel` and `ownLevel`.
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

      <View style={[styles.pillsRow, isLargeText && styles.pillsStacked]}>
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
            <Text style={[styles.pillText, { color: colors.text }]}>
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
              numberOfLines={isLargeText ? undefined : 1}
              style={[styles.pillText, styles.shrinkText, { color: hasSelectedModel ? colors.text : colors.textSecondary }]}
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
            <Text style={[styles.pillText, { color: colors.text }]}>
              {tuneValueText ?? copy.tunePillLabel}
            </Text>
          </Touch>
        ) : null}
      </View>

      <Modal visible={activeSheet !== null} animationType="slide" transparent={false} onRequestClose={closeSheet}>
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
                onSelect: (harnessId, modelId, close) => model.onSelect(harnessId, modelId, close),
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
  wrapper: { gap: 8 },
  offlineRow: { paddingHorizontal: 16 },
  pillsRow: { flexDirection: "row", flexWrap: "wrap", alignItems: "center", gap: 8, paddingHorizontal: 16 },
  pillsStacked: { flexDirection: "column", alignItems: "stretch" },
  pill: {
    minHeight: 44,
    paddingHorizontal: 14,
    paddingVertical: 10,
    borderRadius: 22,
    borderWidth: StyleSheet.hairlineWidth,
    flexDirection: "row",
    alignItems: "center",
    gap: 6,
  },
  pillFullWidth: { width: "100%", justifyContent: "flex-start" },
  pillText: { fontSize: 15, fontWeight: "500" },
  shrinkText: { flexShrink: 1 },
  disabled: { opacity: 0.45 },
  fallbackModelBody: { gap: 16, paddingBottom: 16 },
  fallbackClose: { paddingHorizontal: 16 },
});
