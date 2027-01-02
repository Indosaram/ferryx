import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useEffect, useState } from "react";
import { View } from "react-native";

import { ErrorNote, type IconName, Loading, Row, RowGroup, Screen, space } from "../../../ui";
import { type Mailbox, useAccounts, useFolders, useMailStore, useUnread, type Wire } from "../data";
import { scheduledWords } from "../compose/words";
import { useNotices } from "../reader/Notices";
import { INBOX } from "./Mailbox";
import type { MailParams } from "./params";
import { listWords } from "./words";

const say = listWords.boxes;
const unread = (count: number) => (count > 99 ? "99+" : count > 0 ? String(count) : undefined);

const ICONS: Record<Wire.FolderType, IconName> = { Inbox: "mail", Sent: "send", Drafts: "edit", Archive: "archive", Trash: "delete", Spam: "alert", Custom: "folder" };
const COMMON: { title: string; icon: IconName; mailbox: Mailbox }[] = [
  ...(["Sent", "Drafts", "Archive", "Spam", "Trash"] as const).map((folderType) => ({ title: say[folderType], icon: ICONS[folderType], mailbox: { kind: "unified", folderType } as const })),
];
const VIEWS: typeof COMMON = [
  { title: say.starred, icon: "star", mailbox: { kind: "search", query: { query: "", is_starred: true } } },
  { title: say.snoozed, icon: "snooze", mailbox: { kind: "snoozed" } },
  { title: say.pinned, icon: "pin", mailbox: { kind: "pinned" } },
  { title: say.reminders, icon: "alarm", mailbox: { kind: "reminders" } },
];
const CATEGORIES: typeof COMMON = (["personal", "notification", "newsletter", "promotion"] as const).map((category) => ({
  title: listWords.sections[category],
  icon: "label",
  mailbox: { kind: "category", category },
}));

/** Every mailbox there is: those of all accounts together, then the folders of each. */
export function FoldersScreen({ navigation }: NativeStackScreenProps<MailParams, "MailFolders">) {
  const accounts = useAccounts().value;
  const waiting = useUnread();
  const open = (title: string, mailbox: Mailbox) => navigation.popTo("Mail", { open: { title, mailbox } });
  const rows = (boxes: typeof COMMON) => boxes.map(({ title, icon, mailbox }) => <Row key={title} testID={`mailbox-${title}`} icon={icon} title={title} onPress={() => open(title, mailbox)} />);
  return (
    <Screen testID="mail-folders">
      <View style={{ gap: space.l }}>
        <RowGroup>
          <Row testID="mailbox-Inbox" icon="mail" title={accounts && accounts.length > 1 ? listWords.allInboxes : say.Inbox} value={unread(waiting)} onPress={() => open(INBOX.title, INBOX.mailbox)} />
          {rows(COMMON)}
        </RowGroup>
        <RowGroup title={say.views}>
          {rows(VIEWS)}
          <Row testID="mailbox-scheduled" icon="clock" title={scheduledWords.title} opens onPress={() => navigation.navigate("MailScheduled")} />
        </RowGroup>
        <RowGroup title={say.categories}>{rows(CATEGORIES)}</RowGroup>
        <SavedSearches onOpen={(query) => navigation.replace("MailSearch", { query })} />
        {accounts?.map((account) => <AccountFolders key={account.id} account={account} alone={accounts.length === 1} onOpen={open} />)}
      </View>
    </Screen>
  );
}

const ORDER: readonly Wire.FolderType[] = ["Inbox", "Sent", "Drafts", "Archive", "Spam", "Trash", "Custom"];

/** With one account its common folders are in the list above already. */
function AccountFolders({ account, alone, onOpen }: { account: Wire.AccountSummary; alone: boolean; onOpen: (title: string, mailbox: Mailbox) => void }) {
  const { value, error, refresh } = useFolders(account.id);
  if (!value) {
    return error ? <ErrorNote message={say.foldersFailed(account.email)} action={{ label: listWords.retry, onPress: () => void refresh() }} /> : <Loading inline label={listWords.folders} />;
  }
  const folders = value
    .filter(({ folder_type: type }) => !alone || type === "Custom")
    .sort((a, b) => ORDER.indexOf(a.folder_type) - ORDER.indexOf(b.folder_type) || a.path.localeCompare(b.path));
  if (folders.length === 0) return null;
  return (
    <RowGroup title={alone ? say.own : account.email}>
      {folders.map((folder) => (
        <Row
          key={folder.id}
          testID={`folder-${folder.id}`}
          icon={ICONS[folder.folder_type]}
          title={folder.folder_type === "Custom" ? folder.name : say[folder.folder_type]}
          value={unread(folder.unread_count)}
          onPress={() => onOpen(folder.folder_type === "Custom" ? folder.name : say[folder.folder_type], { kind: "folder", accountId: account.id, folderId: folder.id })}
        />
      ))}
    </RowGroup>
  );
}

function SavedSearches({ onOpen }: { onOpen: (query: string) => void }) {
  const { source } = useMailStore();
  const notices = useNotices();
  const [searches, setSearches] = useState<readonly Wire.SavedSearch[]>([]);
  useEffect(() => {
    source.call("ListSavedSearches", "").then(setSearches, () => undefined);
  }, [source]);
  if (searches.length === 0) return null;
  const remove = (search: Wire.SavedSearch) => {
    const before = searches;
    setSearches(before.filter(({ id }) => id !== search.id));
    source.call("DeleteSavedSearch", search.id).then(
      () => notices.say(listWords.find.savedDeleted),
      () => {
        setSearches(before);
        notices.fail(listWords.find.deleteFailed);
      },
    );
  };
  return (
    <RowGroup title={say.saved}>
      {searches.map((search) => (
        <Row
          key={search.id}
          icon="bookmark"
          title={search.name}
          detail={search.query}
          onPress={() => onOpen(search.query)}
          menu={[{ label: listWords.find.deleteSaved(search.name), icon: "delete", destructive: true, onSelect: () => remove(search) }]}
        />
      ))}
    </RowGroup>
  );
}

/** Chooses the folder that messages of one account move to. */
export function MoveScreen({ navigation, route: { params } }: NativeStackScreenProps<MailParams, "MailMove">) {
  const store = useMailStore();
  const notices = useNotices();
  const { value, error, refresh } = useFolders(params.accountId);
  const words = listWords;
  if (!value) {
    return error ? <ErrorNote message={words.failed} action={{ label: words.retry, onPress: () => void refresh() }} /> : <Loading label={words.folders} />;
  }
  const move = (folder: Wire.Folder) => {
    const ids = [...params.ids];
    notices.undoable({
      text: words.done.moved(ids.length, folder.name),
      change: { ids, gone: true },
      commit: () => (ids.length === 1 ? store.source.call("MoveEmail", ids[0]!, folder.id) : store.source.call("BatchMove", { email_ids: ids, target_folder_id: folder.id })),
      onFailed: () => notices.fail(words.errors.move),
    });
    navigation.goBack();
  };
  return (
    <Screen testID="mail-move">
      <RowGroup>
        {value
          .filter(({ folder_type: type }) => type !== "Drafts")
          .sort((a, b) => ORDER.indexOf(a.folder_type) - ORDER.indexOf(b.folder_type) || a.path.localeCompare(b.path))
          .map((folder) => (
            <Row key={folder.id} icon={ICONS[folder.folder_type]} title={folder.name} onPress={() => move(folder)} />
          ))}
      </RowGroup>
    </Screen>
  );
}
