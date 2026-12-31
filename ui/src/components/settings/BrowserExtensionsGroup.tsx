import { useCallback, useEffect, useMemo, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { AlertCircle, ExternalLink, Loader2, Pin, PinOff, Puzzle, RefreshCw, Settings2, Store, Trash2 } from "lucide-react";

import {
  CHROME_WEB_STORE_URL,
  BROWSER_ENGINE_CHANGED_EVENT,
  BROWSER_EXTENSIONS_CHANGED_EVENT,
  listBrowserExtensions,
  openBrowserExtensionPage,
  openBrowserUrlInNewTab,
  removeBrowserExtension,
  setBrowserExtensionEnabled,
  setBrowserExtensionPinned,
  type BrowserExtensionListing,
  type BrowserExtensionPage,
  type InstalledExtension,
} from "../../lib/browserExtensions";
import {
  DEFAULT_BROWSER_PROFILE,
  PRIVATE_BROWSER_PROFILE,
  supportedBrowserProfiles,
  useBrowserSettings,
} from "../../lib/browserSettings";
import { isStructuredIpcError } from "../../lib/tauri";
import { errorDetail, plainError, type PlainError } from "../../lib/userFacingError";
import { tr } from "../../mail/app/i18n/language";
import { ErrorNote } from "../ui/ErrorNote";
import { IconButton } from "../ui/IconButton";
import { Select, SelectContent, SelectItem, SelectValue } from "../ui/select";
import { Switch } from "../ui/switch";
import { FieldSelectTrigger, MicroButton, SettingRow, SettingsGroup } from "./primitives";

type ExtensionChange = { kind: "enabled"; enabled: boolean } | { kind: "pinned"; pinned: boolean } | { kind: "remove" };

function failureMessage(failure: unknown): PlainError {
  return plainError(failure, tr("Couldn't load extensions.", "확장 프로그램을 불러오지 못했습니다."));
}

function changeLead(kind: ExtensionChange["kind"]): string {
  switch (kind) {
    case "enabled":
      return tr("Couldn't update that extension.", "확장 프로그램 상태를 변경하지 못했습니다.");
    case "pinned":
      return tr("Couldn't update toolbar pinning for that extension.", "확장 프로그램 고정 상태를 변경하지 못했습니다.");
    case "remove":
      return tr("Couldn't remove that extension.", "확장 프로그램을 제거하지 못했습니다.");
  }
}

function changeFailure(failure: unknown, kind: ExtensionChange["kind"]): { error: PlainError; reason: string | null } {
  const reason = isStructuredIpcError(failure) && typeof failure.details?.reason === "string"
    ? failure.details.reason
    : null;
  if (reason === "cancelled") {
    return {
      error: { text: tr("Removal was cancelled.", "제거가 취소되었습니다."), detail: errorDetail(failure) },
      reason,
    };
  }
  if (reason === "engineNotInstalled") {
    return {
      error: {
        text: tr("Install the Chromium engine first to manage extensions.", "확장 프로그램을 관리하려면 먼저 Chromium 엔진을 설치하세요."),
        detail: errorDetail(failure),
      },
      reason,
    };
  }
  return { error: plainError(failure, changeLead(kind)), reason };
}

function focusEngineInstall(): void {
  const root = document.getElementById("browser-engine");
  if (!root) return;
  root.scrollIntoView({ behavior: "smooth", block: "center" });
  root.querySelector<HTMLElement>('[data-testid="browser-engine-action"]')?.focus();
}

function ExtensionRow({
  extension,
  busy,
  error,
  onOpen,
  onChange,
}: {
  extension: InstalledExtension;
  busy: boolean;
  error: { error: PlainError; reason: string | null } | null;
  onOpen: (page: BrowserExtensionPage) => void;
  onChange: (change: ExtensionChange) => void;
}) {
  const [confirmingRemove, setConfirmingRemove] = useState(false);
  const pinned = typeof extension.pinned === "boolean" ? extension.pinned : null;

  return (
    <div
      className="border-b border-border/40 py-3 last:border-0"
      data-testid="browser-extension-row"
      data-extension-id={extension.id}
      data-busy={busy}
      aria-busy={busy}
    >
      <div className="flex items-center justify-between gap-3">
        <div className="flex min-w-0 items-center gap-3">
          <div className="flex size-8 shrink-0 items-center justify-center rounded-md border border-border bg-muted/40">
            {extension.iconDataUrl ? (
              <img src={extension.iconDataUrl} alt="" className="size-5 rounded-sm" />
            ) : (
              <Puzzle className="size-4 text-muted-foreground" aria-hidden="true" />
            )}
          </div>
          <div className="min-w-0">
            <div className="flex min-w-0 items-center gap-2">
              <span className="truncate text-[14px] font-medium text-foreground" title={extension.name}>
                {extension.name}
              </span>
              <span className="shrink-0 text-[13px] text-muted-foreground">{extension.version}</span>
              {busy ? <Loader2 className="size-3 shrink-0 animate-spin text-muted-foreground" aria-hidden="true" /> : null}
            </div>
            {extension.description ? (
              <p className="truncate text-[13px] text-muted-foreground" title={extension.description}>
                {extension.description}
              </p>
            ) : null}
            <div className="mt-0.5 flex items-center gap-2 text-[13px]">
              {extension.optionsUrl ? (
                <button
                  type="button"
                  className="text-muted-foreground underline-offset-2 hover:text-foreground hover:underline"
                  onClick={() => onOpen({ kind: "options", id: extension.id })}
                  data-testid="browser-extension-options"
                >
                  Options
                </button>
              ) : null}
              <button
                type="button"
                className="text-muted-foreground underline-offset-2 hover:text-foreground hover:underline"
                onClick={() => onOpen({ kind: "details", id: extension.id })}
                data-testid="browser-extension-manage"
              >
                Details
              </button>
            </div>
          </div>
        </div>
        <div className="flex shrink-0 items-center gap-1.5">
          {pinned !== null ? (
            <IconButton
              label={pinned ? `Unpin ${extension.name} from the toolbar` : `Pin ${extension.name} to the toolbar`}
              size="sm"
              disabled={busy}
              aria-pressed={pinned}
              onClick={() => onChange({ kind: "pinned", pinned: !pinned })}
              data-testid="browser-extension-pin"
              data-pinned={pinned}
            >
              {pinned ? <PinOff className="size-3.5" aria-hidden="true" /> : <Pin className="size-3.5" aria-hidden="true" />}
            </IconButton>
          ) : null}
          {extension.removable ? (
            <IconButton
              label={`Remove ${extension.name}`}
              size="sm"
              disabled={busy}
              onClick={() => setConfirmingRemove(true)}
              data-testid="browser-extension-remove"
            >
              <Trash2 className="size-3.5" aria-hidden="true" />
            </IconButton>
          ) : null}
          <Switch
            aria-label={`Enable ${extension.name}`}
            checked={extension.enabled}
            disabled={busy}
            onCheckedChange={(enabled) => onChange({ kind: "enabled", enabled })}
            data-testid="browser-extension-enabled"
            data-enabled={extension.enabled}
          />
        </div>
      </div>

      {confirmingRemove ? (
        <div
          className="mt-2 flex flex-wrap items-center justify-between gap-2 rounded-md border border-border bg-muted/40 px-3 py-2"
          data-testid="browser-extension-remove-confirm"
        >
          <p className="min-w-0 text-[13px] text-foreground">
            Remove {extension.name}? Chrome may ask once more to confirm.
          </p>
          <div className="flex items-center gap-2">
            <MicroButton
              type="button"
              variant="destructive"
              onClick={() => {
                setConfirmingRemove(false);
                onChange({ kind: "remove" });
              }}
              data-testid="browser-extension-remove-confirm-yes"
            >
              Remove
            </MicroButton>
            <MicroButton
              type="button"
              variant="outline"
              onClick={() => setConfirmingRemove(false)}
              data-testid="browser-extension-remove-confirm-cancel"
            >
              Cancel
            </MicroButton>
          </div>
        </div>
      ) : null}

      {error ? (
        <div
          className="mt-2"
          data-testid="browser-extension-error"
          data-reason={error.reason ?? undefined}
        >
          <ErrorNote error={error.error} className="text-[13px]" />
        </div>
      ) : null}
    </div>
  );
}

/** Lists the extensions installed in a Chromium profile and enables, disables, pins and removes them through the engine. */
export function BrowserExtensionsGroup() {
  const { settings } = useBrowserSettings();
  const profiles = useMemo(() => {
    const list = supportedBrowserProfiles(settings).filter((profile) => profile.id !== PRIVATE_BROWSER_PROFILE.id);
    const defaultProfile = list.find((profile) => profile.id === DEFAULT_BROWSER_PROFILE.id) ?? DEFAULT_BROWSER_PROFILE;
    return [defaultProfile, ...list.filter((profile) => profile.id !== defaultProfile.id)];
  }, [settings]);
  const [profileId, setProfileId] = useState<string>(DEFAULT_BROWSER_PROFILE.id);
  const activeProfileId = profiles.some((profile) => profile.id === profileId) ? profileId : DEFAULT_BROWSER_PROFILE.id;

  const [listing, setListing] = useState<BrowserExtensionListing | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<PlainError | null>(null);
  const [openError, setOpenError] = useState<PlainError | null>(null);
  const [reloadToken, setReloadToken] = useState(0);
  const [busyIds, setBusyIds] = useState<ReadonlySet<string>>(() => new Set());
  const [rowErrors, setRowErrors] = useState<Record<string, { error: PlainError; reason: string | null }>>({});

  useEffect(() => {
    let cancelled = false;
    setLoading(true);
    setError(null);
    setRowErrors({});
    void listBrowserExtensions(activeProfileId).then(
      (next) => {
        if (cancelled) return;
        setListing(next);
        setLoading(false);
      },
      (failure: unknown) => {
        if (cancelled) return;
        setListing(null);
        setError(failureMessage(failure));
        setLoading(false);
      },
    );
    return () => {
      cancelled = true;
    };
  }, [activeProfileId, reloadToken]);

  useEffect(() => {
    const reload = () => setReloadToken((token) => token + 1);
    window.addEventListener(BROWSER_ENGINE_CHANGED_EVENT, reload);
    return () => window.removeEventListener(BROWSER_ENGINE_CHANGED_EVENT, reload);
  }, []);

  // A change made elsewhere (`ferryx browser extensions remove`, another window) reloads the
  // list of the profile it touched; without it the removed row stays until Settings reopens.
  useEffect(() => {
    let cancelled = false;
    let unlisten: (() => void) | null = null;
    void listen<{ profile: string }>(BROWSER_EXTENSIONS_CHANGED_EVENT, (event) => {
      if (event.payload.profile === activeProfileId) setReloadToken((token) => token + 1);
    }).then(
      (stop) => {
        if (cancelled) stop();
        else unlisten = stop;
      },
      () => undefined,
    );
    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, [activeProfileId]);

  const open = useCallback(
    (page: BrowserExtensionPage) => {
      setOpenError(null);
      void openBrowserExtensionPage(page, activeProfileId).catch((failure: unknown) => {
        setOpenError(
          plainError(failure, tr("Couldn't open the extension page.", "확장 프로그램 페이지를 열지 못했습니다.")),
        );
      });
    },
    [activeProfileId],
  );

  const change = useCallback(
    (extensionId: string, next: ExtensionChange) => {
      const profile = activeProfileId;
      setBusyIds((ids) => new Set(ids).add(extensionId));
      setRowErrors((errors) => {
        const rest = { ...errors };
        delete rest[extensionId];
        return rest;
      });
      const request =
        next.kind === "enabled"
          ? setBrowserExtensionEnabled(extensionId, next.enabled, profile)
          : next.kind === "pinned"
            ? setBrowserExtensionPinned(extensionId, next.pinned, profile)
            : removeBrowserExtension(extensionId, profile);
      void request
        .then(
          (fresh) => {
            if (fresh.profile === profile) setListing(fresh);
          },
          (failure: unknown) => {
            setRowErrors((errors) => ({ ...errors, [extensionId]: changeFailure(failure, next.kind) }));
          },
        )
        .finally(() => {
          setBusyIds((ids) => {
            const rest = new Set(ids);
            rest.delete(extensionId);
            return rest;
          });
        });
    },
    [activeProfileId],
  );

  const ready = listing != null && listing.supported && listing.engineInstalled;

  const actions = ready ? (
    <>
      <MicroButton
        type="button"
        variant="outline"
        className="gap-1.5"
        onClick={() => openBrowserUrlInNewTab(CHROME_WEB_STORE_URL, activeProfileId)}
        data-testid="browser-extensions-store"
      >
        <Store className="size-3.5" aria-hidden="true" />
        Open Chrome Web Store
      </MicroButton>
      <IconButton
        label="Open Chrome's extensions page"
        onClick={() => open({ kind: "manage" })}
        data-testid="browser-extensions-manage-all"
      >
        <Settings2 className="size-3.5" aria-hidden="true" />
      </IconButton>
      <IconButton
        label="Refresh extensions"
        onClick={() => setReloadToken((token) => token + 1)}
        disabled={loading}
        data-testid="browser-extensions-refresh"
      >
        <RefreshCw className={loading ? "size-3.5 animate-spin" : "size-3.5"} aria-hidden="true" />
      </IconButton>
    </>
  ) : undefined;

  return (
    <div id="browser-extensions" className="scroll-mt-4">
      <SettingsGroup title="Extensions" action={actions}>
      {profiles.length > 1 ? (
        <SettingRow label="Profile" description="Extensions are installed per browser profile.">
          <Select value={activeProfileId} onValueChange={setProfileId}>
            <FieldSelectTrigger
              id="browser-extensions-profile"
              aria-label="Extensions profile"
              data-testid="browser-extensions-profile"
            >
              <SelectValue />
            </FieldSelectTrigger>
            <SelectContent>
              {profiles.map((profile) => (
                <SelectItem key={profile.id} value={profile.id}>
                  {profile.name}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        </SettingRow>
      ) : null}

      {error ? (
        <div
          className="flex items-start gap-2 rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2"
        >
          <AlertCircle className="mt-0.5 size-3.5 shrink-0 text-destructive" aria-hidden="true" />
          <ErrorNote error={error} className="text-[13px] text-foreground" data-testid="browser-extensions-error" />
        </div>
      ) : null}

      {listing == null && loading ? (
        <div className="flex items-center gap-2 py-3 text-[13px] text-muted-foreground" data-testid="browser-extensions-loading">
          <Loader2 className="size-3.5 animate-spin" aria-hidden="true" />
          Loading extensions...
        </div>
      ) : null}

      {listing && !listing.supported ? (
        <p className="py-3 text-[13px] text-muted-foreground" data-testid="browser-extensions-unsupported">
          Extensions need the Chromium engine, which is not available on this platform yet.
        </p>
      ) : null}

      {listing && listing.supported && !listing.engineInstalled ? (
        <div
          className="flex items-center justify-between gap-3 py-3"
          data-testid="browser-extensions-not-installed"
        >
          <p className="min-w-0 text-[13px] text-foreground">Extensions need the full browser engine</p>
          <MicroButton
            type="button"
            variant="outline"
            className="shrink-0 gap-1.5"
            onClick={focusEngineInstall}
            data-testid="browser-extensions-install-engine"
          >
            <ExternalLink className="size-3.5" aria-hidden="true" />
            Install engine
          </MicroButton>
        </div>
      ) : null}

      {ready ? (
        listing.extensions.length === 0 ? (
          <p className="py-3 text-[13px] text-muted-foreground" data-testid="browser-extensions-empty">
            No extensions installed in this profile yet.
          </p>
        ) : (
          <div data-testid="browser-extensions-list" data-engine-running={listing.engineRunning}>
            {listing.extensions.map((extension) => (
              <ExtensionRow
                key={extension.id}
                extension={extension}
                busy={busyIds.has(extension.id)}
                error={rowErrors[extension.id] ?? null}
                onOpen={open}
                onChange={(next) => change(extension.id, next)}
              />
            ))}
          </div>
        )
      ) : null}

      {openError ? (
        <ErrorNote error={openError} className="mt-2 text-[13px]" data-testid="browser-extensions-open-error" />
      ) : null}
      </SettingsGroup>
    </div>
  );
}
