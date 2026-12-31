import { Check, Palette } from "lucide-react";
import { useEffect, useState } from "react";
import { T3ThemeStoreSection } from "../../components/settings/T3ThemeStoreSection";
import { ThemeImportDialog } from "../../components/settings/ThemeImportDialog";
import { ErrorNote } from "../../components/ui/ErrorNote";
import { tr } from "../../mail/app/i18n/language";
import { cycleAppearanceTheme, openAppearanceSurface } from "../../lib/appearanceCommands";
import {
  appearanceModeOf,
  clearThemeDraftPreview,
  DEFAULT_APPEARANCE_CONTRAST,
  MAX_APPEARANCE_CONTRAST,
  MIN_APPEARANCE_CONTRAST,
  useAppearanceSettings,
  usePublishedEnvironmentThemes,
  type AppearanceMode,
  type AppearanceSettingsState,
} from "../../lib/appearanceSettings";
import { cn } from "../../lib/cn";
import type { ThemeDocumentV1 } from "../../lib/themeDocument";
import { CURATED_THEMES } from "../../lib/themePalettes";
import { MobileSheet } from "../chat/MobileSheet";

const CONTROL = "min-h-11 w-full rounded-lg border border-chat-border bg-chat-surface px-3 text-base text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring";
const MODES: AppearanceMode[] = ["dark", "light", "system"];

export function RemoteAppearanceButton({ open, onOpen }: { open: boolean; onOpen: () => void }) {
  return (
    <button
      type="button"
      aria-label="Appearance"
      title="Appearance"
      aria-haspopup="dialog"
      aria-expanded={open}
      onClick={() => openAppearanceSurface(onOpen)}
      className="flex size-11 shrink-0 items-center justify-center rounded-lg text-chat-foreground-secondary hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
    >
      <Palette aria-hidden="true" className="size-4" />
    </button>
  );
}

/** One installed theme; the check slot is always there so choosing never moves a label. */
function ThemeButton({ label, selected, onSelect }: { label: string; selected: boolean; onSelect: () => void }) {
  return (
    <button
      type="button"
      aria-pressed={selected}
      onClick={onSelect}
      className={cn(CONTROL, "flex items-center justify-between gap-2 text-left hover:bg-chat-surface-hover", selected && "bg-chat-surface-raised font-medium")}
    >
      <span className="min-w-0 truncate">{label}</span>
      <Check aria-hidden="true" className={cn("size-4 shrink-0", !selected && "invisible")} />
    </button>
  );
}

