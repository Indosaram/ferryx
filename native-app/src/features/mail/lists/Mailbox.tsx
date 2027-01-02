import { useEffect, useMemo, useState } from "react";
import { View } from "react-native";

import { EmptyState, ErrorNote, Loading, space } from "../../../ui";
import { usePhoneData } from "../../account/AccountProvider";
import { LostSignIn } from "../accounts/MailGate";
import { MailHealthNote } from "../accounts/MailHealthNote";
import { SignInNeeded } from "../accounts/SignInNeeded";
import { useAccounts, useMailStore, useMessages } from "../data";
import { Messages } from "./Messages";
import type { OpenMailbox } from "./params";
import { Screening } from "./Screening";
import { listWords as say } from "./words";

export const INBOX: OpenMailbox = { mailbox: { kind: "unified", folderType: "Inbox" }, title: say.inbox };

/** The chosen mailbox, or the inbox when its account is gone or belongs to another place. */
export function useOpenMailbox(chosen: OpenMailbox | undefined): OpenMailbox {
  const accounts = useAccounts().value;
  const box = chosen?.mailbox;
  const account = box && (box.kind === "search" ? box.query.account_id : box.kind === "unified" ? undefined : box.accountId);
  return chosen && (account === undefined || accounts?.some(({ id }) => id === account)) ? chosen : INBOX;
}

export function Mailbox({ open: { mailbox, title } }: { open: OpenMailbox }) {
  const store = useMailStore();
  const { value, error, reading, refresh, loadMore } = useMessages(mailbox);
  const smart = usePhoneData((data) => data.preference("mailInboxMode")) === "smart";
  const [pulling, setPulling] = useState(false);
  const [loadingMore, setLoadingMore] = useState(false);
  const [problem, setProblem] = useState<"sync" | "more" | null>(null);
  const inbox = mailbox.kind === "unified" && mailbox.folderType === "Inbox";

  useEffect(
    () =>
      store.onNotice((notice) => {
        if (notice.kind === "syncFailed") setProblem("sync");
      }),
    [store],
  );

  const sync = async () => {
    setPulling(true);
    setProblem(null);
    try {
      await store.sync(mailbox.kind === "folder" ? mailbox.accountId : undefined);
      await refresh();
    } catch {
      setProblem("sync");
    } finally {
      setPulling(false);
    }
  };
  const more = async () => {
    if (!value?.hasMore || loadingMore) return;
    setLoadingMore(true);
    try {
      await loadMore();
    } catch {
      setProblem("more");
    } finally {
      setLoadingMore(false);
    }
  };
  const messages = useMemo(() => value?.messages ?? [], [value]);

  if (!value) {
    if (!error) return <Loading label={say.loading} />;
    return <EmptyState title={say.failed} action={{ label: say.retry, onPress: () => void refresh() }} />;
  }
  const note = problem === "sync" ? { message: say.syncFailed, again: sync } : problem === "more" ? { message: say.moreFailed, again: more } : error ? { message: say.failed, again: refresh } : null;
  return (
    <Messages
      testID="mailbox"
      messages={messages}
      mailbox={mailbox}
      sections={inbox && smart}
      refreshing={pulling}
      onRefresh={() => void sync()}
      onEnd={() => void more()}
      loadingMore={loadingMore}
      reread={refresh}
      header={
        <View style={{ gap: space.s }}>
          <MailHealthNote />
          <LostSignIn />
          <SignInNeeded />
          {note ? <ErrorNote message={note.message} action={{ label: say.retry, onPress: () => void note.again() }} /> : null}
          {inbox ? <Screening /> : null}
        </View>
      }
      empty={reading && messages.length === 0 && pulling ? <Loading label={say.loading} inline /> : <EmptyState title={inbox ? say.caughtUp : say.empty(title)} message={inbox ? say.caughtUpDetail : undefined} />}
    />
  );
}
