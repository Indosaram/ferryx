import { Alert } from "react-native";
import { useEffect, useRef, useState } from "react";

import { askOffline, printPage } from "../../../../modules/ferryx-mail-webview";
import { mailError, useMailStore, type Wire } from "../data";
import { parseAddressList } from "./message";
import { useNotices } from "./Notices";
import { type ComposeStart, usePorts } from "./ports";
import { readerWords as say } from "./words";

/** What every message of a conversation offers. */
export function useReplies() {
  const store = useMailStore();
  const notices = useNotices();
  const { compose } = usePorts();
  return {
    star: (message: Pick<Wire.Email, "id" | "is_starred">) =>
      void store
        .change({ ids: [message.id], starred: !message.is_starred }, () => store.source.call("ToggleStar", message.id))
        .catch(() => notices.fail(say.errors.star)),
    compose:
      compose &&
      (async (start: ComposeStart) => {
        try {
          await compose(start);
        } catch {
          notices.fail(say.errors.compose);
        }
      }),
  };
}

/** Everything a button of the open message does. `onLeave` closes the message that went away. */
export function useMessageActions(email: Wire.Email, { pinned: pinnedBefore, onLeave }: { pinned: boolean; onLeave: () => void }) {
  const store = useMailStore();
  const { source } = store;
  const notices = useNotices();
  const replies = useReplies();
  const [muted, setMuted] = useState(false);
  const [pinnedHere, setPinned] = useState<boolean | null>(null);
  const pinned = pinnedHere ?? pinnedBefore;
  const { id, account_id: accountId, message_id: messageId } = email;

  useEffect(() => {
    if (!messageId) return;
    let current = true;
    // Without an answer the button offers to mute, which is right for nearly every conversation.
    source.call("IsThreadMuted", accountId, messageId).then(
      (answer) => current && setMuted(answer),
      () => undefined,
    );
    return () => {
      current = false;
    };
  }, [source, accountId, messageId]);

  const attempt = (work: Promise<unknown>, failed: string) => void work.catch(() => notices.fail(failed));

  const archiving = useRef(false);
  async function archive() {
    if (archiving.current) return;
    archiving.current = true;
    const folder = await source
      .call("ListFolders", accountId)
      .then((folders) => folders.find(({ folder_type: type }) => type === "Archive"))
      .catch(() => null);
    archiving.current = false;
    if (!folder) return notices.fail(folder === null ? say.errors.archive : say.errors.noArchive);
    notices.undoable({
      text: say.done.archived,
      change: { ids: [id], gone: true },
      commit: () => source.call("MoveEmail", id, folder.id),
      onFailed: () => notices.fail(say.errors.archive),
    });
    onLeave();
  }

  function remove() {
    notices.undoable({
      text: say.done.deleted,
      change: { ids: [id], gone: true },
      commit: () => source.call("DeleteEmail", id),
      onFailed(error) {
        if (mailError(error).code !== "MAIL_NO_TRASH") return notices.fail(say.errors.delete);
        Alert.alert(say.forGood.title, say.forGood.message, [
          { text: say.forGood.cancel, style: "cancel" },
          {
            text: say.forGood.action,
            style: "destructive",
            onPress: () => attempt(store.change({ ids: [id], gone: true }, () => source.call("PermanentDeleteEmail", id)), say.errors.delete),
          },
        ]);
      },
    });
    onLeave();
  }

  async function pin() {
    await source.call(pinned ? "UnpinEmail" : "PinEmail", id);
    setPinned(!pinned);
  }

  async function mute() {
    await source.call(muted ? "UnmuteThread" : "MuteThread", accountId, messageId);
    setMuted(!muted);
    notices.say(muted ? say.done.unmuted : say.done.muted);
  }

  async function print() {
    const fields: [string, string][] = [
      ["From", email.from_name ? `${email.from_name} <${email.from_address}>` : email.from_address],
      [say.header.to, parseAddressList(email.to_addresses).join(", ")],
      ...(email.cc_addresses ? [[say.header.cc, parseAddressList(email.cc_addresses).join(", ")] as [string, string]] : []),
      ["Date", new Date(email.date).toLocaleString()],
    ];
    const { html } = await askOffline({ kind: "print", subject: email.subject, fields, html: email.body_html, text: email.body_text ?? email.snippet });
    await printPage(html, email.subject || say.title);
  }

  return {
    ...replies,
    muted,
    pinned,
    archive: () => void archive(),
    remove,
    /** Closes the message, which would be marked read again otherwise. */
    markUnread() {
      attempt(store.change({ ids: [id], read: false }, () => source.call("MarkUnread", id)), say.errors.unread);
      onLeave();
    },
    pin: () => attempt(pin(), say.errors.pin),
    mute: messageId ? () => attempt(mute(), say.errors.mute) : undefined,
    print: () => attempt(print(), say.errors.print),
  };
}
export type MessageActions = ReturnType<typeof useMessageActions>;
