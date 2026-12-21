import { Check, Palette } from "lucide-react";
import { useEffect, useState } from "react";
import { T3ThemeStoreSection } from "../../components/settings/T3ThemeStoreSection";
import { ThemeImportDialog } from "../../components/settings/ThemeImportDialog";
import { cycleAppearanceTheme, openAppearanceSurface } from "../../lib/appearanceCommands";
import {
  clearThemeDraftPreview,
  useAppearanceSettings,
  usePublishedEnvironmentThemes,
  type AppearanceTheme,
} from "../../lib/appearanceSettings";
import { cn } from "../../lib/cn";
import type { ThemeDocumentV1 } from "../../lib/themeDocument";
import { CURATED_THEMES } from "../../lib/themePalettes";
import { MobileSheet } from "../chat/MobileSheet";
import { useOverlayHistory } from "../home/usePhoneNavigation";

const CONTROL = "min-h-11 w-full rounded-lg border border-chat-border bg-chat-surface px-3 text-base text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring";
const THEMES: AppearanceTheme[] = ["charcoal", "dark", "light", "system"];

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

function AppearanceControls({ importOpen, setImportOpen, compact = false }: { importOpen: boolean; setImportOpen: (open: boolean) => void; compact?: boolean }) {
  const { settings, invalidThemes, updateSettings, resetSettings } = useAppearanceSettings();
  const publishedThemes = usePublishedEnvironmentThemes();

  const existingIds = new Set(settings.customThemes.map((theme) => theme.id));

  useEffect(() => () => clearThemeDraftPreview(), []);

  function selectTheme(id: string) {
    clearThemeDraftPreview();
    updateSettings({ activeCustomThemeId: id, themeHalves: undefined });
  }

  function installThemes(docs: ThemeDocumentV1[]) {
    clearThemeDraftPreview();
    updateSettings({
      customThemes: [...settings.customThemes.filter((theme) => !docs.some((doc) => doc.id === theme.id)), ...docs],
      activeCustomThemeId: docs[docs.length - 1].id,
      themeHalves: undefined,
    });
  }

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
          value={settings.theme}
          onChange={(event) => {
            clearThemeDraftPreview();
            updateSettings({ theme: event.target.value as AppearanceTheme, activeCustomThemeId: null, themeHalves: undefined });
          }}
        >
          {THEMES.map((theme) => <option key={theme} value={theme}>{theme === "system" ? "System (Follow OS)" : theme === "light" ? "Light" : theme === "charcoal" ? "Charcoal" : "Dark"}</option>)}
        </select>
      </label>

      {compact ? null : (
        <>
          <button type="button" className={CONTROL} onClick={() => cycleAppearanceTheme(settings, updateSettings)}>Cycle theme</button>
          <button type="button" className={CONTROL} onClick={() => { clearThemeDraftPreview(); resetSettings(); }}>Reset to default theme</button>
        </>
      )}

      <section aria-label="Curated T3 Code themes" className="space-y-1.5">
        <h3 className="text-sm text-chat-foreground">T3 Code themes</h3>
        <div className="grid grid-cols-2 gap-2">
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

      {compact ? null : (
        <>
          <T3ThemeStoreSection activeThemeId={settings.activeCustomThemeId} installedIds={existingIds} onInstallThemes={installThemes} />
          <button type="button" className={CONTROL} aria-haspopup="dialog" onClick={() => setImportOpen(true)}>Import T3 / VS Code</button>
          <ThemeImportDialog open={importOpen} onOpenChange={setImportOpen} existingIds={existingIds} onImport={(doc) => installThemes([doc])} />
        </>
      )}

      {settings.legacyCssDropped ? (
        <div role="status" className="space-y-2 text-sm text-chat-foreground">
          <p>Legacy custom CSS was dropped during migration. Import a T3 Code or VS Code theme instead.</p>
          <button type="button" className={CONTROL} onClick={() => updateSettings({ legacyCssDropped: false })}>Dismiss legacy CSS notice</button>
        </div>
      ) : null}
      {invalidThemes.map((row, index) => (
        <div key={index} role="alert" className="rounded-lg border border-chat-border p-3 text-sm text-chat-foreground">
          <p>Saved appearance could not be loaded. The built-in theme remains available.</p>
          <ul>{row.errors.map((error, errorIndex) => <li key={errorIndex}>{error.path}: {error.message}</li>)}</ul>
        </div>
      ))}
    </div>
  );
}

export function RemoteAppearanceSheet({ open, onOpenChange, compact = false }: { open: boolean; onOpenChange: (open: boolean) => void; compact?: boolean }) {
  const [importOpen, setImportOpen] = useState(false);
  useOverlayHistory(open && !importOpen, () => onOpenChange(false));
  return (
    <MobileSheet open={open} onOpenChange={(next) => {
      // The portalled import dialog owns Escape while it is open.
      if (!importOpen) onOpenChange(next);
    }} title="Appearance" ariaLabel="Appearance" testId="remote-appearance-sheet">
      {open ? <AppearanceControls importOpen={importOpen} setImportOpen={setImportOpen} compact={compact} /> : null}
    </MobileSheet>
  );
}
