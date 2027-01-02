import { useNavigation } from "@react-navigation/native";
import { useCallback, useEffect, useState } from "react";
import { StyleSheet, View } from "react-native";

import { Button, Row, RowGroup, space } from "../../../ui";
import { useAccounts, useMailStore, type Wire } from "../data";
import { useNotices } from "../reader/Notices";
import type { MailNavigation } from "./params";
import { listWords } from "./words";

const keyOf = (sender: Wire.ScreenedSender) => `${sender.account_id}/${sender.sender_email}`;

/** New senders whose mail waits until the person lets them in. */
export function Screening() {
  const store = useMailStore();
  const navigation = useNavigation<MailNavigation>();
  const notices = useNotices();
  const accounts = useAccounts().value;
  const [senders, setSenders] = useState<readonly Wire.ScreenedSender[]>([]);
  const [open, setOpen] = useState(false);
  const [busy, setBusy] = useState<string | null>(null);
  const say = listWords.screening;

  const read = useCallback(async () => {
    const answers = await Promise.allSettled((accounts ?? []).map(({ id }) => store.source.call("ListGatekeeperPending", id)));
    // An account that does not answer keeps nobody from deciding about the others.
    if (answers.some(({ status }) => status === "fulfilled")) setSenders(answers.flatMap((answer) => (answer.status === "fulfilled" ? answer.value : [])));
  }, [store, accounts]);
  useEffect(() => void read(), [read]);
  useEffect(() => store.onEvent((event) => void (event.kind === "gatekeeperPending" && read())), [store, read]);

  const decide = async (sender: Wire.ScreenedSender, accept: boolean) => {
    const { account_id: account, sender_email: address } = sender;
    setBusy(keyOf(sender));
    try {
      await (accept ? store.source.call("ApproveSender", account, address) : store.source.call("BlockSender", account, address, true));
      setSenders((now) => now.filter((one) => keyOf(one) !== keyOf(sender)));
      notices.say(accept ? say.accepted(address) : listWords.done.blocked(address));
    } catch {
      notices.fail(say.failed);
    } finally {
      setBusy(null);
    }
  };

  if (senders.length === 0) return null;
  return (
    <RowGroup>
      <Row testID="mail-screening" icon="person" title={say.title(senders.length)} detail={say.detail} onPress={() => setOpen(!open)} />
      {open
        ? senders.map((sender) => {
            const email = sender.latest_email_id ?? sender.first_email_id;
            const waiting = busy !== null;
            return (
              <View key={keyOf(sender)}>
                <Row
                  title={sender.sender_name || sender.sender_email}
                  detail={sender.latest_subject || sender.sender_email}
                  value={sender.email_count > 1 ? String(sender.email_count) : undefined}
                  onPress={email ? () => navigation.navigate("MailMessage", { emailId: email }) : undefined}
                />
                <View style={styles.buttons}>
                  <Button label={say.accept} disabled={waiting} onPress={() => void decide(sender, true)} />
                  <Button kind="plain" label={say.block} disabled={waiting} onPress={() => void decide(sender, false)} />
                </View>
              </View>
            );
          })
        : null}
    </RowGroup>
  );
}

const styles = StyleSheet.create({ buttons: { flexDirection: "row", gap: space.s, paddingHorizontal: space.l, paddingBottom: space.m } });
