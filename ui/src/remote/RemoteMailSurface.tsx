import { lazy, Suspense, useCallback, useEffect, useRef, useState, type CSSProperties } from "react";
import { MailHostContext, MailPaneVisibleContext, MailPortalContainerContext, type MailHostKind } from "../mail/app/pane_scope";
import { MailPaneWidthContext, paneWidthStep } from "../mail/app/pane_width";
import { resolveMailLanguage } from "../mail/app/i18n/language";

const LOADING_MAIL_LABEL = { en: "Loading mail…", ko: "메일을 불러오는 중…" } as const;

const MailRoot = lazy(() => import("../mail/app/app").then((m) => ({ default: m.MailRoot })));
const MailSettings = lazy(() =>
  import("../mail/app/i18n")
    .then(() => import("../mail/settings/MailSettings"))
    .then((m) => ({ default: m.MailSettings })),
);

function settingsPaneFor(requested: unknown): string {
  if (requested === "mail-ai" || requested === "behavior") return "mail-behavior";
  return typeof requested === "string" && requested.startsWith("mail") ? requested : "mail-accounts";
}

export interface RemoteMailSurfaceProps {
  readonly host: Extract<MailHostKind, "remote-phone" | "remote-web">;
  readonly visible?: boolean;
}

/**
 * Lazy-loaded Mail host surface for Ferryx Remote (phone tab & wide-web view mode).
 * Keeps the full Mail bundle out of RemoteApp's initial load until the user opens Mail.
 */
export function RemoteMailSurface({ host, visible = true }: RemoteMailSurfaceProps) {
  const [settingsPane, setSettingsPane] = useState<string | null>(null);
  const rootRef = useRef<HTMLDivElement | null>(null);
  const [portalContainer, setPortalContainer] = useState<HTMLDivElement | null>(null);
  const [width, setWidth] = useState<number | null>(() =>
    typeof window !== "undefined" ? window.innerWidth : null,
  );

  const setRoot = useCallback((node: HTMLDivElement | null) => {
    rootRef.current = node;
    setPortalContainer(node);
  }, []);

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

  useEffect(() => {
    if (!visible) return;
    const open = (event: Event) => {
      const pane = (event as CustomEvent<{ pane?: unknown }>).detail?.pane;
      setSettingsPane(settingsPaneFor(pane));
    };
    window.addEventListener("ferryx:mail-open-settings", open);
    return () => window.removeEventListener("ferryx:mail-open-settings", open);
  }, [visible]);

  return (
    <div
      ref={setRoot}
      tabIndex={-1}
      style={{ contain: "layout paint", containerType: "size" } as CSSProperties}
      className="mail-root relative flex min-h-0 min-w-0 flex-1 overflow-hidden bg-background text-foreground outline-none"
      data-testid="remote-mail-surface"
      data-mail-width={width === null ? undefined : paneWidthStep(width)}
    >
      <MailHostContext.Provider value={host}>
        <MailPaneVisibleContext.Provider value={visible}>
          <MailPortalContainerContext.Provider value={portalContainer}>
            <MailPaneWidthContext.Provider value={width}>
              <Suspense
                fallback={
                  <div className="flex h-full w-full items-center justify-center p-6 text-sm text-muted-foreground">
                    {LOADING_MAIL_LABEL[resolveMailLanguage()]}
                  </div>
                }
              >
                <MailRoot />
                {settingsPane ? (
                  <MailSettings initialPane={settingsPane} onClose={() => setSettingsPane(null)} />
                ) : null}
              </Suspense>
            </MailPaneWidthContext.Provider>
          </MailPortalContainerContext.Provider>
        </MailPaneVisibleContext.Provider>
      </MailHostContext.Provider>
    </div>
  );
}
