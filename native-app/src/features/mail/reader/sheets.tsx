import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import * as Clipboard from "expo-clipboard";
import { useRef, useState } from "react";
import { Alert, StyleSheet, View } from "react-native";

import { useAccounts, useMailStore, type Wire } from "../data";
import { Button, ErrorNote, Loading, Row, RowGroup, Screen, Sheet, space, SwitchRow, Text, TextField } from "../../../ui";
import { isPotentialIdnHomograph } from "./message";
import { Avatar } from "./MessageCard";
import { useNotices } from "./Notices";
import type { ReaderParams } from "./params";
import { usePorts } from "./ports";
import { useOptional } from "./useLoad";
import { readerWords } from "./words";

type Props<Name extends keyof ReaderParams> = NativeStackScreenProps<ReaderParams, Name>;

export function AddressSheet({ navigation, route: { params } }: Props<"MailAddress">) {
  const { accountId, address, name } = params;
  const say = readerWords.address;
  const { source } = useMailStore();
  const notices = useNotices();
  const ports = usePorts();
  const own = useAccounts().value?.some(({ email }) => email.toLowerCase() === address) ?? false;
  const [contact, setContact] = useOptional<Wire.Contact | "unknown">(
    () => source.call("SearchContacts", accountId, address, 5).then((found) => found.find(({ email }) => email.toLowerCase() === address) ?? "unknown"),
    [source, accountId, address],
  );
  const [saving, setSaving] = useState(false);
  const [problem, setProblem] = useState<string | null>(null);
  const known = contact === "unknown" ? null : contact;

  const leave = (then: () => void) => {
    if (navigation.isFocused()) navigation.goBack();
    then();
  };

  async function toggleVip(on: boolean) {
    if (!known) return;
    setSaving(true);
    setProblem(null);
    setContact({ ...known, is_vip: on });
    try {
      await source.call("ToggleVip", known.id);
    } catch {
      setContact(known);
      setProblem(say.priorityFailed);
    } finally {
      setSaving(false);
    }
  }

  const block = () =>
    Alert.alert(say.blockTitle, say.blockMessage(address), [
      { text: say.cancel, style: "cancel" },
      {
        text: say.block,
        style: "destructive",
        onPress: () =>
          leave(() =>
            notices.undoable({
              text: say.blocked(address),
              commit: () => source.call("BlockSender", accountId, address, true),
              onFailed: () => notices.fail(say.blockFailed(address)),
            }),
          ),
      },
    ]);

  const { compose, search } = ports;
  return (
    <Sheet title={name ?? say.title} onClose={() => navigation.goBack()}>
      <View style={styles.person}>
        <Avatar name={name ?? address} />
        <Text testID="mail-address" selectable color="textSecondary" style={styles.grow}>
          {address}
        </Text>
      </View>
      {isPotentialIdnHomograph(address) ? <ErrorNote message={readerWords.header.lookalikeDetail} /> : null}
      <RowGroup>
        <Row icon="copy" title={say.copy} onPress={() => void Clipboard.setStringAsync(address).then(() => leave(() => notices.say(say.copied)))} />
        {compose ? (
          <Row
            icon="edit"
            title={say.compose}
            onPress={() => leave(() => void Promise.resolve(compose({ kind: "new", accountId, to: address })).catch(() => notices.fail(readerWords.errors.compose)))}
          />
        ) : null}
        {search ? <Row icon="search" title={say.search} onPress={() => leave(() => search(`from:${address}`))} /> : null}
        {own ? null : (
          <SwitchRow
            testID="mail-vip"
            icon="star"
            title={say.priority}
            detail={contact === "unknown" ? say.priorityUnknown : undefined}
            on={known?.is_vip ?? false}
            disabled={!known || saving}
            onChange={(on) => void toggleVip(on)}
          />
        )}
        {own ? null : <Row testID="mail-block" icon="alert" title={say.block} destructive onPress={block} />}
      </RowGroup>
      {problem ? <ErrorNote message={problem} /> : null}
    </Sheet>
  );
}

