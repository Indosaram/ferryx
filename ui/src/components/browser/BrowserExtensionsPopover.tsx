import { isTauri } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import {
  ExternalLink,
  LoaderCircle,
  Pin,
  PinOff,
  Power,
  Puzzle,
  Settings,
  Store,
  X,
} from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState, type ReactElement, type RefObject } from "react";

import {
  BROWSER_EXTENSIONS_CHANGED_EVENT,
  CHROME_WEB_STORE_URL,
  listBrowserExtensions,
  openBrowserExtensionPage,
  openBrowserUrlInNewTab,
  openSettingsSection,
  setBrowserExtensionEnabled,
  setBrowserExtensionPinned,
  type BrowserExtensionPage,
  type InstalledExtension,
} from "../../lib/browserExtensions";
import { focusAppWebview } from "../../lib/browserTauri";

export const BROWSER_EXTENSIONS_LOCAL_CHANGED_EVENT = "ferryx:browser-extensions-local-changed";

function normalizeProfileId(profileId: string | null | undefined): string {
  const trimmed = profileId?.trim();
  return trimmed ? trimmed : "default";
}

function dispatchLocalExtensionsChanged(profileId: string | null | undefined): void {
  window.dispatchEvent(
    new CustomEvent<{ profile: string }>(BROWSER_EXTENSIONS_LOCAL_CHANGED_EVENT, {
      detail: { profile: normalizeProfileId(profileId) },
    }),
  );
}

function sortExtensions(extensions: readonly InstalledExtension[]): InstalledExtension[] {
  return [...extensions].sort((a, b) => {
    const aPinned = a.pinned === true ? 1 : 0;
    const bPinned = b.pinned === true ? 1 : 0;
    if (aPinned !== bPinned) return bPinned - aPinned;
    const aEnabled = a.enabled ? 1 : 0;
    const bEnabled = b.enabled ? 1 : 0;
    if (aEnabled !== bEnabled) return bEnabled - aEnabled;
    return a.name.localeCompare(b.name);
  });
}

function formatExtensionError(error: unknown): string {
  if (error instanceof Error && error.message.trim()) return error.message;
  if (typeof error === "string" && error.trim()) return error;
  if (error && typeof error === "object" && "message" in error) {
    const msg = (error as { message?: unknown }).message;
    if (typeof msg === "string" && msg.trim()) return msg;
  }
  return "Could not update extensions.";
}

const EMPTY_PINNED_EXTENSIONS: InstalledExtension[] = [];

type PinnedProfileEntry = {
  pinned: InstalledExtension[];
  loaded: boolean;
  inFlight: Promise<InstalledExtension[]> | null;
  subscribers: Set<(next: InstalledExtension[]) => void>;
};

const pinnedByProfile = new Map<string, PinnedProfileEntry>();
let pinnedSubscriberCount = 0;
let pinnedUnlisten: (() => void) | undefined;
let pinnedListenersStarted = false;

function getOrCreatePinnedEntry(profileKey: string): PinnedProfileEntry {
  let entry = pinnedByProfile.get(profileKey);
  if (!entry) {
    entry = { pinned: EMPTY_PINNED_EXTENSIONS, loaded: false, inFlight: null, subscribers: new Set() };
    pinnedByProfile.set(profileKey, entry);
  }
  return entry;
}

function loadPinnedForProfile(profileKey: string, profileId: string | null | undefined): Promise<InstalledExtension[]> {
  const entry = getOrCreatePinnedEntry(profileKey);
  if (entry.inFlight) return entry.inFlight;
  const request = listBrowserExtensions(profileId ?? undefined)
    .then((listing) => {
      const next = listing.extensions.filter((e) => e.enabled && e.pinned === true).slice(0, 4);
      entry.pinned = next;
      entry.loaded = true;
      for (const cb of entry.subscribers) cb(next);
      return next;
    })
    .catch(() => {
      entry.pinned = EMPTY_PINNED_EXTENSIONS;
      entry.loaded = true;
      for (const cb of entry.subscribers) cb(EMPTY_PINNED_EXTENSIONS);
      return EMPTY_PINNED_EXTENSIONS;
    })
    .finally(() => {
      if (entry.inFlight === request) entry.inFlight = null;
    });
  entry.inFlight = request;
  return request;
}

