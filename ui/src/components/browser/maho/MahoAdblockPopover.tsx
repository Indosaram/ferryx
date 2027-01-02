// Maho Adblock shield button and popover (`role="dialog"` with rect occlusion
// so the native CEF surface yields cleanly while open and restores on unmount).

import { AlertCircle, LoaderCircle, Shield, ShieldAlert, ShieldOff, X } from "lucide-react";
import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";

import {
  extractParityError,
  getBrowserAdblockStatus,
  setBrowserAdblockEnabled,
  setBrowserAdblockSiteException,
  type BrowserAdblockStatus,
} from "../../../lib/browserParityIpc";
import { focusAppWebview } from "../../../lib/browserTauri";

const POPOVER_WIDTH = 288;
const POPOVER_ESTIMATED_HEIGHT = 280;
const VIEWPORT_MARGIN = 8;
const POPOVER_OFFSET_Y = 4;

function computePopoverPosition(
  trigger: HTMLElement,
  popover: HTMLElement | null,
): { left: number; top: number } {
  const rect = trigger.getBoundingClientRect();
  const viewportWidth = typeof window !== "undefined" ? window.innerWidth : 1024;
  const viewportHeight = typeof window !== "undefined" ? window.innerHeight : 768;
  const width = popover?.offsetWidth || Math.min(POPOVER_WIDTH, Math.max(160, viewportWidth - VIEWPORT_MARGIN * 2));
  const height = popover?.offsetHeight || POPOVER_ESTIMATED_HEIGHT;

  const maxLeft = Math.max(VIEWPORT_MARGIN, viewportWidth - width - VIEWPORT_MARGIN);
  const left = Math.min(Math.max(VIEWPORT_MARGIN, rect.left), maxLeft);

  const belowTop = rect.bottom + POPOVER_OFFSET_Y;
  const aboveTop = rect.top - POPOVER_OFFSET_Y - height;
  const maxTop = Math.max(VIEWPORT_MARGIN, viewportHeight - height - VIEWPORT_MARGIN);
  const top = belowTop + height <= viewportHeight - VIEWPORT_MARGIN
    ? Math.max(VIEWPORT_MARGIN, belowTop)
    : aboveTop >= VIEWPORT_MARGIN
      ? aboveTop
      : Math.min(Math.max(VIEWPORT_MARGIN, belowTop), maxTop);

  return { left: Math.round(left), top: Math.round(top) };
}

function hostFromUrl(url: string | null | undefined): string | null {
  if (!url) return null;
  try {
    const parsed = new URL(url);
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
    return parsed.hostname.toLowerCase();
  } catch {
    return null;
  }
}

export type MahoAdblockPopoverProps = {
  browserId?: string | null;
  url?: string | null;
  open?: boolean;
  onOpenChange?: (open: boolean) => void;
  getStatus?: typeof getBrowserAdblockStatus;
  setEnabled?: typeof setBrowserAdblockEnabled;
  setSiteException?: typeof setBrowserAdblockSiteException;
};

