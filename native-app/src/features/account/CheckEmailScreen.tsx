import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useEffect, useSyncExternalStore } from "react";
import { StyleSheet, View } from "react-native";

import { strings } from "../../strings";
import { Button, ErrorNote, Icon, Screen, space, Text } from "../../ui";
import { useAccount } from "./AccountProvider";
import type { AccountParams } from "./screens";
import { LINK_LIFE_MS, RESEND_MS } from "./signIn";
import { useNow } from "./useNow";

export function remaining(ms: number): string {
  const seconds = Math.max(0, Math.ceil(ms / 1_000));
  return `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, "0")}`;
}

/** Waits for the link to be confirmed. Going back means another address. */
export function CheckEmailScreen({ navigation }: NativeStackScreenProps<AccountParams, "CheckEmail">) {
  const { signIn, clock } = useAccount();
  const { email, sending, sentAt, trouble, error } = useSyncExternalStore(signIn.subscribe, signIn.state);
  const now = useNow(clock, sentAt !== null);
  const say = strings.account.signIn;
  useEffect(() => navigation.addListener("beforeRemove", signIn.cancel), [navigation, signIn]);
  const since = sentAt === null ? RESEND_MS : Math.max(0, now - sentAt);
  const held = since < RESEND_MS;
  return (
    <Screen testID="check-email">
      <View style={styles.page}>
        <Icon name="mail" size={32} color="textSecondary" />
        <Text>{say.waiting(email)}</Text>
        {/* Its line stays when the link is over, so that the buttons do not move. */}
        <Text testID="link-expiry" variant="secondary" color="textSecondary" style={styles.digits}>
          {sentAt === null ? " " : trouble ? say.trouble : say.expiresIn(remaining(LINK_LIFE_MS - since))}
        </Text>
      </View>
      {error ? <ErrorNote message={error} /> : null}
      <View style={styles.actions}>
        <Button
          testID="resend"
          wide
          kind={sentAt === null ? "primary" : "secondary"}
          label={held ? say.resendIn(Math.ceil((RESEND_MS - since) / 1_000)) : say.resend}
          busy={sending}
          disabled={held}
          onPress={() => void signIn.send(email)}
        />
        <Button testID="other-email" wide kind="plain" label={say.otherEmail} onPress={navigation.goBack} />
      </View>
    </Screen>
  );
}

const styles = StyleSheet.create({
  page: { paddingHorizontal: space.l, gap: space.l },
  digits: { fontVariant: ["tabular-nums"] },
  actions: { padding: space.l, gap: space.s },
});
