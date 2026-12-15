import { lazy, Suspense, useCallback, useEffect, useRef, useState, type CSSProperties } from "react";
import { MailPaneWidthContext, paneWidthStep } from "../mail/app/pane_width";
import { MailHostContext, MailPaneVisibleContext, MailPortalContainerContext, type MailHostKind } from "../mail/app/pane_scope";
import { resolveMailLanguage } from "../mail/app/i18n/language";
import { useNativeSurfaceOwnerVisible } from "../lib/nativeTerminalVisibility";
import { MAC_TRAFFIC_LIGHT_CLEARANCE } from "./activity/DesktopActivityBar";
import { MailPaneSkeleton } from "./MailPaneSkeleton";

/** Shown before the mail bundle (and its i18n) has loaded, so it is localized here. */
const LOADING_MAIL_LABEL = { en: "Loading mail…", ko: "메일을 불러오는 중…" } as const;

// The mail client is large (editor, calendar, crypto UI); it loads the first time a mail pane is shown.
const MailRoot = lazy(() => import("../mail/app/app").then((module) => ({ default: module.MailRoot })));
// Settings use the mail i18n instance; load it first so the overlay never renders untranslated keys.
const MailSettings = lazy(() =>
  import("../mail/app/i18n")
    .then(() => import("../mail/settings/MailSettings"))
    .then((module) => ({ default: module.MailSettings })),
);

/** Pane keys the client sends with `ferryx:mail-open-settings`, mapped onto the settings panes. */
function settingsPaneFor(requested: unknown): string {
  if (requested === "mail-ai" || requested === "behavior") return "mail-behavior";
  return typeof requested === "string" && requested.startsWith("mail") ? requested : "mail-accounts";
}

interface MailPaneProps {
  /** False while the pane's tab or activity surface is hidden; the client stays mounted so drafts and scroll survive. */
  readonly visible: boolean;
  /** Horizontal macOS traffic-light overhang (px) when Mail sits directly beside the Activity Bar. */
  readonly trafficLightClearancePx?: number;
  /** Which host surface mounts this Mail pane. */
  readonly host?: MailHostKind;
}

/** One surface holding the whole mail client: every account, served by the daemon-owned backend. */
export function MailPane({ visible, trafficLightClearancePx = 0, host = "desktop-mode" }: MailPaneProps) {
  const ownerVisible = useNativeSurfaceOwnerVisible();
  const effectiveVisible = visible && ownerVisible;
  const [settingsPane, setSettingsPane] = useState<string | null>(null);
  const rootRef = useRef<HTMLDivElement | null>(null);
  const [width, setWidth] = useState<number | null>(null);
  // Dialogs portal into the pane so they cover this pane only, never the window.
  const [portalContainer, setPortalContainer] = useState<HTMLDivElement | null>(null);
  const setRoot = useCallback((node: HTMLDivElement | null) => {
    rootRef.current = node;
    setPortalContainer(node);
  }, []);

  // The pane is one split among others: layout follows its width, not the window's.
  useEffect(() => {
    const root = rootRef.current;
    if (!root || typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(([entry]) => {
      const next = Math.round(entry.contentRect.width);
      if (next > 0) setWidth(next);
    });
    observer.observe(root);
    return () => observer.disconnect();
  }, []);

  // The client asks for its settings by event (Maho navigated to chrome://maho-settings).
  // Gate on `effectiveVisible` so a hidden Worktrees split pane and the Mail mode surface do not
  // both open overlays for the same request.
  useEffect(() => {
    if (!effectiveVisible) return;
    const open = (event: Event) => {
      const pane = (event as CustomEvent<{ pane?: unknown }>).detail?.pane;
      setSettingsPane(settingsPaneFor(pane));
    };
    window.addEventListener("ferryx:mail-open-settings", open);
    return () => window.removeEventListener("ferryx:mail-open-settings", open);
  }, [effectiveVisible]);

  return (
    <div
      ref={setRoot}
      // tabIndex -1: a click on blank mail chrome keeps focus in the pane, so its keys still apply.
      tabIndex={-1}
      // `contain` makes the pane the containing block of its `position: fixed` overlays
      // (dialogs, toasts, compose), so they cover this pane and not the whole window; `cqh` sizes
      // in mail overlays are fractions of the pane's height.
      style={{
        contain: "layout paint",
        containerType: "size",
        "--mail-traffic-light-clearance": `${trafficLightClearancePx}px`,
        "--mail-traffic-light-top-clearance": trafficLightClearancePx > 0 ? `${MAC_TRAFFIC_LIGHT_CLEARANCE}px` : "0px",
      } as CSSProperties}
      className="mail-root relative h-full w-full overflow-hidden bg-background text-foreground outline-none"
      data-testid="mail-pane"
      data-mail-width={width === null ? undefined : paneWidthStep(width)}
      hidden={!effectiveVisible}
    >
      <MailHostContext.Provider value={host}>
      <MailPaneVisibleContext.Provider value={effectiveVisible}>
      <MailPortalContainerContext.Provider value={portalContainer}>
      <MailPaneWidthContext.Provider value={width}>
        <Suspense fallback={<MailPaneSkeleton label={LOADING_MAIL_LABEL[resolveMailLanguage()]} />}>
          <MailRoot />
        </Suspense>
        {/* Settings load on first open; their own boundary keeps the mail behind them on screen. */}
        {settingsPane ? (
          <Suspense fallback={null}>
            <MailSettings initialPane={settingsPane} onClose={() => setSettingsPane(null)} />
          </Suspense>
        ) : null}
      </MailPaneWidthContext.Provider>
      </MailPortalContainerContext.Provider>
      </MailPaneVisibleContext.Provider>
      </MailHostContext.Provider>
    </div>
  );
}
