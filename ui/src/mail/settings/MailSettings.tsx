import { useEffect, useState } from "react";
import { ArrowLeft } from "lucide-react";

import { cn } from "../common/lib/utils";
import { MailAccountsPane } from "./mail_accounts";
import { MailBehaviorPane } from "./mail_behavior";
import { MailCalendarPane } from "./mail_calendar";
import { MailPane as MailOverviewPane } from "./mail_overview";
import { MailRulesPane } from "./mail_rules";
import { MailSecurityPane } from "./mail_security";
import { MailSignaturesPane } from "./mail_signatures";
import type { PaneDefinition, SettingValue } from "./models";
import { mailSettingsStore } from "./store";
import { ConfirmProvider } from "../app/components/ui/ConfirmDialog";

/** The Mail settings panes, in Maho's order and with its titles. */
export const MAIL_SETTINGS_PANES: readonly PaneDefinition[] = [
  { key: "mail", navTitle: "Mail", title: "Mail" },
  { key: "mail-accounts", navTitle: "Mail accounts", title: "Mail accounts" },
  { key: "mail-signatures", navTitle: "Signatures", title: "Email signatures" },
  { key: "mail-rules", navTitle: "Rules & filters", title: "Mail rules & filters" },
  { key: "mail-calendar", navTitle: "Calendar", title: "Mail calendar settings" },
  { key: "mail-behavior", navTitle: "Mail behavior", title: "Mail behavior & layout" },
  { key: "mail-security", navTitle: "Mail security", title: "PGP & S/MIME security" },
];

/** The settings overlay of the mail pane. */
export function MailSettings({ initialPane, onClose }: { initialPane: string; onClose: () => void }) {
  const [current, setCurrent] = useState(initialPane);
  const [settings, setSettings] = useState<SettingValue[]>([]);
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

  const pane = MAIL_SETTINGS_PANES.find((candidate) => candidate.key === current) ?? MAIL_SETTINGS_PANES[1];
  const store = mailSettingsStore;
  return (
    <ConfirmProvider>
    <div className="absolute inset-0 z-50 flex flex-col bg-background md:flex-row" data-testid="mail-settings" role="dialog" aria-label="Mail settings">
      {/* A phone stacks the sections as one scrolling row above the pane; wider panes keep a sidebar. */}
      <nav
        className="flex shrink-0 gap-0.5 overflow-x-auto border-b border-border p-2 md:w-52 md:flex-col md:overflow-visible md:border-b-0 md:border-r md:p-3"
        aria-label="Mail settings sections"
      >
        <button
          type="button"
          onClick={onClose}
          className="flex shrink-0 items-center gap-2 rounded-md px-2 py-1.5 text-sm text-muted-foreground hover:bg-surface-hover hover:text-foreground pointer-coarse:min-h-11 md:mb-2"
        >
          <ArrowLeft className="size-4" aria-hidden="true" />
          Back to mail
        </button>
        {MAIL_SETTINGS_PANES.map((candidate) => (
          <button
            key={candidate.key}
            type="button"
            aria-current={candidate.key === pane.key ? "page" : undefined}
            onClick={() => setCurrent(candidate.key)}
            className={cn(
              "shrink-0 whitespace-nowrap rounded-md px-2 py-1.5 text-left text-sm pointer-coarse:min-h-11 pointer-coarse:min-w-11",
              candidate.key === pane.key ? "bg-primary/12 text-foreground" : "text-muted-foreground hover:bg-surface-hover hover:text-foreground",
            )}
          >
            {candidate.navTitle}
          </button>
        ))}
      </nav>
      <div className="min-w-0 flex-1 overflow-y-auto">
        {pane.key === "mail" ? <MailOverviewPane pane={pane} settings={settings} store={store} onOpenPane={setCurrent} /> : null}
        {pane.key === "mail-accounts" ? <MailAccountsPane pane={pane} store={store} /> : null}
        {pane.key === "mail-signatures" ? <MailSignaturesPane pane={pane} store={store} /> : null}
        {pane.key === "mail-rules" ? <MailRulesPane pane={pane} store={store} /> : null}
        {pane.key === "mail-calendar" ? <MailCalendarPane pane={pane} store={store} /> : null}
        {pane.key === "mail-behavior" ? <MailBehaviorPane pane={pane} store={store} /> : null}
        {pane.key === "mail-security" ? <MailSecurityPane pane={pane} store={store} /> : null}
      </div>
    </div>
    </ConfirmProvider>
  );
}
