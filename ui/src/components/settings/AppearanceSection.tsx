import { useEffect, useMemo, useState } from "react";
import { Copy, FileUp, Image as ImageIcon, Palette, Pencil, Plus, RotateCcw, Sparkles } from "lucide-react";

import {
  appearanceModeOf,
  clearThemeDraftPreview,
  DEFAULT_APPEARANCE_CONTRAST,
  DEFAULT_GLASS_OPACITY,
  MAX_APPEARANCE_CONTRAST,
  MAX_GLASS_OPACITY,
  MIN_APPEARANCE_CONTRAST,
  MIN_GLASS_OPACITY,
  useAppearanceSettings,
  usePublishedEnvironmentThemes,
  useResolvedTheme,
  type AppearanceSettingsState,
  type InvalidAppearanceTheme,
} from "../../lib/appearanceSettings";
import {
  parseThemeDocument,
  type ThemeDocumentV1,
  type ThemeValidationError,
} from "../../lib/themeDocument";
import { supportsThemeCss } from "../../lib/themeCss";
import {
  CURATED_THEMES,
  getStandardThemeColors,
  resolveDocumentRoles,
  serializeToT3ThemeFile,
  type ThemeAppearance,
} from "../../lib/themePalettes";
import {
  deleteThemeBackground,
  hasCachedThemeBackground,
  loadThemeBackgroundRecord,
  useThemeBackgroundStoreVersion,
} from "../../lib/themeBackgroundStore";
import { getPlatformAccent, isTauriRuntime, saveSupervisorTranscriptFile, type PlatformAccent } from "../../lib/tauri";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectValue,
} from "../ui/select";
import { Switch } from "../ui/switch";
import {
  FieldSelectTrigger,
  MicroButton,
  SettingRow,
  SettingsGroup,
  SettingsHeading,
} from "./primitives";
import { AppearanceChatPreview } from "./AppearanceChatPreview";
import { ThemeEditorPanel } from "./ThemeEditorPanel";
import { ThemeImportDialog } from "./ThemeImportDialog";
import { ThemePreviewCircles } from "./ThemePreviewCircles";
import { T3ThemeStoreSection } from "./T3ThemeStoreSection";

