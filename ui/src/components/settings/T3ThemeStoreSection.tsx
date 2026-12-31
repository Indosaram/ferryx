import { useEffect, useState } from "react";
import { Check, Download, Image as ImageIcon, Loader2, Search } from "lucide-react";

import {
  filterT3StoreThemes,
  getT3StoreThemeStatus,
  installT3StoreThemeBackground,
  loadT3StoreCatalog,
  type T3StoreError,
  type T3StoreTheme,
} from "../../lib/t3ThemeStore";
import type { ThemeDocumentV1 } from "../../lib/themeDocument";
import { clearThemeDraftPreview, setThemeDraftPreview } from "../../lib/appearanceSettings";
import { resolveDocumentRoles } from "../../lib/themePalettes";
import { errorDetail, plainError, type PlainError } from "../../lib/userFacingError";
import { tr } from "../../mail/app/i18n/language";
import { ThemePreviewCircles } from "./ThemePreviewCircles";
import { Button } from "../ui/button";
import { ErrorNote } from "../ui/ErrorNote";
import { Input } from "../ui/input";

function describeStoreLoadError(err: T3StoreError): PlainError {
  const detail = errorDetail(err);
  switch (err.code) {
    case "network":
      return {
        text: tr(
          "Could not reach the t3code theme store. Check your connection and try again.",
          "t3code 테마 스토어에 연결하지 못했습니다. 연결을 확인하고 다시 시도하세요.",
        ),
        detail,
      };
    case "http":
      return {
        text: tr(
          "Couldn't load the t3code theme store right now. Try again in a moment.",
          "지금은 t3code 테마 스토어를 불러오지 못했습니다. 잠시 후 다시 시도하세요.",
        ),
        detail,
      };
    case "empty":
      return {
        text: tr(
          "No themes could be loaded from the t3code theme store.",
          "t3code 테마 스토어에서 불러올 수 있는 테마가 없습니다.",
        ),
        detail,
      };
  }
}

export type T3ThemeStoreSectionProps = {
  activeThemeId?: string | null;
  installedIds?: ReadonlySet<string> | ReadonlyArray<string>;
  onInstallThemes: (docs: ThemeDocumentV1[]) => boolean | void;
  onSelectTheme?: (themeId: string) => void;
};

