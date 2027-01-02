import { useNavigation } from "@react-navigation/native";
import { type ReactNode, useEffect, useMemo, useState } from "react";

import { ComposeLayer, type Compositions } from "./compose/ComposeLayer";
import type { Opening } from "./compose/composition";
import { useMailRequests, useMailStoreNow, usePhoneMailNow } from "./data";
import type { MailNavigation } from "./lists/params";
import { StoreNotices } from "./lists/StoreNotices";
import { MailNoticeProvider } from "./reader/Notices";
import { type ReaderPorts, ReaderPortsProvider } from "./reader/ports";

/** What every mail screen shares. It stands above the navigator, so that an undo outlives the screen it came from. */
export function MailLayer({ children }: { children: ReactNode }) {
  return (
    <MailNoticeProvider>
      <ComposeLayer>{(compositions) => <Ports compositions={compositions}>{children}</Ports>}</ComposeLayer>
    </MailNoticeProvider>
  );
}

function Ports({ compositions, children }: { compositions: Compositions | null; children: ReactNode }) {
  const navigation = useNavigation<MailNavigation>();
  const store = useMailStoreNow();
  const ports = useMemo(
    (): ReaderPorts => ({
      compose: (start) => compositions?.write(start),
      openDraft: (emailId) => compositions?.write({ kind: "draft", emailId }),
      send: async (request) => compositions?.queue(request),
      snooze: (emailId) => navigation.navigate("MailTime", { kind: "snooze", ids: [emailId] }),
      remind: (emailId) => navigation.navigate("MailTime", { kind: "remind", ids: [emailId] }),
      search: (query) => navigation.navigate("MailSearch", { query }),
      opened(email) {
        if (store && !email.is_read) store.change({ ids: [email.id], read: true }, () => store.source.call("MarkRead", email.id)).catch(() => console.warn("[mail] a message stays unread"));
        return () => undefined;
      },
    }),
    [navigation, store, compositions],
  );
  return (
    <ReaderPortsProvider value={ports}>
      {children}
      <StoreNotices />
      <Requests compositions={compositions} />
    </ReaderPortsProvider>
  );
}

/** What was asked for outside of mail is for the mail of this phone, and waits until that is there. */
function Requests({ compositions }: { compositions: Compositions | null }) {
  const navigation = useNavigation<MailNavigation>();
  const phone = usePhoneMailNow();
  const [shared, setShared] = useState<readonly Opening[]>([]);
  useMailRequests((request) => {
    const here = phone?.places.find(({ machine }) => machine === null);
    if (here) phone?.choose(here.id);
    navigation.navigate("Mail");
    if (request.kind === "message") navigation.navigate("MailMessage", { emailId: request.emailId });
    if (request.kind === "scheduled") navigation.navigate("MailScheduled", { id: request.id });
    if (request.kind === "compose") setShared((waiting) => [...waiting, { kind: "shared", inbound: request.inbound }]);
  });
  useEffect(() => {
    if (!compositions?.ofPhone || shared.length === 0) return;
    setShared([]);
    for (const opening of shared) compositions.write(opening);
  }, [compositions, shared]);
  return null;
}