export function AppearanceSection() {
  const { settings, invalidThemes, updateSettings, resetSettings } = useAppearanceSettings();
  const resolvedTheme = useResolvedTheme(settings.theme);
  const tauriRuntime = isTauriRuntime();
  const [systemAccent, setSystemAccent] = useState<PlatformAccent | null>(null);

  useEffect(() => {
    if (!settings.syncSystemAccent || !tauriRuntime) {
      setSystemAccent(null);
      return;
    }
    let cancelled = false;
    void Promise.resolve(getPlatformAccent()).then(
      (accent) => {
        if (!cancelled) setSystemAccent(accent);
      },
      () => {
        if (!cancelled) setSystemAccent({ hex: null, source: "none" });
      },
    );
    return () => {
      cancelled = true;
    };
  }, [settings.syncSystemAccent, tauriRuntime]);

  const accentDescription = !tauriRuntime
    ? "Available in the Ferryx desktop app to match your OS accent color."
    : settings.syncSystemAccent && systemAccent?.hex
      ? "Matches your OS accent color with WCAG-checked foreground contrast."
      : settings.syncSystemAccent && systemAccent && !systemAccent.hex
        ? "No OS accent color was detected; using the active theme accent."
        : "Override the active theme accent with your operating system accent color.";
  const appearanceMode = appearanceModeOf(settings.theme);
  const glassOpacity = settings.glassOpacity ?? DEFAULT_GLASS_OPACITY;
  const appearanceContrast = settings.appearanceContrast ?? DEFAULT_APPEARANCE_CONTRAST;

  return (
    <section aria-labelledby="settings-appearance-heading">
      <SettingsHeading
        icon={<Palette />}
        title="Appearance"
        description="Choose T3Code themes and their light and dark appearances."
      />
      <h2 id="settings-appearance-heading" className="sr-only">
        Appearance
      </h2>
      <SettingsGroup
        title="Theme"
        action={
          <MicroButton
            type="button"
            variant="outline"
            onClick={() => { clearThemeDraftPreview(); resetSettings(); }}
            className="no-drag shrink-0 gap-1.5 text-muted-foreground hover:text-foreground"
          >
            <RotateCcw className="size-3" />
            Reset to defaults
          </MicroButton>
        }
      >
        <SettingRow
          label="Theme mode"
          description={
            appearanceMode === "system"
              ? `Follows your OS appearance, terminal included. Currently ${resolvedTheme === "light" ? "Light" : "Dark"}.`
              : "Switch between Light, Dark, or System appearance for the active theme."
          }
        >
          <Select
            value={appearanceMode}
            onValueChange={(val) => {
              clearThemeDraftPreview();
              const nextMode = val as "system" | "light" | "dark";
              const nextTheme =
                nextMode === "dark" && settings.activeCustomThemeId === null && settings.theme === "charcoal"
                  ? "charcoal"
                  : nextMode;
              updateSettings({
                theme: nextTheme,
                themeHalves: undefined,
              });
            }}
          >
            <FieldSelectTrigger
              id="appearance-theme-mode"
              aria-label="Theme mode"
            >
              <SelectValue placeholder="Theme mode" />
            </FieldSelectTrigger>
            <SelectContent>
              <SelectItem value="dark">Dark</SelectItem>
              <SelectItem value="light">Light</SelectItem>
              <SelectItem value="system">System (follow OS)</SelectItem>
            </SelectContent>
          </Select>
        </SettingRow>
        <SettingRow
          label="Sync OS accent color"
          description={accentDescription}
        >
          <div className="flex items-center gap-2.5">
            {settings.syncSystemAccent && systemAccent?.hex ? (
              <span
                role="status"
                className="inline-flex items-center gap-1.5 rounded-md border border-border bg-card px-2 py-0.5 text-[11px] text-muted-foreground"
              >
                <span
                  aria-hidden="true"
                  className="size-3 shrink-0 rounded-full border border-border"
                  style={{ backgroundColor: systemAccent.hex }}
                />
                <span>{systemAccent.hex}</span>
                <span>·</span>
                <span>{systemAccent.source}</span>
              </span>
            ) : null}
            <Switch
              id="appearance-sync-system-accent"
              aria-label="Sync OS accent color"
              checked={settings.syncSystemAccent === true}
              disabled={!tauriRuntime}
              onCheckedChange={(checked) => updateSettings({ syncSystemAccent: checked })}
            />
          </div>
        </SettingRow>
        <SettingRow
          label="Glass opacity"
          description="Controls translucency for frosted glass themes and wallpaper backdrops."
        >
          <div className="flex items-center gap-2">
            <input
              type="range"
              aria-label="Glass opacity"
              min={MIN_GLASS_OPACITY}
              max={MAX_GLASS_OPACITY}
              step={1}
              value={glassOpacity}
              onChange={(event) => updateSettings({ glassOpacity: Number(event.target.value) })}
              className="h-2 w-28 accent-primary"
            />
            <span className="w-10 text-right font-mono text-[12px] text-muted-foreground">
              {glassOpacity}%
            </span>
            {glassOpacity !== DEFAULT_GLASS_OPACITY ? (
              <MicroButton
                type="button"
                variant="ghost"
                aria-label="Reset glass opacity"
                onClick={() => updateSettings({ glassOpacity: DEFAULT_GLASS_OPACITY })}
              >
                <RotateCcw className="size-3" aria-hidden="true" />
              </MicroButton>
            ) : null}
          </div>
        </SettingRow>
        <SettingRow
          label="Contrast"
          description="Adjust interface color and border contrast for T3Code themes."
        >
          <div className="flex items-center gap-2">
            <input
              type="range"
              aria-label="Contrast"
              min={MIN_APPEARANCE_CONTRAST}
              max={MAX_APPEARANCE_CONTRAST}
              step={5}
              value={appearanceContrast}
              onChange={(event) => updateSettings({ appearanceContrast: Number(event.target.value) })}
              className="h-2 w-28 accent-primary"
            />
            <span className="w-10 text-right font-mono text-[12px] text-muted-foreground">
              {appearanceContrast}%
            </span>
            {appearanceContrast !== DEFAULT_APPEARANCE_CONTRAST ? (
              <MicroButton
                type="button"
                variant="ghost"
                aria-label="Reset contrast"
                onClick={() => updateSettings({ appearanceContrast: DEFAULT_APPEARANCE_CONTRAST })}
              >
                <RotateCcw className="size-3" aria-hidden="true" />
              </MicroButton>
            ) : null}
          </div>
        </SettingRow>
      </SettingsGroup>
      <p className="my-3 text-sm text-muted-foreground">
        Recover with Reset to defaults, Cmd+Option+A, or <code>ferryx-cli theme clear</code>.
      </p>
      {settings.legacyCssDropped ? (
        <div role="status" className="my-3 rounded-md border border-border bg-card p-3 text-sm text-status-warning">
          Old chat-scoped customCss was saved in <code>ferryx.settings.appearance.legacyBackup</code> and was not applied app-wide.
          <MicroButton type="button" variant="outline" onClick={() => updateSettings({ legacyCssDropped: false })}>Dismiss</MicroButton>
        </div>
      ) : null}
      {!supportsThemeCss() ? (
        <p role="status" className="my-3 rounded-md border border-border bg-card p-3 text-sm text-status-warning">
          This WebView lacks constructable stylesheets. Theme CSS failed closed and was not applied; theme colors remain available.
        </p>
      ) : null}
      <AppearanceChatPreview />
      <ThemeLibrary
        settings={settings}
        invalidThemes={invalidThemes}
        updateSettings={updateSettings}
        resolvedTheme={resolvedTheme}
      />
    </section>
  );
}

