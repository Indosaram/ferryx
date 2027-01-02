import { useNavigation } from "@react-navigation/native";
import { useEffect } from "react";

import { type MailNotice, useMailStoreNow } from "../data";
import { type Notices, useNotices } from "../reader/Notices";
import type { MailNavigation } from "./params";

/** What the engine reports by itself, in words. */
const words = {
  back: "A snoozed message is back",
  reminder: "You asked to be reminded of a message",
  open: "Open",
  refused: (count: number) => (count === 1 ? "The mail server refused a change, so it was taken back." : `The mail server refused ${count} changes, so they were taken back.`),
  queued: (count: number) => (count === 1 ? "1 message waits for the network" : `${count} messages wait for the network`),
  flushed: (count: number) => (count === 1 ? "The waiting message was sent" : `${count} waiting messages were sent`),
  unsent: "A waiting message could not be sent. It is still in the outbox.",
  scheduled: {
    sent: "A scheduled message was sent",
    failed: "A scheduled message could not be sent.",
    uncertain: "The mail server did not confirm a scheduled message. Look in Sent before you send it again.",
  },
  agent: { queued: "An agent is about to send mail", sent: "An agent sent mail", cancelled: "The mail of an agent was stopped", failed: "The mail of an agent could not be sent." },
  retried: "The change was saved after signing in",
};

function tell(notice: MailNotice, notices: Notices, open: (emailId: string) => void) {
  switch (notice.kind) {
    case "snoozeReturned":
    case "reminder":
      return notices.say(notice.kind === "reminder" ? words.reminder : words.back, { label: words.open, onPress: () => open(notice.emailId) });
    case "changeRefused":
      return notices.fail(words.refused(notice.count));
    case "outbox":
      return notice.state === "failed" ? notices.fail(words.unsent) : notices.say(words[notice.state](notice.count));
    case "scheduled":
      return notice.state === "sent" ? notices.say(words.scheduled.sent) : notices.fail(words.scheduled[notice.state]);
    case "agentSend":
      return notice.state === "failed" ? notices.fail(words.agent.failed) : notices.say(words.agent[notice.state]);
    case "retried":
      return notice.ok ? notices.say(words.retried) : notices.fail(notice.label);
    // The mailbox shows these above its messages.
    case "syncFailed":
    case "accountFailed":
  }
}

export function StoreNotices() {
  const store = useMailStoreNow();
  const notices = useNotices();
  const navigation = useNavigation<MailNavigation>();
  useEffect(() => store?.onNotice((notice) => tell(notice, notices, (emailId) => navigation.navigate("MailMessage", { emailId }))), [store, notices, navigation]);
  return null;
}
