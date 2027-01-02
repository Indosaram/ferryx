import type { NativeStackNavigationProp } from "@react-navigation/native-stack";

import type { Mailbox } from "../data";
import type { MailAccountParams } from "../accounts/screens";
import type { CalendarParams } from "../calendar/params";
import type { ReaderParams } from "../reader/params";
import type { SettingsParams } from "../settings/params";

/** A mailbox with the name it has on the screen. */
export type OpenMailbox = { mailbox: Mailbox; title: string };

export type ListParams = {
  MailFolders: undefined;
  MailAccounts: undefined;
  MailSearch: { query?: string; scope?: OpenMailbox } | undefined;
  /** Puts messages off: they leave the list until then, or only remind. */
  MailTime: { kind: "snooze" | "remind"; ids: readonly string[] };
  /** `id` names a message of the `ComposeLayer`. */
  MailCompose: { id: string };
  MailComposeTime: { id: string };
  MailComposeLink: { id: string; href: string | null };
  MailComposeTemplate: { id: string };
  /** `id` stands out: its notice was tapped. */
  MailScheduled: { id: string } | undefined;
  MailScheduledTime: { id: string };
  MailMove: { ids: readonly string[]; accountId: string };
};

export type MailParams = MailAccountParams & ReaderParams & ListParams & CalendarParams & SettingsParams;
export type MailNavigation = NativeStackNavigationProp<MailParams>;