export function MahoAdblockPopover({
  browserId = null,
  url = null,
  open: controlledOpen,
  onOpenChange,
  getStatus = getBrowserAdblockStatus,
  setEnabled = setBrowserAdblockEnabled,
  setSiteException = setBrowserAdblockSiteException,
}: MahoAdblockPopoverProps) {
  const [internalOpen, setInternalOpen] = useState(false);
  const open = controlledOpen ?? internalOpen;
  const setOpen = useCallback(
    (next: boolean) => {
      setInternalOpen(next);
      onOpenChange?.(next);
    },
    [onOpenChange],
  );

  const [status, setStatus] = useState<BrowserAdblockStatus | null>(null);
  const [loading, setLoading] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [position, setPosition] = useState<{ left: number; top: number }>({
    left: VIEWPORT_MARGIN,
    top: VIEWPORT_MARGIN,
  });
  const triggerRef = useRef<HTMLButtonElement>(null);
  const popoverRef = useRef<HTMLDivElement>(null);
  const reqIdRef = useRef(0);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      reqIdRef.current += 1;
    };
  }, []);

  const currentHost = status?.host ?? hostFromUrl(url);

  const updatePosition = useCallback(() => {
    if (!triggerRef.current) return;
    setPosition(computePopoverPosition(triggerRef.current, popoverRef.current));
  }, []);

  const refresh = useCallback(async () => {
    const reqId = ++reqIdRef.current;
    setLoading(true);
    setError(null);
    try {
      const next = await getStatus(browserId ?? null);
      if (!mountedRef.current || reqId !== reqIdRef.current) return;
      setStatus(next);
    } catch (err) {
      if (!mountedRef.current || reqId !== reqIdRef.current) return;
      setError(extractParityError(err, "Could not load Adblock status.").message);
    } finally {
      if (mountedRef.current && reqId === reqIdRef.current) {
        setLoading(false);
      }
    }
  }, [browserId, getStatus]);

  useEffect(() => {
    void refresh();
  }, [refresh, url]);

  useEffect(() => {
    if (open) {
      void refresh();
    }
  }, [open, refresh]);

  useLayoutEffect(() => {
    if (!open) return;
    updatePosition();
    window.addEventListener("resize", updatePosition);
    window.addEventListener("scroll", updatePosition, true);
    return () => {
      window.removeEventListener("resize", updatePosition);
      window.removeEventListener("scroll", updatePosition, true);
    };
  }, [open, status, updatePosition]);

  useEffect(() => {
    if (!open) return;
    let cancelled = false;
    popoverRef.current?.focus();
    void focusAppWebview()
      .catch(() => undefined)
      .then(() => {
        if (cancelled) return;
        const pop = popoverRef.current;
        if (pop && !pop.contains(document.activeElement)) {
          pop.focus();
        }
      });

    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== "Escape" || event.defaultPrevented) return;
      event.preventDefault();
      setOpen(false);
    };
    const onPointerDown = (event: PointerEvent) => {
      const target = event.target as Node | null;
      if (popoverRef.current && target && popoverRef.current.contains(target)) return;
      if (triggerRef.current && target && triggerRef.current.contains(target)) return;
      setOpen(false);
    };

    window.addEventListener("keydown", onKeyDown, true);
    document.addEventListener("pointerdown", onPointerDown, true);
    return () => {
      cancelled = true;
      window.removeEventListener("keydown", onKeyDown, true);
      document.removeEventListener("pointerdown", onPointerDown, true);
    };
  }, [open, setOpen]);

  const handleToggleGlobal = async () => {
    if (busy) return;
    const reqId = ++reqIdRef.current;
    setBusy(true);
    setError(null);
    try {
      const next = await setEnabled(!(status?.enabled ?? true), browserId ?? null);
      if (!mountedRef.current || reqId !== reqIdRef.current) return;
      setStatus((prev) => ({
        ...next,
        browserId: next.browserId ?? prev?.browserId ?? browserId,
        host: next.host ?? prev?.host ?? hostFromUrl(url),
        blockedCount: next.blockedCount || prev?.blockedCount || 0,
        blockedDomains: next.blockedDomains.length > 0 ? next.blockedDomains : (prev?.blockedDomains ?? []),
      }));
    } catch (err) {
      if (!mountedRef.current || reqId !== reqIdRef.current) return;
      setError(extractParityError(err, "Could not update Adblock state.").message);
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  };

  const handleToggleSite = async () => {
    if (busy || !currentHost) return;
    const reqId = ++reqIdRef.current;
    setBusy(true);
    setError(null);
    const currentlyAllowed = Boolean(status?.siteAllowed || status?.allowedSites.includes(currentHost));
    try {
      const next = await setSiteException(currentHost, !currentlyAllowed, browserId ?? null);
      if (!mountedRef.current || reqId !== reqIdRef.current) return;
      setStatus((prev) => ({
        ...next,
        browserId: next.browserId ?? prev?.browserId ?? browserId,
        host: next.host ?? currentHost,
        blockedCount: next.blockedCount || prev?.blockedCount || 0,
        blockedDomains: next.blockedDomains.length > 0 ? next.blockedDomains : (prev?.blockedDomains ?? []),
      }));
    } catch (err) {
      if (!mountedRef.current || reqId !== reqIdRef.current) return;
      setError(extractParityError(err, "Could not update site exception.").message);
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  };

  const enabled = status?.enabled ?? true;
  const siteAllowed = Boolean(currentHost && (status?.siteAllowed || status?.allowedSites.includes(currentHost)));
  const blockedCount = status?.blockedCount ?? 0;
  const ShieldIcon = !enabled ? ShieldOff : siteAllowed ? ShieldAlert : Shield;
  const stateLabel = !enabled ? "Off" : siteAllowed ? "Paused on site" : "Active";

  const dialog = (
    <div
      ref={popoverRef}
      role="dialog"
      aria-label="Adblock"
      data-testid="maho-adblock-popover"
      data-native-terminal-occlusion="rect"
      tabIndex={-1}
      style={{ position: "fixed", left: `${position.left}px`, top: `${position.top}px` }}
      className="fixed z-50 w-72 max-w-[calc(100vw-1rem)] max-h-[calc(100vh-1rem)] overflow-y-auto rounded-lg border border-border bg-popover text-popover-foreground shadow-lg outline-none"
    >
          <div className="flex items-center justify-between border-b border-border px-3 py-2">
            <div className="flex items-center gap-1.5 text-xs font-semibold">
              <ShieldIcon className="size-3.5 text-muted-foreground" aria-hidden="true" />
              <span>Adblock</span>
              <span
                data-testid="maho-adblock-state-badge"
                className="rounded-full bg-muted px-1.5 py-0.5 text-[9px] font-semibold uppercase tracking-wide text-muted-foreground"
              >
                {stateLabel}
              </span>
            </div>
            <button
              type="button"
              aria-label="Close Adblock"
              onClick={() => setOpen(false)}
              className="inline-flex size-5 items-center justify-center rounded text-muted-foreground hover:bg-accent hover:text-foreground"
            >
              <X className="size-3.5" aria-hidden="true" />
            </button>
          </div>

          {error ? (
            <div
              role="alert"
              data-testid="maho-adblock-error"
              className="flex items-start gap-1.5 border-b border-border bg-destructive/10 px-3 py-2 text-[11px] text-destructive"
            >
              <AlertCircle className="mt-0.5 size-3 shrink-0" aria-hidden="true" />
              <span>{error}</span>
            </div>
          ) : null}

          <div className="flex flex-col gap-2.5 p-3">
            <div className="flex items-center justify-between gap-2">
              <div className="min-w-0">
                <div className="text-xs font-medium">Global Adblock</div>
                <div className="text-[10px] text-muted-foreground">
                  Block trackers and ad requests across tabs
                </div>
              </div>
              <button
                type="button"
                role="switch"
                aria-checked={enabled}
                aria-label="Enable Adblock"
                data-testid="maho-adblock-global-toggle"
                disabled={busy}
                onClick={() => void handleToggleGlobal()}
                className={`inline-flex h-5 w-9 shrink-0 items-center rounded-full border border-border p-0.5 transition-colors disabled:opacity-40 ${
                  enabled ? "justify-end bg-primary" : "justify-start bg-muted"
                }`}
              >
                <span className="block size-3.5 rounded-full bg-background shadow-sm" aria-hidden="true" />
              </button>
            </div>

            {currentHost ? (
              <div className="flex items-center justify-between gap-2 rounded-md border border-border/70 bg-muted/40 px-2.5 py-2">
                <div className="min-w-0">
                  <div className="truncate text-[11px] font-medium">Pause on {currentHost}</div>
                  <div className="text-[10px] text-muted-foreground">
                    {siteAllowed ? "Ads allowed on this site" : "Blocking enabled on this site"}
                  </div>
                </div>
                <button
                  type="button"
                  role="switch"
                  aria-checked={siteAllowed}
                  aria-label={`Pause Adblock on ${currentHost}`}
                  data-testid="maho-adblock-site-toggle"
                  disabled={busy || !enabled}
                  onClick={() => void handleToggleSite()}
                  className={`inline-flex h-5 w-9 shrink-0 items-center rounded-full border border-border p-0.5 transition-colors disabled:opacity-40 ${
                    siteAllowed ? "justify-end bg-primary" : "justify-start bg-muted"
                  }`}
                >
                  <span className="block size-3.5 rounded-full bg-background shadow-sm" aria-hidden="true" />
                </button>
              </div>
            ) : null}

            <div className="border-t border-border pt-2">
              <div className="mb-1.5 flex items-center justify-between text-[11px]">
                <span className="font-medium text-muted-foreground">Blocked on this tab</span>
                <span className="font-semibold" data-testid="maho-adblock-tab-count">
                  {blockedCount}
                </span>
              </div>

              {loading && !status ? (
                <div className="flex items-center justify-center gap-1.5 py-3 text-[11px] text-muted-foreground">
                  <LoaderCircle className="size-3 animate-spin" aria-hidden="true" />
                  <span>Loading breakdown…</span>
                </div>
              ) : (status?.blockedDomains.length ?? 0) === 0 ? (
                <p className="py-2 text-[11px] text-muted-foreground">
                  No blocked requests on this page yet.
                </p>
              ) : (
                <ul
                  aria-label="Blocked domains"
                  data-testid="maho-adblock-domain-list"
                  className="max-h-36 space-y-1 overflow-y-auto"
                >
                  {status!.blockedDomains.map((entry) => (
                    <li
                      key={entry.domain}
                      className="flex items-center justify-between gap-2 rounded bg-muted/40 px-2 py-1 text-[11px]"
                    >
                      <span className="truncate font-mono text-[10px]">{entry.domain}</span>
                      <span className="shrink-0 font-semibold text-muted-foreground">{entry.count}</span>
                    </li>
                  ))}
                </ul>
              )}
            </div>
          </div>
        </div>
  );

  return (
    <div className="relative inline-flex">
      <button
        ref={triggerRef}
        type="button"
        aria-label={blockedCount > 0 ? `Adblock (${blockedCount} blocked)` : "Adblock"}
        aria-haspopup="dialog"
        aria-expanded={open}
        title={blockedCount > 0 ? `Adblock: ${blockedCount} blocked on this tab` : "Adblock"}
        data-testid="maho-adblock-trigger"
        onClick={() => setOpen(!open)}
        className="relative inline-flex h-6 items-center gap-1 rounded-md px-1.5 text-[11px] text-muted-foreground transition-colors hover:bg-[var(--surface-hover)] hover:text-foreground"
      >
        <ShieldIcon className="size-3.5" aria-hidden="true" />
        {blockedCount > 0 ? (
          <span
            data-testid="maho-adblock-badge"
            className="rounded-full bg-primary/15 px-1 text-[9px] font-semibold leading-tight text-primary"
          >
            {blockedCount > 99 ? "99+" : blockedCount}
          </span>
        ) : null}
      </button>

      {open && typeof document !== "undefined" ? createPortal(dialog, document.body) : null}
    </div>
  );
}
