import { useNavigation } from "@react-navigation/native";
import { type ReactNode, useMemo } from "react";

import { useMailRequests, useMailStoreNow, usePhoneMailNow } from "./data";
import type { MailNavigation } from "./lists/params";
import { StoreNotices } from "./lists/StoreNotices";
import { MailNoticeProvider } from "./reader/Notices";
import { type ReaderPorts, ReaderPortsProvider } from "./reader/ports";

/** What every mail screen shares. It stands above the navigator, so that an undo outlives the screen it came from. */
export function MailLayer({ children }: { children: ReactNode }) {
  const navigation = useNavigation<MailNavigation>();
  const store = useMailStoreNow();
  const phone = usePhoneMailNow();
  const ports = useMemo(
    (): ReaderPorts => ({
      snooze: (emailId) => navigation.navigate("MailTime", { kind: "snooze", ids: [emailId] }),
      remind: (emailId) => navigation.navigate("MailTime", { kind: "remind", ids: [emailId] }),
      search: (query) => navigation.navigate("MailSearch", { query }),
      opened(email) {
        if (store && !email.is_read) store.change({ ids: [email.id], read: true }, () => store.source.call("MarkRead", email.id)).catch(() => console.warn("[mail] a message stays unread"));
        return () => undefined;
      },
    }),
    [navigation, store],
  );
  useMailRequests((request) => {
    // What a notice of this phone is about is in the mail of this phone.
    const here = phone?.places.find(({ machine }) => machine === null);
    if (here) phone?.choose(here.id);
    navigation.navigate("Mail");
    if (request.kind === "message") navigation.navigate("MailMessage", { emailId: request.emailId });
  });
  return (
    <MailNoticeProvider>
      <ReaderPortsProvider value={ports}>
        {children}
        <StoreNotices />
      </ReaderPortsProvider>
    </MailNoticeProvider>
  );
}