export function T3ThemeStoreSection({
  onInstallThemes,
  onSelectTheme,
  activeThemeId,
  installedIds = [],
}: T3ThemeStoreSectionProps) {
  const statusSettings = {
    activeCustomThemeId: activeThemeId ?? null,
    customThemes: [...installedIds].map((id) => ({ id })),
  };
  useEffect(() => () => clearThemeDraftPreview(), []);
  const [query, setQuery] = useState("");
  const [appearanceFilter, setAppearanceFilter] = useState<"all" | "dark" | "light">("all");
  const [themes, setThemes] = useState<T3StoreTheme[]>([]);
  const [loading, setLoading] = useState(false);
  const [loaded, setLoaded] = useState(false);
  const [installingId, setInstallingId] = useState<string | null>(null);
  const [message, setMessage] = useState<string | null>(null);
  const [error, setError] = useState<PlainError | string | null>(null);

  async function handleLoad() {
    setLoading(true);
    setError(null);
    setMessage(null);
    try {
      const result = await loadT3StoreCatalog();
      if (!result.ok) {
        setError(describeStoreLoadError(result.error));
        return;
      }
      setThemes(result.themes);
      setLoaded(true);
      if (result.skipped > 0) {
        setMessage(`Loaded ${result.themes.length} themes; ${result.skipped} could not be imported.`);
      }
    } catch (err) {
      setError(plainError(err, tr("Couldn't load the t3code theme store.", "t3code 테마 스토어를 불러오지 못했습니다.")));
    } finally {
      setLoading(false);
    }
  }

  function handleInstall(theme: T3StoreTheme) {
    setError(null);
    const confirmed = onInstallThemes([theme.doc]);
    if (confirmed === false) {
      setError(tr(`Could not install ${theme.name}.`, `${theme.name} 테마를 설치하지 못했습니다.`));
      return;
    }
    setMessage(`Installed ${theme.name}.`);
    if (theme.backgroundUrl) {
      setInstallingId(theme.id);
      void installT3StoreThemeBackground(theme).then((bgResult) => {
        setInstallingId((current) => (current === theme.id ? null : current));
        if (!bgResult.ok) {
          setError({
            text: tr(
              `Installed ${theme.name}, but its wallpaper couldn't be saved.`,
              `${theme.name} 테마를 설치했지만 배경 이미지를 저장하지 못했습니다.`,
            ),
            detail: errorDetail(bgResult),
          });
        }
      });
    }
  }

  const visible = filterT3StoreThemes(themes, query, appearanceFilter);

  return (
    <div className="space-y-2.5 rounded-lg border border-border bg-background/60 p-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div>
          <p className="text-[13px] font-medium text-foreground">t3code theme store</p>
          <p className="text-[13px] text-muted-foreground">
            Community T3Code themes from t3themes.com.
          </p>
        </div>
        {loaded ? (
          <div className="flex items-center gap-1" role="group" aria-label="Filter store themes by appearance">
            {(["all", "dark", "light"] as const).map((mode) => (
              <Button
                key={mode}
                type="button"
                variant={appearanceFilter === mode ? "default" : "outline"}
                size="sm"
                aria-pressed={appearanceFilter === mode}
                onClick={() => setAppearanceFilter(mode)}
                className="h-7 px-2 text-[13px] capitalize"
              >
                {mode}
              </Button>
            ))}
          </div>
        ) : null}
      </div>
      <div className="flex gap-2">
        <Input
          aria-label="Filter t3code themes"
          value={query}
          onChange={(event) => setQuery(event.target.value)}
          disabled={!loaded}
          placeholder={loaded ? "Filter by name, author or description..." : "Load the store first"}
          className="h-8 text-[13px]"
        />
        <Button
          type="button"
          variant="outline"
          size="sm"
          disabled={loading}
          onClick={() => void handleLoad()}
          className="h-8 shrink-0 gap-1.5 px-3 text-[13px]"
        >
          {loading ? <Loader2 className="size-3 animate-spin" aria-hidden="true" /> : <Search className="size-3" aria-hidden="true" />}
          {loaded ? "Reload" : "Browse"}
        </Button>
      </div>

      {error ? (
        <ErrorNote error={error} className="text-[13px]" />
      ) : null}
      {message ? (
        <p role="status" className="text-[13px] text-muted-foreground">
          {message}
        </p>
      ) : null}

      {loaded && visible.length === 0 ? (
        <p className="text-[13px] text-muted-foreground">No store theme matches that filter.</p>
      ) : null}

      {visible.length > 0 ? (
        <ul className="max-h-80 divide-y divide-border overflow-y-auto rounded-md border border-border bg-panel">
          {visible.map((theme) => {
            const status = getT3StoreThemeStatus(theme.id, statusSettings);
            const isInstallingBg = installingId === theme.id;
            return (
              <li
                key={theme.id}
                className="flex items-center justify-between gap-3 px-3 py-2"
                onMouseEnter={() => setThemeDraftPreview(theme.doc, theme.base, theme.backgroundUrl)}
                onMouseLeave={() => clearThemeDraftPreview()}
                onFocus={() => setThemeDraftPreview(theme.doc, theme.base, theme.backgroundUrl)}
                onBlur={(event) => {
                  if (!event.currentTarget.contains(event.relatedTarget)) clearThemeDraftPreview();
                }}
              >
                <div className="flex min-w-0 flex-1 items-center gap-2.5">
                  <ThemePreviewCircles
                    label={theme.name}
                    size="sm"
                    lightColors={theme.base === "light" || theme.doc.variants?.light ? resolveDocumentRoles(theme.doc, "light") : undefined}
                    darkColors={theme.base === "dark" || theme.doc.variants?.dark ? resolveDocumentRoles(theme.doc, "dark") : undefined}
                    onSelectAppearance={(appearance) => setThemeDraftPreview(theme.doc, appearance, theme.backgroundUrl)}
                  />
                  <div className="min-w-0 flex-1">
                    <div className="flex items-center gap-1.5">
                      <p className="truncate text-[13px] font-medium text-foreground">{theme.name}</p>
                      {status === "active" ? <span className="shrink-0 text-[13px] text-primary">Active</span> : null}
                      {status === "installed" ? <span className="shrink-0 text-[13px] text-muted-foreground">Installed</span> : null}
                      {theme.backgroundUrl ? (
                        <span className="inline-flex shrink-0 items-center gap-0.5 text-[13px] text-muted-foreground" title="Includes wallpaper">
                          <ImageIcon className="size-3" aria-hidden="true" />
                        </span>
                      ) : null}
                    </div>
                    <p className="truncate text-[13px] text-muted-foreground">
                      {theme.author ?? "Unknown author"} · {theme.base}
                      {theme.doc.css ? " · CSS" : ""}
                      {theme.description ? ` · ${theme.description}` : ""}
                    </p>
                  </div>
                </div>
                {status === "active" ? (
                  <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    disabled={isInstallingBg}
                    onClick={() => handleInstall(theme)}
                    className="h-7 shrink-0 gap-1 px-2.5 text-[13px]"
                  >
                    {isInstallingBg ? <Loader2 className="size-3 animate-spin" aria-hidden="true" /> : <Check className="size-3" aria-hidden="true" />}
                    Applied
                  </Button>
                ) : status === "installed" && onSelectTheme ? (
                  <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    onClick={() => {
                      clearThemeDraftPreview();
                      onSelectTheme(theme.id);
                    }}
                    className="h-7 shrink-0 gap-1 px-2.5 text-[13px]"
                  >
                    Use
                  </Button>
                ) : (
                  <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    disabled={isInstallingBg}
                    onClick={() => handleInstall(theme)}
                    className="h-7 shrink-0 gap-1 px-2.5 text-[13px]"
                  >
                    {isInstallingBg ? <Loader2 className="size-3 animate-spin" aria-hidden="true" /> : <Download className="size-3" aria-hidden="true" />}
                    Install
                  </Button>
                )}
              </li>
            );
          })}
        </ul>
      ) : null}
    </div>
  );
}
