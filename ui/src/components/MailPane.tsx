import { lazy, Suspense, useEffect, useState } from "react";

// The mail client is large (editor, calendar, crypto UI); it loads the first time a mail pane is shown.
const MailRoot = lazy(() => import("../mail/app/app").then((module) => ({ default: module.MailRoot })));
const MailSettings = lazy(() => import("../mail/settings/MailSettings").then((module) => ({ default: module.MailSettings })));

/** Pane keys the client sends with `ferryx:mail-open-settings`, mapped onto the settings panes. */
function settingsPaneFor(requested: unknown): string {
  if (requested === "mail-ai" || requested === "behavior") return "mail-behavior";
  return typeof requested === "string" && requested.startsWith("mail") ? requested : "mail-accounts";
}

interface MailPaneProps {
  /** False while the pane's tab is hidden; the client stays mounted so drafts and scroll survive. */
  readonly visible: boolean;
}

/** One pane holding the whole mail client: every account, served by the daemon-owned backend. */
export function MailPane({ visible }: MailPaneProps) {
  const [settingsPane, setSettingsPane] = useState<string | null>(null);

  // The client asks for its settings by event (Maho navigated to chrome://maho-settings).
  useEffect(() => {
    const open = (event: Event) => {
      const pane = (event as CustomEvent<{ pane?: unknown }>).detail?.pane;
      setSettingsPane(settingsPaneFor(pane));
    };
    window.addEventListener("ferryx:mail-open-settings", open);
    return () => window.removeEventListener("ferryx:mail-open-settings", open);
  }, []);

  return (
    <div
      className="mail-root relative h-full w-full overflow-hidden bg-background text-foreground"
      data-testid="mail-pane"
      hidden={!visible}
    >
      <Suspense fallback={<div className="p-6 text-sm text-muted-foreground">Loading mail…</div>}>
        <MailRoot />
        {settingsPane ? <MailSettings initialPane={settingsPane} onClose={() => setSettingsPane(null)} /> : null}
      </Suspense>
    </div>
  );
}
