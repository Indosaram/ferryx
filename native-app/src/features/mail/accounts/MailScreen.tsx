import { type NavigationProp, useIsFocused, useNavigation } from "@react-navigation/native";
import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { type ComponentType, useCallback, useEffect, useLayoutEffect } from "react";
import { View } from "react-native";

import { strings } from "../../../strings";
import { type HeaderAction, headerActions, Row, RowGroup, Screen, space } from "../../../ui";
import { useAccount } from "../../account/AccountProvider";
import { useAccounts, useMailHealth, usePhoneMail } from "../data";
import { LostSignIn, MailGate } from "./MailGate";
import { MailHealthNote } from "./MailHealthNote";
import type { MailAccountParams } from "./screens";
import { SignInNeeded } from "./SignInNeeded";

type Props = NativeStackScreenProps<MailAccountParams, "Mail"> & {
  /** What an open mailbox shows (plan todo 22). Without it: the accounts and their state. */
  Mailbox?: ComponentType;
};

/** Mail of this phone or of a computer, from the first account on. */
export function MailScreen({ navigation, Mailbox = MailAccounts }: Props) {
  const { places, place, choose } = usePhoneMail();
  useLayoutEffect(() => {
    const say = strings.mail;
    const actions: HeaderAction[] = [{ icon: "add", label: say.addAccount, onPress: () => navigation.navigate("MailAdd") }];
    if (places.length > 1) {
      const menu = places.map(({ id, label, machine }) => ({ label, icon: machine === null ? "mail" : "computer", selected: id === place.id, onSelect: () => choose(id) }) as const);
      actions.unshift({ icon: "computer", label: say.place, menu });
    }
    navigation.setOptions({ title: place.machine === null ? say.title : place.label, ...headerActions(actions) });
  }, [navigation, places, place, choose]);
  const showTour = useCallback(() => navigation.navigate("MailTour"), [navigation]);
  return (
    <MailGate navigation={navigation}>
      <Tour show={showTour} />
      <Mailbox />
    </MailGate>
  );
}

/** The accounts of the chosen place. */
function MailAccounts() {
  const navigation = useNavigation<NavigationProp<MailAccountParams>>();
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