const controlClass = "min-h-11 rounded-md border border-border bg-background px-3 text-sm";

export type ThemeLibraryProps = {
  settings: AppearanceSettingsState;
  invalidThemes: InvalidAppearanceTheme[];
  updateSettings: (patch: Partial<AppearanceSettingsState>) => unknown;
  resolvedTheme: "dark" | "light";
};

function FieldErrors({ errors }: { errors: ThemeValidationError[] }) {
  return errors.length ? (
    <ul role="alert" className="space-y-1 text-sm text-destructive">
      {errors.map((error, index) => (
        <li key={`${error.path}-${index}`}>
          {error.path}: {error.message}
        </li>
      ))}
    </ul>
  ) : null;
}

async function downloadText(fileName: string, text: string, type: string) {
  if (isTauriRuntime()) return saveSupervisorTranscriptFile(fileName, text);
  const url = URL.createObjectURL(new Blob([text], { type }));
  const link = document.createElement("a");
  link.href = url;
  link.download = fileName;
  document.body.appendChild(link);
  try {
    link.click();
  } finally {
    link.remove();
    window.setTimeout(() => URL.revokeObjectURL(url), 0);
  }
}

export function ThemeLibrary({
  settings,
  invalidThemes,
  updateSettings,
  resolvedTheme,
}: ThemeLibraryProps) {
  const publishedThemes = usePublishedEnvironmentThemes();
  useThemeBackgroundStoreVersion();
  const [errors, setErrors] = useState<ThemeValidationError[]>([]);
  const [status, setStatus] = useState("");
  const [renameId, setRenameId] = useState<string | null>(null);
  const [name, setName] = useState("");
  const [editorTarget, setEditorTarget] = useState<ThemeDocumentV1 | null | undefined>(undefined);
  const [importDialogOpen, setImportDialogOpen] = useState(false);
  const existingIds = useMemo(
    () => new Set(settings.customThemes.map((t) => t.id)),
    [settings.customThemes],
  );
  const defaultLightColors = useMemo(() => getStandardThemeColors("light"), []);
  const defaultDarkColors = useMemo(
    () => ({ ...getStandardThemeColors("dark"), canvas: "#23262d", sidebar: "#23262d" }),
    [],
  );

  function saveAndActivateDocument(doc: ThemeDocumentV1) {
    clearThemeDraftPreview();
    updateSettings({
      customThemes: [...settings.customThemes.filter((theme) => theme.id !== doc.id), doc],
      activeCustomThemeId: doc.id,
      themeHalves: undefined,
    });
    setErrors([]);
    setStatus(`Activated ${doc.name}.`);
  }

  function installDocuments(docs: ThemeDocumentV1[]): boolean {
    clearThemeDraftPreview();
    const byId = new Map(settings.customThemes.map((theme) => [theme.id, theme]));
    for (const doc of docs) byId.set(doc.id, doc);
    const first = docs[0];
    const persisted = updateSettings({
      customThemes: Array.from(byId.values()),
      ...(first ? { activeCustomThemeId: first.id, themeHalves: undefined } : {}),
    }) as AppearanceSettingsState | undefined;
    if (first && persisted && !persisted.customThemes.some((theme) => theme.id === first.id)) {
      setErrors([{ path: "id", message: `Could not install ${first.name}.` }]);
      return false;
    }
    setErrors([]);
    if (first) setStatus(`Installed and activated ${first.name}.`);
    return true;
  }

  function selectDefaultTheme() {
    clearThemeDraftPreview();
    updateSettings({
      activeCustomThemeId: null,
      themeHalves: undefined,
      ...(settings.theme === "dark" ? { theme: "charcoal" } : {}),
    });
    setErrors([]);
    setStatus("Activated Default theme.");
  }

  function selectThemeHalf(themeId: string, appearance: ThemeAppearance) {
    clearThemeDraftPreview();
    const nextHalves = {
      ...(settings.themeHalves ?? {}),
      [appearance]: themeId,
    };
    const isBuiltIn = themeId === "charcoal" || themeId === "dark" || themeId === "light";
    updateSettings({
      theme: "system",
      ...(isBuiltIn ? { activeCustomThemeId: null } : { activeCustomThemeId: themeId }),
      themeHalves: nextHalves,
    });
    setStatus(`Assigned ${themeId} to ${appearance} mode.`);
  }

  async function copyThemeJson(theme: ThemeDocumentV1) {
    try {
      await navigator.clipboard.writeText(serializeToT3ThemeFile(theme));
      setStatus(`Copied ${theme.name} JSON.`);
    } catch (error) {
      setErrors([{ path: "clipboard", message: `Could not copy JSON: ${String(error)}` }]);
    }
  }

  async function exportWallpaper(theme: ThemeDocumentV1) {
    try {
      const record = await loadThemeBackgroundRecord(theme.id);
      if (!record) {
        setErrors([{ path: "wallpaper", message: "No saved wallpaper found for this theme." }]);
        return;
      }
      const url = URL.createObjectURL(record.blob);
      const link = document.createElement("a");
      link.href = url;
      link.download = record.fileName;
      document.body.appendChild(link);
      try {
        link.click();
      } finally {
        link.remove();
        window.setTimeout(() => URL.revokeObjectURL(url), 0);
      }
      setStatus(`Exported ${record.fileName}.`);
    } catch (error) {
      setErrors([{ path: "export", message: `Could not export wallpaper: ${String(error)}` }]);
    }
  }

  async function exportText(fileName: string, text: string, type: string) {
    try {
      await downloadText(fileName, text, type);
      setStatus(`Exported ${fileName}.`);
    } catch (error) {
      setErrors([{ path: "export", message: `Could not export: ${String(error)}` }]);
    }
  }

  function renameTheme(theme: ThemeDocumentV1) {
    if (!name.trim() || name.trim().length > 48) {
      setErrors([{ path: "name", message: "Theme names must contain 1 to 48 characters." }]);
      return;
    }
    const parsed = parseThemeDocument({ ...theme, name: name.trim() });
    if (!parsed.ok) {
      setErrors(parsed.errors);
      return;
    }
    updateSettings({
      customThemes: settings.customThemes.map((row) => (row.id === theme.id ? parsed.doc : row)),
    });
    setRenameId(null);
    setErrors([]);
  }

  function duplicateTheme(source: ThemeDocumentV1) {
    const copy: ThemeDocumentV1 = {
      ...source,
      id: `${source.id.slice(0, 36)}-copy-${crypto.randomUUID().slice(0, 6)}`,
      name: `${source.name.slice(0, 43)} Copy`,
    };
    setEditorTarget(copy);
  }

  return (
    <SettingsGroup
      title="Themes"
      description="Choose, create, import, and manage T3Code themes."
      action={
        <div className="flex flex-wrap items-center gap-1.5">
          <MicroButton
            type="button"
            variant="outline"
            onClick={() => setImportDialogOpen(true)}
            className="gap-1"
          >
            <FileUp className="size-3" aria-hidden="true" />
            Import T3 / VS Code
          </MicroButton>
          <MicroButton
            type="button"
            onClick={() => setEditorTarget(null)}
            className="gap-1"
          >
            <Plus className="size-3" aria-hidden="true" />
            Create theme
          </MicroButton>
        </div>
      }
    >
      <div className="space-y-4">
        {editorTarget !== undefined ? (
          <ThemeEditorPanel
            initialTheme={editorTarget}
            defaultAppearance={resolvedTheme === "light" ? "light" : "dark"}
            existingIds={existingIds}
            onSave={(doc) => {
              saveAndActivateDocument(doc);
              setEditorTarget(undefined);
            }}
            onCancel={() => setEditorTarget(undefined)}
          />
        ) : null}

        <div className="space-y-2">
          <p className="text-[12.5px] font-medium text-foreground">Curated T3 Code themes</p>
          <p className="text-[12px] text-muted-foreground">
            Click a theme to activate it, or click its light/dark circle to assign independent light and dark themes.
          </p>
          <div className="grid gap-2 sm:grid-cols-2 lg:grid-cols-3">
            {(() => {
              const isDefaultSelected = settings.activeCustomThemeId === null && !settings.themeHalves;
              const selectedLight = settings.themeHalves?.light === "light" || (isDefaultSelected && resolvedTheme === "light");
              const selectedDark =
                settings.themeHalves?.dark === "charcoal" ||
                settings.themeHalves?.dark === "dark" ||
                (isDefaultSelected && resolvedTheme !== "light");
              return (
                <div
                  className={`flex items-center justify-between gap-2 rounded-lg border px-3 py-2.5 transition-colors ${
                    isDefaultSelected ? "border-primary bg-accent/30" : "border-border bg-background/70"
                  }`}
                >
                  <button
                    type="button"
                    aria-pressed={isDefaultSelected}
                    onClick={selectDefaultTheme}
                    className="min-w-0 flex-1 text-left focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                  >
                    <span className="block truncate text-[12.5px] font-medium text-foreground">
                      Default
                    </span>
                    <span className="block text-[12px] text-muted-foreground">
                      Light &amp; Dark
                    </span>
                  </button>
                  <ThemePreviewCircles
                    label="Default"
                    lightColors={defaultLightColors}
                    darkColors={defaultDarkColors}
                    selectedLight={selectedLight}
                    selectedDark={selectedDark}
                    onSelectAppearance={(mode) => selectThemeHalf(mode === "light" ? "light" : "charcoal", mode)}
                    size="sm"
                  />
                </div>
              );
            })()}
            {CURATED_THEMES.map((curated) => {
              const isSelected = settings.activeCustomThemeId === curated.id;
              const selectedLight = settings.themeHalves?.light === curated.id || (isSelected && resolvedTheme === "light");
              const selectedDark = settings.themeHalves?.dark === curated.id || (isSelected && resolvedTheme !== "light");
              return (
                <div
                  key={curated.id}
                  className={`flex items-center justify-between gap-2 rounded-lg border px-3 py-2.5 transition-colors ${
                    isSelected ? "border-primary bg-accent/30" : "border-border bg-background/70"
                  }`}
                >
                  <button
                    type="button"
                    aria-pressed={isSelected}
                    onClick={() => {
                      clearThemeDraftPreview();
                      updateSettings({
                        activeCustomThemeId: curated.id,
                        themeHalves: undefined,
                      });
                    }}
                    className="min-w-0 flex-1 text-left focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                  >
                    <span className="block truncate text-[12.5px] font-medium text-foreground">
                      {curated.label}
                    </span>
                    <span className="block text-[12px] text-muted-foreground">
                      Light &amp; Dark
                    </span>
                  </button>
                  <ThemePreviewCircles
                    label={curated.label}
                    lightColors={curated.appearance === "light" ? curated.colors : curated.variants?.light}
                    darkColors={curated.appearance === "dark" ? curated.colors : curated.variants?.dark}
                    selectedLight={selectedLight}
                    selectedDark={selectedDark}
                    onSelectAppearance={(mode) => selectThemeHalf(curated.id, mode)}
                    size="sm"
                  />
                </div>
              );
            })}
          </div>
        </div>

        {publishedThemes.length > 0 ? (
          <div className="space-y-2">
            <p className="flex items-center gap-1.5 text-[12.5px] font-medium text-foreground">
              <Sparkles className="size-3.5 text-primary" aria-hidden="true" />
              Environment themes
            </p>
            <ul className="space-y-2">
              {publishedThemes.map(({ doc, hasBackground }) => {
                const isSelected = settings.activeCustomThemeId === doc.id;
                return (
                  <li
                    key={doc.id}
                    className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-border bg-background/70 px-3 py-2"
                  >
                    <div className="flex items-center gap-2.5">
                      <ThemePreviewCircles
                        label={doc.name}
                        lightColors={
                          doc.appearance === "light" || doc.variants?.light
                            ? resolveDocumentRoles(doc, "light")
                            : undefined
                        }
                        darkColors={
                          doc.appearance === "dark" || doc.variants?.dark
                            ? resolveDocumentRoles(doc, "dark")
                            : undefined
                        }
                        size="sm"
                      />
                      <div>
                        <p className="text-[12.5px] font-medium text-foreground">{doc.name}</p>
                        <p className="text-[12px] text-muted-foreground">
                          Published · {doc.appearance}
                          {doc.css ? " · CSS" : ""}
                          {hasBackground ? " · Wallpaper" : ""}
                        </p>
                      </div>
                    </div>
                    <div className="flex items-center gap-1.5">
                      <MicroButton
                        type="button"
                        variant={isSelected ? "default" : "outline"}
                        aria-pressed={isSelected}
                        onClick={() => { clearThemeDraftPreview(); updateSettings({ activeCustomThemeId: doc.id, themeHalves: undefined }); }}
                      >
                        Use {doc.name}
                      </MicroButton>
                      <MicroButton
                        type="button"
                        variant="ghost"
                        aria-label={`Duplicate ${doc.name}`}
                        onClick={() => duplicateTheme(doc)}
                        className="gap-1"
                      >
                        <Copy className="size-3" aria-hidden="true" />
                        Duplicate
                      </MicroButton>
                    </div>
                  </li>
                );
              })}
            </ul>
          </div>
        ) : null}

        <p className="text-[12.5px] font-medium text-foreground">Installed themes</p>
        <ul aria-label="Installed themes" className="space-y-2">
          {settings.customThemes.map((theme) => (
            <li
              key={theme.id}
              className="flex flex-wrap items-center gap-2 rounded-lg border border-border bg-background/60 p-2"
            >
              <ThemePreviewCircles
                label={theme.name}
                lightColors={
                  theme.appearance === "light" || theme.variants?.light
                    ? resolveDocumentRoles(theme, "light")
                    : undefined
                }
                darkColors={
                  theme.appearance === "dark" || theme.variants?.dark
                    ? resolveDocumentRoles(theme, "dark")
                    : undefined
                }
                selectedLight={settings.themeHalves?.light === theme.id}
                selectedDark={settings.themeHalves?.dark === theme.id}
                onSelectAppearance={(mode) => selectThemeHalf(theme.id, mode)}
                size="sm"
              />
              <button
                type="button"
                className={controlClass}
                aria-pressed={settings.activeCustomThemeId === theme.id}
                onClick={() => { clearThemeDraftPreview(); updateSettings({ activeCustomThemeId: theme.id, themeHalves: undefined }); }}
              >
                Use {theme.name}
              </button>
              <button
                type="button"
                className={`${controlClass} inline-flex items-center gap-1.5`}
                aria-label={`Edit ${theme.name}`}
                onClick={() => setEditorTarget(theme)}
              >
                <Pencil className="size-3.5" aria-hidden="true" />
                Edit
              </button>
              <button
                type="button"
                className={controlClass}
                aria-label={`Duplicate ${theme.name}`}
                onClick={() => duplicateTheme(theme)}
              >
                Duplicate
              </button>
              <button type="button" className={controlClass} onClick={() => void exportText(`${theme.id}.t3-theme.json`, serializeToT3ThemeFile(theme), "application/json")}>
                Export as T3 Code JSON
              </button>
              <button
                type="button"
                className={`${controlClass} inline-flex items-center gap-1.5`}
                aria-label={`Copy ${theme.name} JSON`}
                onClick={() => void copyThemeJson(theme)}
              >
                <Copy className="size-3.5" aria-hidden="true" />
                Copy JSON
              </button>
              {hasCachedThemeBackground(theme.id) ? (
                <button
                  type="button"
                  className={`${controlClass} inline-flex items-center gap-1.5`}
                  aria-label={`Export ${theme.name} wallpaper`}
                  onClick={() => void exportWallpaper(theme)}
                >
                  <ImageIcon className="size-3.5" aria-hidden="true" />
                  Export wallpaper
                </button>
              ) : null}
              {renameId === theme.id ? (
                <>
                  <input
                    className={controlClass}
                    aria-label={`Name for ${theme.name}`}
                    value={name}
                    onChange={(event) => setName(event.target.value)}
                  />
                  <button type="button" className={controlClass} onClick={() => renameTheme(theme)}>
                    Save name
                  </button>
                  <button type="button" className={controlClass} onClick={() => setRenameId(null)}>
                    Cancel rename
                  </button>
                </>
              ) : (
                <button
                  type="button"
                  className={controlClass}
                  aria-label={`Rename ${theme.name}`}
                  onClick={() => {
                    setRenameId(theme.id);
                    setName(theme.name);
                  }}
                >
                  Rename
                </button>
              )}
              <button
                type="button"
                className={controlClass}
                aria-label={`Delete ${theme.name}`}
                onClick={() => {
                  clearThemeDraftPreview();
                  void deleteThemeBackground(theme.id);
                  updateSettings({
                    themeHalves: {
                      ...(settings.themeHalves?.light && settings.themeHalves.light !== theme.id ? { light: settings.themeHalves.light } : {}),
                      ...(settings.themeHalves?.dark && settings.themeHalves.dark !== theme.id ? { dark: settings.themeHalves.dark } : {}),
                    },
                    customThemes: settings.customThemes.filter((row) => row.id !== theme.id),
                    ...(settings.activeCustomThemeId === theme.id ? { activeCustomThemeId: null } : {}),
                  });
                  if (renameId === theme.id) setRenameId(null);
                }}
              >
                Delete
              </button>
            </li>
          ))}

          {invalidThemes.map((row, index) => (
            <li key={index} className="rounded-md border border-destructive p-3">
              <p>Stored theme {index + 1} could not be loaded. Original data retained.</p>
              <FieldErrors errors={row.errors} />
              <details>
                <summary>Original theme data</summary>
                <pre className="selectable whitespace-pre-wrap break-all">
                  {JSON.stringify(row.raw, null, 2)}
                </pre>
              </details>
            </li>
          ))}
        </ul>

        <T3ThemeStoreSection
          activeThemeId={settings.activeCustomThemeId}
          installedIds={existingIds}
          onInstallThemes={installDocuments}
          onSelectTheme={(id) => {
            clearThemeDraftPreview();
            updateSettings({ activeCustomThemeId: id, themeHalves: undefined });
          }}
        />

        <FieldErrors errors={errors} />
        <p role="status" className="my-2 text-sm">
          {status}
        </p>


      </div>

      <ThemeImportDialog
        open={importDialogOpen}
        onOpenChange={setImportDialogOpen}
        existingIds={existingIds}
        onImport={(doc) => saveAndActivateDocument(doc)}
      />
    </SettingsGroup>
  );
}

export { AppearanceSection as AppearanceSettings };
export default AppearanceSection;
