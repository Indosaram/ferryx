import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { View } from "react-native";

import { ErrorNote, Loading, Row, RowGroup, Screen, space, SwitchRow, Text } from "../../../ui";
import type { MailParams } from "../lists/params";
import { useBehavior } from "../reader/settings";
import { useChosenAccount } from "./useChosenAccount";
import { securityWords as say } from "./words/security";

/** What senders may learn, and the keys of each account. */
export function SecurityScreen({ navigation }: NativeStackScreenProps<MailParams, "MailSecurity">) {
  const { prefs, set, state, retry } = useBehavior();
  const { accounts, account, choices } = useChosenAccount();
  return (
    <Screen testID="mail-security">
      <View style={{ gap: space.m }}>
        {state === "reading" ? (
          <Loading label={say.privacy.loading} inline />
        ) : state === "failed" ? (
          <ErrorNote message={say.privacy.loadFailed} action={{ label: say.retry, onPress: retry }} />
        ) : (
          <RowGroup title={say.privacy.title} footer={say.privacy.footer}>
            <SwitchRow
              testID="security-remote-images"
              icon="image"
              title={say.privacy.remoteImages}
              detail={say.privacy.remoteImagesDetail}
              on={prefs.block_remote_images}
              onChange={(on) => set("block_remote_images", on)}
            />
            <SwitchRow
              testID="security-trackers"
              icon="view"
              title={say.privacy.trackers}
              detail={say.privacy.trackersDetail}
              on={prefs.block_trackers}
              onChange={(on) => set("block_trackers", on)}
            />
          </RowGroup>
        )}
        {account ? (
          <RowGroup title={say.encryption.title}>
            <Row testID="security-account" icon="mail" title={say.accounts.label} value={account.email} choices={choices} />
            <Row
              testID="security-open-pgp"
              icon="lock"
              title={say.encryption.pgp}
              detail={say.encryption.pgpDetail}
              opens
              onPress={() => navigation.navigate("MailPgpKeys", { accountId: account.id, email: account.email })}
            />
            <Row
              testID="security-open-smime"
              icon="document"
              title={say.encryption.smime}
              detail={say.encryption.smimeDetail}
              opens
              onPress={() => navigation.navigate("MailSmimeCerts", { accountId: account.id, email: account.email })}
            />
          </RowGroup>
        ) : accounts.error ? (
          <ErrorNote message={say.accounts.loadFailed} action={{ label: say.retry, onPress: () => void accounts.refresh() }} />
        ) : accounts.value ? (
          <Text variant="secondary" color="textSecondary" style={{ paddingHorizontal: space.l }}>{say.accounts.empty}</Text>
        ) : (
          <Loading label={say.accounts.loading} inline />
        )}
      </View>
    </Screen>
  );
}