function AppearanceControls({ importOpen, setImportOpen }: { importOpen: boolean; setImportOpen: (open: boolean) => void }) {
  const { settings, invalidThemes, updateSettings, resetSettings } = useAppearanceSettings();
  const publishedThemes = usePublishedEnvironmentThemes();

  const existingIds = new Set(settings.customThemes.map((theme) => theme.id));

  useEffect(() => () => clearThemeDraftPreview(), []);

  function selectDefaultTheme() {
    clearThemeDraftPreview();
    updateSettings({
      activeCustomThemeId: null,
      themeHalves: undefined,
      ...(settings.theme === "dark" ? { theme: "charcoal" } : {}),
    });
  }

  function selectTheme(id: string) {
    clearThemeDraftPreview();
    updateSettings({ activeCustomThemeId: id, themeHalves: undefined });
  }

  function installThemes(docs: ThemeDocumentV1[]): boolean {
    clearThemeDraftPreview();
    const last = docs[docs.length - 1];
    const persisted = updateSettings({
      customThemes: [...settings.customThemes.filter((theme) => !docs.some((doc) => doc.id === theme.id)), ...docs],
      ...(last ? { activeCustomThemeId: last.id, themeHalves: undefined } : {}),
    }) as AppearanceSettingsState | undefined;
    if (last && persisted && !persisted.customThemes.some((theme) => theme.id === last.id)) {
      return false;
    }
    return true;
  }

  const appearanceMode = appearanceModeOf(settings.theme);
  const appearanceContrast = settings.appearanceContrast ?? DEFAULT_APPEARANCE_CONTRAST;

  return (
    <div className="space-y-4 px-2 pb-3 [&_button]:min-h-11 [&_input]:min-h-11 [&_textarea]:min-h-11">
      {/* The shared import dialog is portalled outside this sheet. Scope its touch
          sizing to the lifetime of this remote import, leaving desktop unchanged. */}
      {importOpen ? <style>{`[data-slot="dialog-popup"] button, [data-slot="dialog-popup"] input:not([type="file"]), [data-slot="dialog-popup"] textarea { min-height: 44px; } [data-slot="dialog-popup"] button { min-width: 44px; }`}</style> : null}
      <label className="block space-y-1 text-sm text-chat-foreground">
        <span>Theme</span>
        <select
          aria-label="Theme"
          className={CONTROL}
          value={appearanceMode}
          onChange={(event) => {
            clearThemeDraftPreview();
            const nextMode = event.target.value as AppearanceMode;
            const nextTheme =
              nextMode === "dark" && settings.activeCustomThemeId === null && settings.theme === "charcoal"
                ? "charcoal"
                : nextMode;
            updateSettings({ theme: nextTheme, themeHalves: undefined });
          }}
        >
          {MODES.map((mode) => (
            <option key={mode} value={mode}>
              {mode === "system" ? "System (Follow OS)" : mode === "light" ? "Light" : "Dark"}
            </option>
          ))}
        </select>
      </label>

      <label className="block space-y-1 text-sm text-chat-foreground">
        <span className="flex items-center justify-between">
          <span>Contrast</span>
          <span className="font-mono text-xs text-chat-foreground-secondary">{appearanceContrast}%</span>
        </span>
        <input
          type="range"
          aria-label="Contrast"
          min={MIN_APPEARANCE_CONTRAST}
          max={MAX_APPEARANCE_CONTRAST}
          step={5}
          value={appearanceContrast}
          onChange={(event) => updateSettings({ appearanceContrast: Number(event.target.value) })}
          className="min-h-11 w-full accent-primary"
        />
      </label>
      <button type="button" className={CONTROL} onClick={() => cycleAppearanceTheme(settings, updateSettings)}>Cycle theme</button>
      <button type="button" className={CONTROL} onClick={() => { clearThemeDraftPreview(); resetSettings(); }}>Reset to default theme</button>

      <section aria-label="Curated T3 Code themes" className="space-y-1.5">
        <h3 className="text-sm text-chat-foreground">T3 Code themes</h3>
        <div className="grid grid-cols-2 gap-2">
          <ThemeButton
            label="Default"
            selected={settings.activeCustomThemeId === null && !settings.themeHalves}
            onSelect={selectDefaultTheme}
          />
          {CURATED_THEMES.map((theme) => (
            <ThemeButton key={theme.id} label={theme.label} selected={settings.activeCustomThemeId === theme.id} onSelect={() => selectTheme(theme.id)} />
          ))}
        </div>
      </section>

      {settings.customThemes.length > 0 ? (
        <section aria-label="Installed themes" className="space-y-2">
          <h3 className="text-sm text-chat-foreground">Installed themes</h3>
          {settings.customThemes.map((theme) => <ThemeButton key={theme.id} label={theme.name} selected={settings.activeCustomThemeId === theme.id} onSelect={() => selectTheme(theme.id)} />)}
        </section>
      ) : null}

      {publishedThemes.length > 0 ? (
        <section aria-label="Environment themes" className="space-y-2">
          <h3 className="text-sm text-chat-foreground">Environment themes</h3>
          {publishedThemes.map(({ doc }) => <ThemeButton key={doc.id} label={doc.name} selected={settings.activeCustomThemeId === doc.id} onSelect={() => selectTheme(doc.id)} />)}
        </section>
      ) : null}

      <T3ThemeStoreSection
        activeThemeId={settings.activeCustomThemeId}
        installedIds={existingIds}
        onInstallThemes={installThemes}
        onSelectTheme={selectTheme}
      />
      <button type="button" className={CONTROL} aria-haspopup="dialog" onClick={() => setImportOpen(true)}>Import T3 / VS Code</button>
      <ThemeImportDialog open={importOpen} onOpenChange={setImportOpen} installedThemes={settings.customThemes} onImport={(doc) => { installThemes([doc]); }} />

      {settings.legacyCssDropped ? (
        <div role="status" className="space-y-2 text-sm text-chat-foreground">
          <p>Legacy custom CSS was dropped during migration. Import a T3 Code or VS Code theme instead.</p>
          <button type="button" className={CONTROL} onClick={() => updateSettings({ legacyCssDropped: false })}>Dismiss legacy CSS notice</button>
        </div>
      ) : null}
      {invalidThemes.map((row, index) => (
        <ErrorNote
          key={index}
          error={{
            text: tr(
              "Saved appearance could not be loaded. The built-in theme remains available.",
              "저장된 화면 설정을 불러오지 못했습니다. 기본 테마는 계속 사용할 수 있습니다.",
            ),
            detail: row.errors.map((error) => `${error.path}: ${error.message}`).join("\n") || null,
          }}
          className="rounded-lg border border-chat-border p-3 text-sm text-chat-foreground"
        />
      ))}
    </div>
  );
}

export function RemoteAppearanceSheet({ open, onOpenChange }: { open: boolean; onOpenChange: (open: boolean) => void }) {
  const [importOpen, setImportOpen] = useState(false);
  return (
    <MobileSheet open={open} onOpenChange={(next) => {
      // The portalled import dialog is on top: back and Escape close it first.
      if (importOpen) setImportOpen(false);
      else onOpenChange(next);
    }} title="Appearance" ariaLabel="Appearance" testId="remote-appearance-sheet">
      {open ? <AppearanceControls importOpen={importOpen} setImportOpen={setImportOpen} /> : null}
    </MobileSheet>
  );
}
