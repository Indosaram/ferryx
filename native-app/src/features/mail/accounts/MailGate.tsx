import { type ReactNode, useEffect, useState } from "react";
import { View } from "react-native";

import { ConnectionStrip } from "../../../connection/ConnectionStrip";
import { strings } from "../../../strings";
import { Button, EmptyState, haptic, Loading, Screen, space, Text } from "../../../ui";
import { useAccount } from "../../account/AccountProvider";
import { useAccounts, useLocalMail, useMailHealth, useMailStoreNow, usePhoneMail } from "../data";
import { MailErrorNote } from "./MailErrorNote";
import { MailHealthNote } from "./MailHealthNote";
import { type ProviderChoice, ProviderPicker } from "./ProviderPicker";
import { SetupStep } from "./SetupStep";

type GateProps = { children: ReactNode; navigation: ProviderChoice };

/**
 * Shows the mailbox once there is one: otherwise what keeps it from opening, or the setup of the
 * first account. Another place remounts everything below, so that no screen mixes two.
 */
export function MailGate({ children, navigation }: GateProps) {
  const { place, computer } = usePhoneMail();
  const { state } = useLocalMail();
  const store = useMailStoreNow();
  const { signInAgain } = useAccount();
  const say = strings.mail;
  if (place.machine === null && state === "checking") return <Loading label={say.checking} />;
  if (place.machine === null && state === "reset") return <ResetMail />;
  return (
    <>
      {computer ? <ConnectionStrip link={computer.link} target={computer.target} onSignIn={signInAgain} /> : null}
      {store ? (
        <Opened key={store.source.id} navigation={navigation} none={place.machine === null && state === "none"}>
          {children}
        </Opened>
      ) : (
        <Loading label={say.connecting(place.label)} />
      )}
    </>
  );
}

function Opened({ children, navigation, none }: GateProps & { none: boolean }) {
  const { lifecycle } = useMailHealth();
  const say = strings.mail.off;
  if (lifecycle === "disabled") return <EmptyState title={say.disabledTitle} message={say.disabled} />;
  if (lifecycle === "starting") return <Loading label={strings.mail.preparing} />;
  // This phone is known to have no store, and asking for its accounts would make one.
  if (none) return <FirstAccount navigation={navigation} />;
  return <WithAccounts stopped={lifecycle === "failed" || lifecycle === "stopped"} navigation={navigation}>{children}</WithAccounts>;
}

function WithAccounts({ children, navigation, stopped }: GateProps & { stopped: boolean }) {
  const accounts = useAccounts();
  const say = strings.mail.off;
  const again = { label: strings.mail.retry, onPress: () => void accounts.refresh() };
  if (stopped) return <EmptyState title={say.failedTitle} message={say.failed} action={again} />;
  if (accounts.value === null) {
    return accounts.error ? (
      <Screen>
        <MailErrorNote lead={say.accountsFailed} error={accounts.error} action={again} />
      </Screen>
    ) : (
      <Loading label={strings.mail.preparing} />
    );
  }
  return accounts.value.length === 0 ? <FirstAccount navigation={navigation} /> : children;
}

/** The setup of the first account, and what went wrong with one that the browser finished without the app. */
function FirstAccount({ navigation }: Pick<GateProps, "navigation">) {
  const say = strings.mail.setup;
  const { place } = usePhoneMail();
  return (
    <Screen testID="mail-setup">
      <View style={{ gap: space.l }}>
        <MailHealthNote />
        <LostSignIn />
        <SetupStep step={1} />
        <View style={{ paddingHorizontal: space.l, gap: space.s }}>
          <Text variant="title" accessibilityRole="header">{say.title}</Text>
          <Text color="textSecondary">{place.machine === null ? say.intro : say.introComputer(place.label)}</Text>
        </View>
        <ProviderPicker navigation={navigation} />
      </View>
    </Screen>
  );
}

export function LostSignIn() {
  const { phone } = usePhoneMail();
  const [code, setCode] = useState<string | null>(null);
  useEffect(() => phone.onSignInFailure(setCode), [phone]);
  return code ? <MailErrorNote lead={strings.mail.oauth.OAUTH_FAILED!} error={{ code }} /> : null;
}

/** The key of this phone's store is gone. Nothing is deleted before the second press. */
function ResetMail() {
  const { local } = usePhoneMail();
  const [asked, setAsked] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<unknown>(null);
  const say = strings.mail.reset;
  const reset = async () => {
    setBusy(true);
    setError(null);
    try {
      await local.reset();
    } catch (failure) {
      haptic("error");
      setError(failure);
    } finally {
      setBusy(false);
    }
  };
  return (
    <Screen testID="mail-reset">
      <View style={{ gap: space.l }}>
        <View style={{ paddingHorizontal: space.l, gap: space.s }}>
          <Text variant="title" accessibilityRole="header">{say.title}</Text>
          <Text color="textSecondary">{say.body}</Text>
        </View>
        {error ? <MailErrorNote lead={say.failed} error={error} /> : null}
        <View style={{ paddingHorizontal: space.l, gap: space.m }}>
          {asked ? (
            <>
              <Button testID="mail-reset-confirm" kind="destructive" wide label={say.confirm} busy={busy} disabled={busy} onPress={() => void reset()} />
              <Button testID="mail-reset-cancel" wide label={strings.mail.cancel} disabled={busy} onPress={() => setAsked(false)} />
            </>
          ) : (
            <Button testID="mail-reset-start" wide label={say.start} onPress={() => setAsked(true)} />
          )}
        </View>
      </View>
    </Screen>
  );
}

