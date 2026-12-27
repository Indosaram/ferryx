import { useEffect, useRef, useState, type KeyboardEvent } from "react";
import { ArrowLeft } from "lucide-react";
import { useTranslation } from "react-i18next";

import { cn } from "../common/lib/utils";
import { MailAccountsPane } from "./mail_accounts";
import { MailAlertsPane } from "./mail_alerts";
import { MailBehaviorPane } from "./mail_behavior";
import { MailCalendarPane } from "./mail_calendar";
import { MailPane as MailOverviewPane } from "./mail_overview";
import { MailRulesPane } from "./mail_rules";
import { MailSecurityPane } from "./mail_security";
import { MailSignaturesPane } from "./mail_signatures";
import { MailSyncPane } from "./mail_sync";
import type { PaneDefinition, SettingValue } from "./models";
import { mailSettingsStore } from "./store";
import type { MailAlertsApi } from "../mailAlerts";
import { getMailTransport, type MailTransport } from "../shellTransport";
import { ConfirmProvider } from "../app/components/ui/ConfirmDialog";
import { useBackDismiss, useBackDismissEnabled } from "../app/hooks/useBackDismiss";
import { useFocusTrap } from "../app/hooks/useFocusTrap";
import { useMailPaneWidth } from "../app/pane_width";

/** Below this pane width the sections stack above the content (the pane's width, not the window's). */
const SETTINGS_SIDEBAR_MIN_WIDTH = 768;

function useViewportAtLeast(px: number): boolean {
  const query = `(min-width: ${px}px)`;
  const [matches, setMatches] = useState(() => typeof window !== "undefined" && window.matchMedia?.(query).matches === true);
  useEffect(() => {
    const list = window.matchMedia?.(query);
    if (!list) return;
    const update = () => setMatches(list.matches);
    list.addEventListener("change", update);
    return () => list.removeEventListener("change", update);
  }, [query]);
  return matches;
}

/** The Mail settings panes, in Maho's order and with its titles. */
export const MAIL_SETTINGS_PANES: readonly PaneDefinition[] = [
  { key: "mail", navTitle: "Mail", title: "Mail" },
  { key: "mail-accounts", navTitle: "Mail accounts", title: "Mail accounts" },
  { key: "mail-alerts", navTitle: "Alerts", title: "New mail alerts" },
  { key: "mail-sync", navTitle: "Sync", title: "Sync between devices" },
  { key: "mail-signatures", navTitle: "Signatures", title: "Email signatures" },
  { key: "mail-rules", navTitle: "Rules & filters", title: "Mail rules & filters" },
  { key: "mail-calendar", navTitle: "Calendar", title: "Mail calendar settings" },
  { key: "mail-behavior", navTitle: "Mail behavior", title: "Mail behavior & layout" },
  { key: "mail-security", navTitle: "Mail security", title: "PGP & S/MIME security" },
];