function onSharedLocalExtensionsChanged(event: Event): void {
  const detail = (event as CustomEvent<{ profile?: string }>).detail;
  const profileKey = normalizeProfileId(detail?.profile);
  const entry = pinnedByProfile.get(profileKey);
  if (entry && entry.subscribers.size > 0) {
    void loadPinnedForProfile(profileKey, profileKey === "default" ? undefined : profileKey);
  }
}

function ensurePinnedListeners(): void {
  if (pinnedListenersStarted) return;
  pinnedListenersStarted = true;
  window.addEventListener(BROWSER_EXTENSIONS_LOCAL_CHANGED_EVENT, onSharedLocalExtensionsChanged);
  void listen<{ profile?: string }>(BROWSER_EXTENSIONS_CHANGED_EVENT, (event) => {
    const profileKey = normalizeProfileId(event.payload?.profile);
    const entry = pinnedByProfile.get(profileKey);
    if (entry && entry.subscribers.size > 0) {
      void loadPinnedForProfile(profileKey, profileKey === "default" ? undefined : profileKey);
    }
  })
    .then((cleanup) => {
      if (pinnedSubscriberCount === 0) {
        cleanup();
        pinnedListenersStarted = false;
      } else {
        pinnedUnlisten = cleanup;
      }
    })
    .catch(() => undefined);
}

function maybeReleasePinnedListeners(): void {
  if (pinnedSubscriberCount > 0) return;
  window.removeEventListener(BROWSER_EXTENSIONS_LOCAL_CHANGED_EVENT, onSharedLocalExtensionsChanged);
  pinnedUnlisten?.();
  pinnedUnlisten = undefined;
  pinnedListenersStarted = false;
}

/** @internal Test helper to clear shared pinned-extension cache between test cases. */
export function __resetPinnedExtensionsCacheForTests(): void {
  pinnedByProfile.clear();
  pinnedSubscriberCount = 0;
  window.removeEventListener(BROWSER_EXTENSIONS_LOCAL_CHANGED_EVENT, onSharedLocalExtensionsChanged);
  pinnedUnlisten?.();
  pinnedUnlisten = undefined;
  pinnedListenersStarted = false;
}

export function usePinnedBrowserExtensions(
  profileId: string | null | undefined,
  enabled: boolean,
): InstalledExtension[] {
  const profileKey = normalizeProfileId(profileId);
  const [pinned, setPinned] = useState<InstalledExtension[]>(() => {
    if (!enabled || !isTauri()) return EMPTY_PINNED_EXTENSIONS;
    const entry = pinnedByProfile.get(profileKey);
    return entry?.loaded ? entry.pinned : EMPTY_PINNED_EXTENSIONS;
  });

  useEffect(() => {
    if (!enabled || !isTauri()) {
      setPinned(EMPTY_PINNED_EXTENSIONS);
      return;
    }

    const entry = getOrCreatePinnedEntry(profileKey);
    const cb = (next: InstalledExtension[]) => setPinned(next);
    entry.subscribers.add(cb);
    pinnedSubscriberCount += 1;
    ensurePinnedListeners();

    if (entry.loaded) {
      setPinned(entry.pinned);
    } else {
      void loadPinnedForProfile(profileKey, profileId);
    }

    return () => {
      entry.subscribers.delete(cb);
      if (entry.subscribers.size === 0) {
        pinnedByProfile.delete(profileKey);
      }
      pinnedSubscriberCount = Math.max(0, pinnedSubscriberCount - 1);
      maybeReleasePinnedListeners();
    };
  }, [enabled, profileId, profileKey]);

  return pinned;
}

export type BrowserExtensionsPopoverProps = {
  open: boolean;
  onClose: () => void;
  profileId?: string | null;
  /** Optional trigger/anchor wrapper ignored by outside-click dismissal so clicking the trigger toggles cleanly. */
  anchorRef?: RefObject<HTMLElement | null>;
  /** Optional Tailwind/CSS positioning override; defaults to right-0 top-full mt-1. */
  className?: string;
  onOpenManage?: () => void;
  onOpenWebStore?: () => void;
  onOpenSettings?: () => void;
};

