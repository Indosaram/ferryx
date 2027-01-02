import { useState } from "react";
import { View } from "react-native";

import type { AccountAlert } from "../../../../../ui/src/mail/mailAlerts";
import { Button, ErrorNote, RowGroup, space, SwitchRow, Text } from "../../../ui";
import { providerOfServer, SetupGuide } from "../accounts/SetupGuide";
import { usePhoneMail } from "../data";
import { type AlertProblem, useMailAlerts } from "./useMailAlerts";
import { alertWords as say, fill } from "./words/alerts";

const words: Readonly<Record<string, string>> = say.problem;

/** Says what a refusal means. An unknown one shows its code, for a report. */
export function AlertProblemNote({ problem: { code, computer } }: { problem: AlertProblem }) {
  const known = words[code];
  return <ErrorNote message={known ? fill(known, { computer }) : `${say.problem.other} (${code})`} />;
}

type Props = {
  account: AccountAlert;
  disabled: boolean;
  /** `consentVersion` names the terms that the person agreed to. */
  onSwitch: (on: boolean, consentVersion?: number) => void;
};

/** The switch of fast alerts for an account with a password. */
export function FastAlertsRow({ account: { accountId, fast, mode }, disabled, asking, onAsk, onSwitch }: Props & { asking: boolean; onAsk: (asking: boolean) => void }) {
  if (!fast) return null;
  const pace = fast.slow ? say.fast.slow : say.fast.quick;
  return (
    <SwitchRow
      testID={`fast-alerts-${accountId}`}
      title={say.fast.label}
      detail={fast.unavailable ? (words[fast.unavailable] ?? say.problem.other) : pace}
      on={fast.on || asking}
      disabled={disabled || (!fast.on && (fast.unavailable !== null || mode === "off"))}
      onChange={(on) => (fast.on ? onSwitch(false) : onAsk(on))}
    />
  );
}

/** What the person agrees to: the server keeps the password. */
export function FastAlertsConsent({ account: { fast }, disabled, onSwitch, onCancel }: Props & { onCancel: () => void }) {
  if (!fast) return null;
  const { consent } = say.fast;
  return (
    <View testID="fast-alerts-consent" style={{ gap: space.m }}>
      <View style={{ paddingHorizontal: space.l, gap: space.s }}>
        <Text variant="headline">{consent.title}</Text>
        {[consent.stored, consent.notRead, consent.breach, consent.off].map((term) => (
          <Text key={term}>{term}</Text>
        ))}
        <Text color="textSecondary">{consent.appPassword}</Text>
      </View>
      <SetupGuide provider={providerOfServer(fast.server)} />
      <View style={{ paddingHorizontal: space.l, gap: space.s }}>
        <Button testID="fast-alerts-agree" kind="primary" wide label={consent.agree} disabled={disabled} onPress={() => onSwitch(true, fast.consentVersion)} />
        <Button kind="plain" wide label={consent.cancel} onPress={onCancel} />
      </View>
    </View>
  );
}

/** Offers fast alerts for the account that was just added to this phone. */
export function FastAlertsOffer({ account: id }: { account: string }) {
  return usePhoneMail().place.machine === null ? <Offer id={id} /> : null;
}

function Offer({ id }: { id: string }) {
  const { status, busy, problem, setFast } = useMailAlerts();
  const [asking, setAsking] = useState(false);
  const account = status?.overview.accounts.find(({ accountId }) => accountId === id);
  if (!account?.fast) return null;
  const switchTo = (on: boolean, version?: number) => {
    setAsking(false);
    void setFast(account, on, version);
  };
  return (
    <View style={{ gap: space.m }}>
      <RowGroup>
        <FastAlertsRow account={account} disabled={busy} asking={asking} onAsk={setAsking} onSwitch={switchTo} />
      </RowGroup>
      {asking ? <FastAlertsConsent account={account} disabled={busy} onSwitch={switchTo} onCancel={() => setAsking(false)} /> : null}
      {problem?.accountId === id ? <AlertProblemNote problem={problem} /> : null}
    </View>
  );
}