/** The settings overlay of the mail pane. */
export function MailSettings({ initialPane, onClose }: { initialPane: string; onClose: () => void }) {
  const [current, setCurrent] = useState(initialPane);
  // Only the phone's own engine has alert settings. Read once: the source cannot change under us.
  const [alerts] = useState(() => (getMailTransport() as MailTransport & { readonly alerts?: MailAlertsApi }).alerts);
  // Null until the first read: the Mail pane shows its loading state rather than "Mail is off".
  const [settings, setSettings] = useState<SettingValue[] | null>(null);
  useEffect(() => setCurrent(initialPane), [initialPane]);
  useEffect(() => {
    let active = true;
    void mailSettingsStore.readSettings().then((rows) => {
      if (active) setSettings(rows);
    });
    return () => {
      active = false;
    };
  }, [current]);
  // A saved switch updates the rows the panes read, so the control moves without a pane change.
  const handleSettingSaved = (key: string, value: string) => {
    setSettings((rows) => (rows ?? []).filter((row) => row.key !== key).concat({ key, value }));
  };
  // On a phone, the back gesture closes settings instead of leaving Mail.
  useBackDismiss(true, onClose, useBackDismissEnabled());

  const { t } = useTranslation();
  // Titles are translated at render; the English in MAIL_SETTINGS_PANES is the fallback.
  const [syncs] = useState(() => getMailTransport().kind !== "remote");
  const panes = MAIL_SETTINGS_PANES.filter((candidate) => (alerts || candidate.key !== "mail-alerts") && (syncs || candidate.key !== "mail-sync")).map((candidate) => ({
    ...candidate,
    navTitle: t(`mailSettings.panes.${candidate.key}.navTitle`, { defaultValue: candidate.navTitle }),
    title: t(`mailSettings.panes.${candidate.key}.title`, { defaultValue: candidate.title }),
  }));
  const pane = panes.find((candidate) => candidate.key === current) ?? panes[1];
  const store = mailSettingsStore;

  // A modal over the mail pane: focus moves in, stays in (Tab wraps) and returns on close;
  // Escape closes it unless a dialog inside it (a confirm) took the key.
  const overlayRef = useRef<HTMLDivElement>(null);
  useFocusTrap(overlayRef, true);
  const handleKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    if (event.key !== "Escape" || event.defaultPrevented) return;
    if (!(event.target instanceof Node) || !overlayRef.current?.contains(event.target)) return;
    event.preventDefault();
    onClose();
  };

  // Layout follows the mail pane's width (one split among others), the window only outside a pane.
  const paneWidth = useMailPaneWidth();
  const viewportWide = useViewportAtLeast(SETTINGS_SIDEBAR_MIN_WIDTH);
  const wide = paneWidth === null ? viewportWide : paneWidth >= SETTINGS_SIDEBAR_MIN_WIDTH;
  return (
    <ConfirmProvider>
    <div
      ref={overlayRef}
      className={cn("absolute inset-0 z-50 flex bg-background", wide ? "flex-row" : "flex-col")}
      data-testid="mail-settings"
      role="dialog"
      aria-modal="true"
      aria-label={t("mailSettings.dialogLabel")}
      onKeyDown={handleKeyDown}
    >
      {/* A narrow pane stacks the sections as one scrolling row above the content; wider panes keep a sidebar. */}
      <nav
        className={cn(
          "flex shrink-0 gap-0.5",
          wide ? "w-52 flex-col overflow-visible border-r border-border p-3" : "overflow-x-auto border-b border-border p-2",
        )}
        style={
          wide
            ? { paddingTop: "calc(0.75rem + var(--mail-traffic-light-top-clearance, 0px))" }
            : { paddingLeft: "calc(0.5rem + var(--mail-traffic-light-clearance, 0px))" }
        }
        aria-label={t("mailSettings.sectionsLabel")}
      >
        <button
          type="button"
          onClick={onClose}
          className={cn("flex shrink-0 items-center gap-2 rounded-md px-2 py-1.5 text-sm text-muted-foreground hover:bg-surface-hover hover:text-foreground pointer-coarse:min-h-11", wide && "mb-2")}
        >
          <ArrowLeft className="size-4" aria-hidden="true" />
          {t("mailSettings.backToMail")}
        </button>
        {panes.map((candidate) => (
          <button
            key={candidate.key}
            type="button"
            aria-current={candidate.key === pane.key ? "page" : undefined}
            onClick={() => setCurrent(candidate.key)}
            className={cn(
              "shrink-0 whitespace-nowrap rounded-md px-2 py-1.5 text-left text-sm pointer-coarse:min-h-11 pointer-coarse:min-w-11",
              candidate.key === pane.key ? "bg-accent text-foreground" : "text-muted-foreground hover:bg-surface-hover hover:text-foreground",
            )}
          >
            {candidate.navTitle}
          </button>
        ))}
      </nav>
      <div className="min-w-0 flex-1 overflow-y-auto">
        {pane.key === "mail" ? <MailOverviewPane pane={pane} settings={settings} store={store} onOpenPane={setCurrent} onSettingSaved={handleSettingSaved} /> : null}
        {pane.key === "mail-accounts" ? <MailAccountsPane pane={pane} store={store} /> : null}
        {pane.key === "mail-alerts" && alerts ? <MailAlertsPane pane={pane} api={alerts} /> : null}
        {pane.key === "mail-sync" ? <MailSyncPane pane={pane} /> : null}
        {pane.key === "mail-signatures" ? <MailSignaturesPane pane={pane} store={store} /> : null}
        {pane.key === "mail-rules" ? <MailRulesPane pane={pane} store={store} /> : null}
        {pane.key === "mail-calendar" ? <MailCalendarPane pane={pane} store={store} /> : null}
        {pane.key === "mail-behavior" ? <MailBehaviorPane pane={pane} store={store} onOpenPane={setCurrent} /> : null}
        {pane.key === "mail-security" ? <MailSecurityPane pane={pane} store={store} /> : null}
      </div>
    </div>
    </ConfirmProvider>
  );
}
