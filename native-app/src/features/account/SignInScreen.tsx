import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { type ReactNode, useEffect, useState, useSyncExternalStore } from "react";
import { StyleSheet, View } from "react-native";

import { strings } from "../../strings";
import { Button, ErrorNote, haptic, Screen, space, Text, TextField } from "../../ui";
import { useAccount, usePhoneData } from "./AccountProvider";
import type { AccountParams } from "./screens";

export type SignInScreenProps = NativeStackScreenProps<AccountParams, "SignIn"> & {
  /** What else could be said before the sign-in, such as data that could not be carried over. */
  notices: readonly string[];
  /** What works without an account. */
  children?: ReactNode;
};

/** The first screen of a phone without an account. */
export function SignInScreen({ navigation, notices, children }: SignInScreenProps) {
  const { signIn } = useAccount();
  const { email: known, sending, error } = useSyncExternalStore(signIn.subscribe, signIn.state);
  const expired = usePhoneData((data) => data.sessionExpired());
  const keyMissing = usePhoneData((data) => data.attachIdentity() === "importing");
  const [email, setEmail] = useState(known);
  const say = strings.account.signIn;
  useEffect(() => {
    // The app ended while the person was in the mail: it goes on where they left it.
    if (signIn.state().step === "waiting") navigation.navigate("CheckEmail", { resumed: true });
  }, [navigation, signIn]);
  const send = async () => {
    if (await signIn.send(email)) {
      if (navigation.isFocused()) navigation.navigate("CheckEmail");
    } else if (signIn.state().error) {
      haptic("error");
    }
  };
  return (
    <Screen testID="sign-in">
      <View style={styles.page}>
        {expired ? <ErrorNote message={strings.connection.signedOut} /> : null}
        {keyMissing ? <ErrorNote message={strings.migration.keyMissing} /> : null}
        {notices.map((notice) => (
          <ErrorNote key={notice} message={notice} />
        ))}
        <View style={styles.intro}>
          <Text variant="title" accessibilityRole="header">
            {say.title}
          </Text>
          <Text color="textSecondary">{say.intro}</Text>
        </View>
        <TextField
          testID="email"
          label={say.email}
          placeholder={say.placeholder}
          value={email}
          onChangeText={setEmail}
          error={email.trim() === known ? (error ?? undefined) : undefined}
          disabled={sending}
          inputMode="email"
          autoCapitalize="none"
          autoComplete="email"
          autoCorrect={false}
          textContentType="emailAddress"
          returnKeyType="send"
          onSubmitEditing={() => void send()}
        />
        <View style={styles.actions}>
          <Button testID="send-link" kind="primary" wide label={say.send} busy={sending} disabled={!email.trim()} onPress={() => void send()} />
        </View>
        {children}
      </View>
    </Screen>
  );
}

const styles = StyleSheet.create({
  page: { gap: space.l },
  intro: { paddingHorizontal: space.l, gap: space.s },
  actions: { paddingHorizontal: space.l },
});
