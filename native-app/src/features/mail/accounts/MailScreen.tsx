import { useIsFocused } from "@react-navigation/native";
import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useCallback, useEffect, useLayoutEffect, useMemo, useState } from "react";
import { View } from "react-native";

import { strings } from "../../../strings";
import { type HeaderAction, headerActions, type MenuAction, Row, RowGroup, Screen, space } from "../../../ui";
import { useAccount, usePhoneData } from "../../account/AccountProvider";
import { calendarWords } from "../calendar/words";
import { useAccounts, useMailHealth, usePhoneMail } from "../data";
import { Mailbox, useOpenMailbox } from "../lists/Mailbox";
import type { MailParams } from "../lists/params";
import { listWords } from "../lists/words";
import { usePorts } from "../reader/ports";
import { settingsWords } from "../settings/words/home";
import { LostSignIn, MailGate } from "./MailGate";
import { MailHealthNote } from "./MailHealthNote";
import { SignInNeeded } from "./SignInNeeded";

type Props = NativeStackScreenProps<MailParams, "Mail">;

/** The places mail can come from, when there are several. */
function usePlaces(): MenuAction[] {
  const { places, place, choose } = usePhoneMail();
  return useMemo(
    () => (places.length < 2 ? [] : places.map(({ id, label, machine }) => ({ label, icon: machine === null ? "mail" : "computer", selected: id === place.id, onSelect: () => choose(id) }))),
    [places, place, choose],
  );
}

/** Mail of this phone or of a computer, from the first account on. */
export function MailScreen({ navigation, route }: Props) {
  const showTour = useCallback(() => navigation.navigate("MailTour"), [navigation]);
  const { place } = usePhoneMail();
  const places = usePlaces();
  const [opened, setOpened] = useState(false);
  // An open mailbox has a header of its own. Before that there are only the places to choose from.
  useLayoutEffect(() => {
    if (opened) return;
    const say = strings.mail;
    const actions: HeaderAction[] = places.length > 0 ? [{ icon: "computer", label: say.place, menu: places }] : [];
    navigation.setOptions({ title: place.machine === null ? say.title : place.label, ...headerActions(actions) });
  }, [navigation, opened, place, places]);
  return (
    <MailGate navigation={navigation}>
      <Tour show={showTour} />
      <OpenMail navigation={navigation} route={route} opened={opened} onOpened={setOpened} />
    </MailGate>
  );
}

function OpenMail({ navigation, route, opened, onOpened }: Props & { opened: boolean; onOpened: (opened: boolean) => void }) {
  const { data } = useAccount();
  const open = useOpenMailbox(route.params?.open);
  const places = usePlaces();
  const { compose } = usePorts();
  const account = useAccounts().value?.[0]?.id;
  const smart = usePhoneData((phone) => phone.preference("mailInboxMode")) === "smart";
  useLayoutEffect(() => {
    onOpened(true);
    return () => onOpened(false);
  }, [onOpened]);
  useLayoutEffect(() => {
    // Until the screen around this one knows, it still writes the header of closed mail.
    if (!opened) return;
    const say = strings.mail;
    const write = () => {
      const from = "accountId" in open.mailbox && open.mailbox.accountId ? open.mailbox.accountId : account;
      if (from) void compose?.({ kind: "new", accountId: from, to: "" });
    };
    const more: MenuAction[] = [
      ...places,
      {
        label: listWords.smart,
        icon: "label",
        selected: smart,
        onSelect: () => void data.setPreference("mailInboxMode", smart ? "classic" : "smart").catch(() => console.warn("[mail] the order of the inbox was not kept")),
      },
      { label: calendarWords.title, icon: "calendar", onSelect: () => navigation.navigate("MailCalendar") },
      { label: settingsWords.title, icon: "settings", onSelect: () => navigation.navigate("MailSettings") },
      { label: listWords.accounts, icon: "person", onSelect: () => navigation.navigate("MailAccounts") },
      { label: say.addAccount, icon: "add", onSelect: () => navigation.navigate("MailAdd") },
    ];
    navigation.setOptions({
      title: open.title,
      ...headerActions([
        { icon: "folder", label: listWords.folders, onPress: () => navigation.navigate("MailFolders") },
        { icon: "search", label: listWords.search, onPress: () => navigation.navigate("MailSearch", { scope: open }) },
        ...(compose ? [{ icon: "edit", label: listWords.compose, onPress: write } as const] : []),
        { icon: "more", label: listWords.more, menu: more },
      ]),
    });
  }, [navigation, opened, data, open, places, compose, account, smart]);
  return <Mailbox key={JSON.stringify(open.mailbox)} open={open} />;
}

/** The accounts of the chosen place. */
export function MailAccountsScreen({ navigation }: NativeStackScreenProps<MailParams, "MailAccounts">) {
  const accounts = useAccounts();
  const { signIn } = useMailHealth();
  const say = strings.mail;
  return (
    <Screen testID="mail-accounts">
      <View style={{ gap: space.l }}>
        <MailHealthNote />
        <LostSignIn />
        <SignInNeeded />
        <RowGroup title={say.account.accounts}>
          {accounts.value?.map(({ id, email, display_name: name }) => (
            <Row
              key={id}
              testID={`mail-account-${id}`}
              icon="mail"
              title={email}
              detail={name || undefined}
              status={signIn.has(id) ? { kind: "waiting", label: say.auth.reconnect } : undefined}
              opens
              onPress={() => navigation.navigate("MailAccount", { account: id })}
            />
          ))}
          <Row testID="mail-account-add" icon="add" title={say.addAccount} opens onPress={() => navigation.navigate("MailAdd")} />
        </RowGroup>
      </View>
    </Screen>
  );
}

function Tour({ show }: { show: () => void }) {
  const { data } = useAccount();
  // The first account arrives while its setup still lies above this screen.
  const focused = useIsFocused();
  useEffect(() => {
    if (focused && !data.preference("mailTourDone")) show();
  }, [focused, data, show]);
  return null;
}
