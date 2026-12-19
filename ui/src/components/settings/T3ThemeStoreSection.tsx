import { useEffect, useState } from "react";
import { Download, Loader2, Search } from "lucide-react";

import {
  filterT3StoreThemes,
  getT3StoreThemeStatus,
  loadT3StoreCatalog,
  type T3StoreTheme,
} from "../../lib/t3ThemeStore";
import type { ThemeDocumentV1 } from "../../lib/themeDocument";
import { clearThemeDraftPreview, setThemeDraftPreview } from "../../lib/appearanceSettings";
import { resolveDocumentRoles } from "../../lib/themePalettes";
import { ThemePreviewCircles } from "./ThemePreviewCircles";
import { Button } from "../ui/button";
import { Input } from "../ui/input";

export type T3ThemeStoreSectionProps = {
  activeThemeId?: string | null;
  installedIds?: ReadonlySet<string> | ReadonlyArray<string>;
  onInstallThemes: (docs: ThemeDocumentV1[]) => void;
};

export function T3ThemeStoreSection({ onInstallThemes, activeThemeId, installedIds = [] }: T3ThemeStoreSectionProps) {
  const statusSettings = {
    activeCustomThemeId: activeThemeId ?? null,
    customThemes: [...installedIds].map((id) => ({ id })),
  };
  useEffect(() => () => clearThemeDraftPreview(), []);
  const [query, setQuery] = useState("");
  const [themes, setThemes] = useState<T3StoreTheme[]>([]);
  const [loading, setLoading] = useState(false);
  const [loaded, setLoaded] = useState(false);
  const [message, setMessage] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  async function handleLoad() {
    setLoading(true);
    setError(null);
    setMessage(null);
    try {
      const result = await loadT3StoreCatalog();
      if (!result.ok) {
        setError(result.error.message);
        return;
      }
      setThemes(result.themes);
      setLoaded(true);
      if (result.skipped > 0) {
        setMessage(`Loaded ${result.themes.length} themes; ${result.skipped} could not be imported.`);
      }
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setLoading(false);
    }
  }

  function handleInstall(theme: T3StoreTheme) {
    onInstallThemes([theme.doc]);
    setMessage(`Installed ${theme.name}.`);
  }

  const visible = filterT3StoreThemes(themes, query);

  return (
    <div className="space-y-2.5 rounded-lg border border-border bg-background/60 p-3">
      <div>
        <p className="text-[12.5px] font-medium text-foreground">t3code theme store</p>
        <p className="text-[11.5px] text-muted-foreground">
          Community T3Code themes from t3themes.com.
        </p>
      </div>
      <div className="flex gap-2">
        <Input
          aria-label="Filter t3code themes"
          value={query}
          onChange={(event) => setQuery(event.target.value)}
          disabled={!loaded}
          placeholder={loaded ? "Filter by name, author or description..." : "Load the store first"}
          className="h-8 text-[12.5px]"
        />
        <Button
          type="button"
          variant="outline"
          size="sm"
          disabled={loading}
          onClick={() => void handleLoad()}
          className="h-8 shrink-0 gap-1.5 px-3 text-[11.5px]"
        >
          {loading ? <Loader2 className="size-3 animate-spin" aria-hidden="true" /> : <Search className="size-3" aria-hidden="true" />}
          {loaded ? "Reload" : "Browse"}
        </Button>
      </div>

      {error ? (
        <p role="alert" className="text-[11.5px] text-destructive">
          {error}
        </p>
      ) : null}
      {message ? (
        <p role="status" className="text-[11.5px] text-muted-foreground">
          {message}
        </p>
      ) : null}

      {loaded && visible.length === 0 ? (
        <p className="text-[11.5px] text-muted-foreground">No store theme matches that filter.</p>
      ) : null}

      {visible.length > 0 ? (
        <ul className="max-h-80 divide-y divide-border overflow-y-auto rounded-md border border-border bg-panel">
          {visible.map((theme) => {
            const status = getT3StoreThemeStatus(theme.id, statusSettings);
            return (
            <li key={theme.id} className="flex items-center justify-between gap-3 px-3 py-2"
              onMouseEnter={() => setThemeDraftPreview(theme.doc, theme.base)}
              onMouseLeave={() => clearThemeDraftPreview()}
              onFocus={() => setThemeDraftPreview(theme.doc, theme.base)}
              onBlur={(event) => {
                if (!event.currentTarget.contains(event.relatedTarget)) clearThemeDraftPreview();
              }}
            >
              <div className="flex min-w-0 flex-1 items-center gap-2.5">
                <ThemePreviewCircles label={theme.name} size="sm"
                  lightColors={theme.base === "light" || theme.doc.variants?.light ? resolveDocumentRoles(theme.doc, "light") : undefined}
                  darkColors={theme.base === "dark" || theme.doc.variants?.dark ? resolveDocumentRoles(theme.doc, "dark") : undefined}
                  onSelectAppearance={(appearance) => setThemeDraftPreview(theme.doc, appearance)}
                />
                <div className="min-w-0 flex-1">
                  <p className="truncate text-[12.5px] font-medium text-foreground">{theme.name}</p>
                  {status === "active" ? <span className="text-[11.5px] text-primary">Active</span> : null}
                  {status === "installed" ? <span className="text-[11.5px] text-muted-foreground">Installed</span> : null}
                  <p className="truncate text-[11.5px] text-muted-foreground">
                    {theme.author ?? "Unknown author"} · {theme.base}
                    {theme.description ? ` · ${theme.description}` : ""}
                  </p>
                </div>
              </div>
              <Button
                type="button"
                variant="outline"
                size="sm"
                onClick={() => handleInstall(theme)}
                className="h-7 shrink-0 gap-1 px-2.5 text-[11.5px]"
              >
                <Download className="size-3" aria-hidden="true" />
                Install
              </Button>
            </li>
            );
          })}
        </ul>
      ) : null}
    </div>
  );
}
