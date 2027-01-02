import { useEffect, useRef, useState } from "react";
import { View } from "react-native";

import { strings } from "../../../strings";
import { Button, ErrorNote, haptic, Loading } from "../../../ui";
import { mailError, reconnectAccount, useAccounts, useMailHealth, useMailStore } from "../data";
import { usePhoneMailNow } from "../data/PhoneMailProvider";
import { MailErrorNote } from "./MailErrorNote";

/** The accounts that have to sign in again, each with the button that does it. */
export function SignInNeeded() {
  const { signIn } = useMailHealth();
  return <View>{[...signIn].map(([account, { reason }]) => <Expired key={account} account={account} reason={reason} />)}</View>;
}

function Expired({ account, reason }: { account: string; reason: string }) {
  const { source } = useMailStore();
  const phone = usePhoneMailNow()?.phone;
  const email = useAccounts().value?.find(({ id }) => id === account)?.email ?? account;
  const [waiting, setWaiting] = useState(false);
  const [error, setError] = useState<unknown>(null);
  const active = useRef(false);
  const say = strings.mail.auth;
  useEffect(
    () => () => {
      if (active.current && source.kind === "phone" && phone) {
        void phone.cancelSignIn().catch(() => {});
      }
    },
    [source, phone],
  );
  const reconnect = async () => {
    active.current = true;
    setWaiting(true);
    setError(null);
    try {
      await reconnectAccount(source, account);
    } catch (failure) {
      if (mailError(failure).code !== "OAUTH_CANCELLED") {
        haptic("error");
        setError(failure);
      }
    } finally {
      active.current = false;
      setWaiting(false);
    }
  };
  const cancel = async () => {
    if (!phone) return;
    try {
      if (!(await phone.cancelSignIn())) {
        active.current = false;
        setWaiting(false);
      }
    } catch {
      active.current = false;
      setWaiting(false);
    }
  };
  const again = { label: say.reconnect, onPress: () => void reconnect() };
  if (waiting) {
    return (
      <View>
        <Loading inline label={say.expired(email)} />
        {source.kind === "phone" && phone ? <Button kind="plain" label={strings.mail.cancel} onPress={() => void cancel()} /> : null}
      </View>
    );
  }
  if (error) return <MailErrorNote lead={say.failed} error={error} action={again} />;
  return <ErrorNote message={`${say.expired(email)}. ${say.reasons[reason] ?? say.reasons.unknown}`} action={again} />;
}
