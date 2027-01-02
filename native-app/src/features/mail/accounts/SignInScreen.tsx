import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useEffect, useRef, useState } from "react";
import { View } from "react-native";

import { strings } from "../../../strings";
import { Button, EmptyState, haptic, Loading, Screen, space, Text } from "../../../ui";
import { mailError, type MailSource, useMailStore, usePhoneMail } from "../data";
import { MailErrorNote } from "./MailErrorNote";
import type { MailAccountParams } from "./screens";
import { SetupStep } from "./SetupStep";

const idsOf = async (source: MailSource) => new Set((await source.call("ListAccounts")).map(({ id }) => id));

/** Google and Microsoft ask in the system browser. Leaving this screen ends the sign-in. */
export function SignInScreen({ navigation, route }: NativeStackScreenProps<MailAccountParams, "MailSignIn">) {
  const { provider } = route.params;
  const { source } = useMailStore();
  const { phone, place } = usePhoneMail();
  const [waiting, setWaiting] = useState(false);
  const [error, setError] = useState<unknown>(null);
  const running = useRef(false);
  const left = useRef(false);
  const say = strings.mail.oauthStep;
  const name = provider === "gmail" ? "Google" : "Microsoft";

  const cancel = () => {
    if (!running.current) return;
    phone.cancelSignIn().catch((failure: unknown) => console.warn("[mail] the sign-in was not cancelled", mailError(failure).code));
  };
  const cancelLatest = useRef(cancel);
  cancelLatest.current = cancel;
  useEffect(() => {
    left.current = false;
    return () => {
      left.current = true;
      cancelLatest.current();
    };
  }, []);

  async function signIn() {
    running.current = true;
    setWaiting(true);
    setError(null);
    try {
      const before = await idsOf(source).catch(() => new Set<string>());
      await phone.signIn(provider);
      // An account that was there already has been signed in again, and is not new.
      const added = [...(await idsOf(source))].find((id) => !before.has(id));
      running.current = false;
      if (left.current) return;
      haptic("success");
      if (added) navigation.replace("MailAdded", { account: added, folders: true });
      else navigation.popTo("Mail");
    } catch (failure) {
      running.current = false;
      if (left.current) return;
      setWaiting(false);
      // The person ended it: that needs no error.
      if (mailError(failure).code !== "OAUTH_CANCELLED") {
        haptic("error");
        setError(failure);
      }
    }
  }

  if (source.kind === "computer") return <EmptyState title={say.title(name)} message={say.onComputer(provider === "gmail" ? "Gmail" : "Outlook", place.label)} />;
  return (
    <Screen testID="mail-sign-in">
      <View style={{ gap: space.l }}>
        <SetupStep step={2} />
        <View style={{ paddingHorizontal: space.l, gap: space.s }}>
          <Text variant="title" accessibilityRole="header">{say.title(name)}</Text>
          <Text color="textSecondary">{say.body(name)}</Text>
        </View>
        {error ? <MailErrorNote lead={strings.mail.oauth.OAUTH_FAILED!} error={error} /> : null}
        {waiting ? (
          <>
            <Loading inline label={say.waiting(name)} />
            <Button testID="sign-in-cancel" kind="plain" label={strings.mail.cancel} onPress={cancel} />
          </>
        ) : (
          <View style={{ paddingHorizontal: space.l }}>
            <Button testID="sign-in-start" kind="primary" wide label={say.button(name)} onPress={() => void signIn()} />
          </View>
        )}
      </View>
    </Screen>
  );
}
