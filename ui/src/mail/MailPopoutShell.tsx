import { lazy, Suspense, useCallback, useEffect, useRef, useState, type CSSProperties } from "react";
import { useApplyAppearanceSettings } from "@/lib/appearanceSettings";
import { MailHostContext, MailPaneVisibleContext, MailPortalContainerContext } from "./app/pane_scope";
import { MailPaneWidthContext, paneWidthStep } from "./app/pane_width";
import { resolveMailLanguage } from "./app/i18n/language";

const MailRoot = lazy(() => import("./app/app").then((m) => ({ default: m.MailRoot })));

const LOADING_LABEL = { en: "Loading mail…", ko: "메일을 불러오는 중…" } as const;

/**
 * Lightweight standalone host for native Tauri mail popout windows (`mail-*`, `?popout=1`).
 * Applies Ferryx appearance settings and provides portal/width/visibility context without
 * mounting the full terminal workspace shell.
 */
export function MailPopoutShell() {
  useApplyAppearanceSettings();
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

  return (
    <div
      ref={setRoot}
      tabIndex={-1}
      style={{ contain: "layout paint", containerType: "size" } as CSSProperties}
      className="mail-root relative h-screen w-screen overflow-hidden bg-background text-foreground outline-none"
      data-testid="mail-popout-shell"
      data-mail-width={width === null ? undefined : paneWidthStep(width)}
    >
      <MailHostContext.Provider value="popout">
        <MailPaneVisibleContext.Provider value={true}>
          <MailPortalContainerContext.Provider value={portalContainer}>
            <MailPaneWidthContext.Provider value={width}>
              <Suspense
                fallback={
                  <div className="flex h-full items-center justify-center text-sm text-muted-foreground">
                    {LOADING_LABEL[resolveMailLanguage()]}
                  </div>
                }
              >
                <MailRoot />
              </Suspense>
            </MailPaneWidthContext.Provider>
          </MailPortalContainerContext.Provider>
        </MailPaneVisibleContext.Provider>
      </MailHostContext.Provider>
    </div>
  );
}