export function BrowserExtensionsPopover({
  open,
  onClose,
  profileId,
  anchorRef,
  className,
  onOpenManage,
  onOpenWebStore,
  onOpenSettings,
}: BrowserExtensionsPopoverProps): ReactElement | null {
  const popoverRef = useRef<HTMLDivElement>(null);
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;
  const requestSeqRef = useRef(0);

  const [extensions, setExtensions] = useState<InstalledExtension[]>([]);
  const [engineSupported, setEngineSupported] = useState(true);
  const [engineInstalled, setEngineInstalled] = useState(true);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [busyId, setBusyId] = useState<string | null>(null);

  const loadExtensions = useCallback(async () => {
    const seq = ++requestSeqRef.current;
    setLoading(true);
    setError(null);
    try {
      const listing = await listBrowserExtensions(profileId ?? undefined);
      if (seq !== requestSeqRef.current) return;
      setEngineSupported(listing.supported);
      setEngineInstalled(listing.engineInstalled);
      setExtensions(listing.extensions);
    } catch (err) {
      if (seq !== requestSeqRef.current) return;
      setError(formatExtensionError(err));
    } finally {
      if (seq === requestSeqRef.current) {
        setLoading(false);
      }
    }
  }, [profileId]);

  useEffect(() => {
    if (!open) return;
    popoverRef.current?.focus();
    void focusAppWebview()
      .catch(() => undefined)
      .then(() => popoverRef.current?.focus());

    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key !== "Escape" || event.defaultPrevented) return;
      event.preventDefault();
      onCloseRef.current();
    };
    const closeOnOutsidePointerDown = (event: PointerEvent) => {
      const target = event.target as Node | null;
      if (popoverRef.current && target && popoverRef.current.contains(target)) return;
      if (anchorRef?.current && target && anchorRef.current.contains(target)) return;
      onCloseRef.current();
    };

    window.addEventListener("keydown", closeOnEscape, true);
    document.addEventListener("pointerdown", closeOnOutsidePointerDown, true);
    return () => {
      window.removeEventListener("keydown", closeOnEscape, true);
      document.removeEventListener("pointerdown", closeOnOutsidePointerDown, true);
    };
  }, [anchorRef, open]);

  useEffect(() => {
    if (!open) return;
    let cancelled = false;
    const expectedProfile = normalizeProfileId(profileId);
    void loadExtensions();

    let unlisten: (() => void) | undefined;
    if (isTauri()) {
      void listen<{ profile?: string }>(BROWSER_EXTENSIONS_CHANGED_EVENT, (event) => {
        if (!cancelled && normalizeProfileId(event.payload?.profile) === expectedProfile) {
          void loadExtensions();
        }
      })
        .then((cleanup) => {
          if (cancelled) cleanup();
          else unlisten = cleanup;
        })
        .catch(() => undefined);
    }

    return () => {
      cancelled = true;
      requestSeqRef.current += 1;
      unlisten?.();
    };
  }, [loadExtensions, open, profileId]);

  const sortedExtensions = useMemo(() => sortExtensions(extensions), [extensions]);

  if (!open) return null;

  const handleOpenExtension = (ext: InstalledExtension) => {
    const seq = ++requestSeqRef.current;
    const page: BrowserExtensionPage = ext.popupUrl
      ? { kind: "popup", id: ext.id }
      : ext.optionsUrl
        ? { kind: "options", id: ext.id }
        : { kind: "details", id: ext.id };
    void openBrowserExtensionPage(page, profileId ?? undefined)
      .then(() => {
        if (seq === requestSeqRef.current) onCloseRef.current();
      })
      .catch((err: unknown) => {
        if (seq === requestSeqRef.current) setError(formatExtensionError(err));
      });
  };

  const handleTogglePin = async (ext: InstalledExtension) => {
    const seq = ++requestSeqRef.current;
    setBusyId(ext.id);
    setError(null);
    try {
      const listing = await setBrowserExtensionPinned(ext.id, !ext.pinned, profileId ?? undefined);
      if (seq !== requestSeqRef.current) return;
      setExtensions(listing.extensions);
      dispatchLocalExtensionsChanged(profileId);
    } catch (err) {
      if (seq !== requestSeqRef.current) return;
      setError(formatExtensionError(err));
    } finally {
      setBusyId((current) => (current === ext.id ? null : current));
    }
  };

  const handleToggleEnabled = async (ext: InstalledExtension) => {
    const seq = ++requestSeqRef.current;
    setBusyId(ext.id);
    setError(null);
    try {
      const listing = await setBrowserExtensionEnabled(ext.id, !ext.enabled, profileId ?? undefined);
      if (seq !== requestSeqRef.current) return;
      setExtensions(listing.extensions);
      dispatchLocalExtensionsChanged(profileId);
    } catch (err) {
      if (seq !== requestSeqRef.current) return;
      setError(formatExtensionError(err));
    } finally {
      setBusyId((current) => (current === ext.id ? null : current));
    }
  };

  const handleOpenManage = () => {
    if (onOpenManage) {
      onOpenManage();
    } else {
      void openBrowserExtensionPage({ kind: "manage" }, profileId ?? undefined).catch(() => undefined);
    }
    onClose();
  };

  const handleOpenWebStore = () => {
    if (onOpenWebStore) {
      onOpenWebStore();
    } else {
      openBrowserUrlInNewTab(CHROME_WEB_STORE_URL, profileId ?? undefined);
    }
    onClose();
  };

  const handleOpenSettings = () => {
    if (onOpenSettings) {
      onOpenSettings();
    } else {
      openSettingsSection("browser", "browser-engine");
    }
    onClose();
  };

  return (
    <div
      ref={popoverRef}
      role="dialog"
      aria-label="Extensions"
      data-testid="browser-extensions-popover"
      data-native-terminal-occlusion="rect"
      tabIndex={-1}
      className={`absolute z-30 w-72 max-w-[calc(100vw-1.5rem)] overflow-hidden rounded-lg border border-border bg-popover text-popover-foreground shadow-lg outline-none ${className ?? "right-0 top-full mt-1"}`}
    >
      <div className="flex items-center justify-between border-b border-border px-3 py-2">
        <div className="flex items-center gap-1.5 text-[11px] font-semibold tracking-tight text-foreground">
          <Puzzle className="size-3.5 text-muted-foreground" aria-hidden="true" />
          <span>Extensions</span>
        </div>
        <button
          type="button"
          aria-label="Close extensions"
          onClick={onClose}
          className="inline-flex size-5 items-center justify-center rounded text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
        >
          <X className="size-3.5" aria-hidden="true" />
        </button>
      </div>

      {error ? (
        <div
          role="alert"
          className="border-b border-border bg-destructive/10 px-3 py-2 text-[11px] text-destructive"
        >
          {error}
        </div>
      ) : null}

      <div className="max-h-64 overflow-y-auto py-1">
        {loading && sortedExtensions.length === 0 ? (
          <div className="flex items-center justify-center gap-2 px-3 py-5 text-[11px] text-muted-foreground">
            <LoaderCircle className="size-3.5 animate-spin" aria-hidden="true" />
            <span>Loading extensions…</span>
          </div>
        ) : !engineSupported ? (
          <div className="flex flex-col items-center gap-2 px-3 py-5 text-center">
            <p className="text-[11px] text-muted-foreground">
              Extensions need the Chromium (CEF) engine, which is not available on this platform yet.
            </p>
          </div>
        ) : !engineInstalled ? (
          <div className="flex flex-col items-center gap-2 px-3 py-5 text-center">
            <p className="text-[11px] text-muted-foreground">
              Extensions need the Chromium (CEF) engine.
            </p>
            <button
              type="button"
              onClick={handleOpenSettings}
              className="inline-flex items-center gap-1.5 rounded-md border border-border px-2.5 py-1 text-[11px] font-medium text-foreground transition-colors hover:bg-accent"
            >
              <span>Install engine</span>
            </button>
          </div>
        ) : sortedExtensions.length === 0 ? (
          <div className="flex flex-col items-center gap-2 px-3 py-5 text-center">
            <p className="text-[11px] text-muted-foreground">No extensions installed</p>
            <button
              type="button"
              onClick={handleOpenWebStore}
              className="inline-flex items-center gap-1.5 rounded-md border border-border px-2.5 py-1 text-[11px] font-medium text-foreground transition-colors hover:bg-accent"
            >
              <Store className="size-3" aria-hidden="true" />
              <span>Chrome Web Store</span>
            </button>
          </div>
        ) : (
          sortedExtensions.map((ext) => {
            const isBusy = busyId === ext.id;
            return (
              <div
                key={ext.id}
                data-testid={`browser-extension-row-${ext.id}`}
                className="flex items-center gap-1.5 px-2 py-1 hover:bg-accent/60"
              >
                <button
                  type="button"
                  onClick={() => handleOpenExtension(ext)}
                  className="flex min-w-0 flex-1 items-center gap-2 rounded px-1 py-1 text-left transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                >
                  {ext.iconDataUrl ? (
                    <img
                      src={ext.iconDataUrl}
                      alt=""
                      className="size-4 shrink-0 rounded-sm object-contain"
                      aria-hidden="true"
                    />
                  ) : (
                    <Puzzle className="size-4 shrink-0 text-muted-foreground" aria-hidden="true" />
                  )}
                  <div className="min-w-0 flex-1">
                    <div className="flex items-center gap-1.5">
                      <span
                        className={`truncate text-xs font-medium ${ext.enabled ? "text-foreground" : "text-muted-foreground"}`}
                      >
                        {ext.name}
                      </span>
                      {!ext.enabled ? (
                        <span className="shrink-0 rounded bg-muted px-1 py-0.5 text-[9px] font-medium text-muted-foreground">
                          Off
                        </span>
                      ) : null}
                    </div>
                    <div className="truncate text-[10px] text-muted-foreground">v{ext.version}</div>
                  </div>
                </button>
                <button
                  type="button"
                  disabled={isBusy}
                  aria-label={ext.pinned ? `Unpin ${ext.name}` : `Pin ${ext.name}`}
                  title={ext.pinned ? `Unpin ${ext.name}` : `Pin ${ext.name}`}
                  onClick={() => void handleTogglePin(ext)}
                  className={`inline-flex size-6 shrink-0 items-center justify-center rounded transition-colors hover:bg-accent disabled:opacity-40 ${ext.pinned ? "text-foreground" : "text-muted-foreground hover:text-foreground"}`}
                >
                  {ext.pinned ? (
                    <PinOff className="size-3.5" aria-hidden="true" />
                  ) : (
                    <Pin className="size-3.5" aria-hidden="true" />
                  )}
                </button>
                <button
                  type="button"
                  disabled={isBusy}
                  aria-label={ext.enabled ? `Disable ${ext.name}` : `Enable ${ext.name}`}
                  title={ext.enabled ? `Disable ${ext.name}` : `Enable ${ext.name}`}
                  onClick={() => void handleToggleEnabled(ext)}
                  className={`inline-flex size-6 shrink-0 items-center justify-center rounded transition-colors hover:bg-accent disabled:opacity-40 ${ext.enabled ? "text-foreground" : "text-muted-foreground hover:text-foreground"}`}
                >
                  <Power className="size-3.5" aria-hidden="true" />
                </button>
              </div>
            );
          })
        )}
      </div>

      <div className="flex flex-col border-t border-border py-1">
        {engineSupported && engineInstalled ? (
          <>
            <button
              type="button"
              onClick={handleOpenManage}
              className="flex w-full items-center gap-2 px-3 py-1.5 text-left text-[11px] text-foreground transition-colors hover:bg-accent"
            >
              <ExternalLink className="size-3.5 text-muted-foreground" aria-hidden="true" />
              <span>Manage extensions</span>
            </button>
            <button
              type="button"
              onClick={handleOpenWebStore}
              className="flex w-full items-center gap-2 px-3 py-1.5 text-left text-[11px] text-foreground transition-colors hover:bg-accent"
            >
              <Store className="size-3.5 text-muted-foreground" aria-hidden="true" />
              <span>Chrome Web Store</span>
            </button>
          </>
        ) : null}
        <button
          type="button"
          onClick={handleOpenSettings}
          className="flex w-full items-center gap-2 px-3 py-1.5 text-left text-[11px] text-foreground transition-colors hover:bg-accent"
        >
          <Settings className="size-3.5 text-muted-foreground" aria-hidden="true" />
          <span>Settings</span>
        </button>
      </div>
    </div>
  );
}