export function LabelSheet({ navigation, route: { params } }: Props<"MailLabels">) {
  const { emailId, accountId } = params;
  const say = readerWords.labels;
  const { source } = useMailStore();
  const [filter, setFilter] = useState("");
  const [failed, setFailed] = useState(false);
  const [tries, setTries] = useState(0);
  const adding = useRef(false);
  const [labels, , unread] = useOptional(async () => {
    const [all, attached] = await Promise.all([source.call("ListLabels", accountId), source.call("ListEmailLabels", emailId)]);
    return all.filter(({ id }) => !attached.some((label) => label.id === id));
  }, [source, accountId, emailId, tries]);
  const wanted = filter.trim().toLowerCase();
  const found = labels?.filter(({ name }) => name.toLowerCase().includes(wanted));

  async function add(label: Wire.Label) {
    if (adding.current) return;
    adding.current = true;
    setFailed(false);
    try {
      await source.call("AddLabelToEmail", emailId, label.id);
      // The sheet may be closed by now, and the message under it stays open.
      if (navigation.isFocused()) navigation.goBack();
    } catch {
      setFailed(true);
    } finally {
      adding.current = false;
    }
  }

  return (
    <Sheet title={say.add} scrolls onClose={() => navigation.goBack()}>
      <Screen>
        <TextField testID="mail-label-filter" label={say.filter} value={filter} onChangeText={setFilter} autoCapitalize="none" autoCorrect={false} />
        {failed ? <ErrorNote message={say.failed} /> : null}
        {unread ? <ErrorNote message={say.unread} action={{ label: readerWords.retry, onPress: () => setTries(tries + 1) }} /> : !found ? <Loading inline label={say.title} /> : null}
        {found?.length === 0 ? (
          <Text color="textSecondary" style={styles.inset}>
            {wanted ? say.noMatch : say.none}
          </Text>
        ) : null}
        <RowGroup>{found?.map((label) => <Row key={label.id} icon="label" title={label.name} onPress={() => void add(label)} />) ?? []}</RowGroup>
      </Screen>
    </Sheet>
  );
}

const ONE_ADDRESS = /^[^\s@,;<>]+@[^\s@,;<>]+\.[^\s@,;<>]+$/;

export function DelegateSheet({ navigation, route: { params } }: Props<"MailDelegate">) {
  const say = readerWords.delegate;
  const { source } = useMailStore();
  const notices = useNotices();
  const [to, setTo] = useState("");
  const [note, setNote] = useState("");
  const [problem, setProblem] = useState<"address" | "failed" | null>(null);
  const [busy, setBusy] = useState(false);

  async function send() {
    const delegateTo = to.trim();
    if (!ONE_ADDRESS.test(delegateTo)) return setProblem("address");
    setProblem(null);
    setBusy(true);
    try {
      await source.backend("DelegateEmail", { ...params, delegateTo, note: note.trim() });
      if (navigation.isFocused()) navigation.goBack();
      notices.say(say.sent(delegateTo));
    } catch {
      setProblem("failed");
      setBusy(false);
    }
  }

  return (
    <Sheet title={say.title} scrolls onClose={() => navigation.goBack()}>
      <Screen>
        <View style={styles.form}>
          <Text variant="secondary" color="textSecondary" style={styles.inset}>
            {say.intro}
          </Text>
          <TextField
            testID="mail-delegate-to"
            label={say.to}
            error={problem === "address" ? say.toError : undefined}
            value={to}
            onChangeText={setTo}
            autoFocus
            autoCapitalize="none"
            autoCorrect={false}
            keyboardType="email-address"
            inputMode="email"
          />
          <TextField testID="mail-delegate-note" label={say.note} multiline value={note} onChangeText={setNote} />
          {problem === "failed" ? <ErrorNote message={say.failed} /> : null}
          <View style={styles.inset}>
            <Button testID="mail-delegate-send" kind="primary" wide label={say.send} busy={busy} disabled={to.trim() === ""} onPress={() => void send()} />
          </View>
        </View>
      </Screen>
    </Sheet>
  );
}

const styles = StyleSheet.create({
  inset: { paddingHorizontal: space.l, paddingBottom: space.s },
  person: { flexDirection: "row", alignItems: "center", gap: space.m, paddingHorizontal: space.l, paddingBottom: space.s },
  grow: { flex: 1 },
  form: { gap: space.l },
});
