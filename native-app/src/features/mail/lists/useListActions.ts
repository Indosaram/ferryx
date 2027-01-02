import { useMemo } from "react";
import { Alert } from "react-native";

import { mailError, needsSignIn, useMailStore, type Wire } from "../data";
import { useNotices } from "../reader/Notices";
import { usePorts } from "../reader/ports";
import { listWords as say } from "./words";

type Message = Wire.EmailSummary;
const idsOf = (messages: readonly Message[]) => messages.map(({ id }) => id);

/** What the lists do with one message or with many. Each of them shows at once and is taken back when it fails. */
export function useListActions() {
  const store = useMailStore();
  const notices = useNotices();
  const ports = usePorts();
  return useMemo(() => {
    const { source } = store;

    /** An account that has to sign in again does the work after that. */
    const failed = (messages: readonly Message[], text: string, again: () => Promise<unknown>) => (error: unknown) => {
      const accounts = new Set(messages.map((message) => message.account_id));
      const [account] = accounts;
      if (needsSignIn(error) && account && accounts.size === 1) store.retryAfterSignIn(account, text, again);
      else notices.fail(text);
    };

    const move = (ids: string[], folder: string) => (ids.length === 1 ? source.call("MoveEmail", ids[0]!, folder) : source.call("BatchMove", { email_ids: ids, target_folder_id: folder }));

    /** The archive of each account. Null when one cannot be read. */
    async function archives(messages: readonly Message[]) {
      const accounts = [...new Set(messages.map((message) => message.account_id))];
      try {
        return new Map(
          await Promise.all(
            accounts.map(async (account) => {
              const folders = await source.call("ListFolders", account);
              return [account, folders.find(({ folder_type: type }) => type === "Archive")?.id] as const;
            }),
          ),
        );
      } catch {
        return null;
      }
    }

    async function archive(messages: readonly Message[], text = say.done.archived(messages.length)): Promise<boolean> {
      const folders = await archives(messages);
      if (!folders) {
        notices.fail(say.errors.archive);
        return false;
      }
      const wanted = messages.filter((message) => folders.get(message.account_id) && folders.get(message.account_id) !== message.folder_id);
      if (wanted.length === 0) {
        notices.fail(say.errors.noArchive);
        return false;
      }
      const groups = [...folders].flatMap(([account, folder]) => {
        const ids = idsOf(wanted.filter((message) => message.account_id === account));
        return folder && ids.length > 0 ? [{ ids, folder }] : [];
      });
      const commit = async () => {
        const answers = await Promise.allSettled(groups.map(({ ids, folder }) => move(ids, folder)));
        const refused = answers.find((answer) => answer.status === "rejected");
        if (refused) throw refused.reason;
      };
      notices.undoable({ text, change: { ids: idsOf(wanted), gone: true }, commit, onFailed: failed(wanted, say.errors.archive, commit) });
      return true;
    }

    function remove(messages: readonly Message[]) {
      const ids = idsOf(messages);
      const change = { ids, gone: true };
      const commit = () => (ids.length === 1 ? source.call("DeleteEmail", ids[0]!) : source.call("BatchDelete", { email_ids: ids }));
      const forGood = () => (ids.length === 1 ? source.call("PermanentDeleteEmail", ids[0]!) : source.call("BatchPermanentDelete", { email_ids: ids }));
      const refused = failed(messages, say.errors.delete, commit);
      notices.undoable({
        text: say.done.deleted(ids.length),
        change,
        commit,
        onFailed(error) {
          if (mailError(error).code !== "MAIL_NO_TRASH") return refused(error);
          Alert.alert(say.forGood.title, say.forGood.message(ids.length), [
            { text: say.cancel, style: "cancel" },
            { text: say.forGood.action, style: "destructive", onPress: () => void store.change(change, forGood).catch(failed(messages, say.errors.delete, forGood)) },
          ]);
        },
      });
    }

    const change = (messages: readonly Message[], shown: { read?: boolean; starred?: boolean; gone?: boolean }, work: () => Promise<unknown>) =>
      store.change({ ids: idsOf(messages), ...shown }, work).catch(failed(messages, say.errors.change, work));

    return {
      archive,
      remove,
      moveTo(messages: readonly Message[], folder: Wire.Folder) {
        const ids = idsOf(messages);
        const commit = () => move(ids, folder.id);
        notices.undoable({ text: say.done.moved(ids.length, folder.name), change: { ids, gone: true }, commit, onFailed: failed(messages, say.errors.move, commit) });
      },
      read(messages: readonly Message[], read: boolean) {
        const ids = idsOf(messages.filter((message) => message.is_read !== read));
        if (ids.length === 0) return;
        void change(messages, { read }, () =>
          ids.length === 1 ? source.call(read ? "MarkRead" : "MarkUnread", ids[0]!) : source.call(read ? "BatchMarkRead" : "BatchMarkUnread", { email_ids: ids }),
        );
      },
      /** Stars all of them, unless all are starred already. */
      star(messages: readonly Message[]) {
        const starred = messages.some((message) => !message.is_starred);
        const ids = idsOf(messages.filter((message) => message.is_starred !== starred));
        void change(messages, { starred }, () => (ids.length === 1 ? source.call("ToggleStar", ids[0]!) : source.call("BatchToggleStar", { email_ids: ids })));
      },
      pin: (message: Message, pinned: boolean) =>
        source.call(pinned ? "PinEmail" : "UnpinEmail", message.id).catch((error: unknown) => {
          notices.fail(say.errors.change);
          throw error;
        }),
      async unsnooze(message: Message) {
        const work = () => source.call("UnsnoozeEmail", message.id);
        await store.change({ ids: [message.id], gone: true }, work).then(() => notices.say(say.done.unsnoozed), failed([message], say.errors.change, work));
      },
      async clearReminder(message: Message) {
        await source.call("ClearReminder", message.id).then(() => notices.say(say.done.cleared), failed([message], say.errors.change, () => source.call("ClearReminder", message.id)));
      },
      /** Resolves once the sender is blocked; asks before. */
      block(message: Message, blocked: () => void) {
        const { from_address: address, account_id: account } = message;
        Alert.alert(say.blocking.title(address), say.blocking.message, [
          { text: say.cancel, style: "cancel" },
          {
            text: say.blocking.action,
            style: "destructive",
            onPress: () =>
              void source.call("BlockSender", account, address, true).then(
                () => {
                  notices.say(say.done.blocked(address));
                  blocked();
                },
                () => notices.fail(say.errors.block(address)),
              ),
          },
        ]);
      },
      /** Null while nothing can write mail. */
      answer:
        ports.compose &&
        (async (message: Message, kind: "reply" | "forward") => {
          try {
            const { email } = await source.call("GetEmail", message.id);
            await ports.compose?.(kind === "reply" ? { kind, email, all: false } : { kind, email });
          } catch {
            notices.fail(say.errors.compose);
          }
        }),
    };
  }, [store, notices, ports]);
}
export type ListActions = ReturnType<typeof useListActions>;
