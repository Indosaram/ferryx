import { useState } from "react";
import { View } from "react-native";

import type { AccountAlert, AlertMode, AlertOverview, AlertPreview } from "../../../../../ui/src/mail/mailAlerts";
import { Button, EmptyState, ErrorNote, Loading, type MenuAction, Row, RowGroup, Screen, space, Text } from "../../../ui";
import { AlertProblemNote, FastAlertsConsent, FastAlertsRow } from "./FastAlerts";
import { useMailAlerts } from "./useMailAlerts";
import { alertWords as say, fill } from "./words/alerts";

type Alerts = ReturnType<typeof useMailAlerts>;
const MODES: readonly AlertMode[] = ["off", "all", "people"];
const PREVIEWS: readonly AlertPreview[] = ["sender_subject", "sender_only", "generic"];
const SET_UP = new Set(["notSetUp", "needsSignIn", "notRegistered", "otherDevice"]);

/** How new mail of each account on this phone is announced. */
export function AlertsScreen() {
  const alerts = useMailAlerts();
  const { status, failed, busy, problem, load, allow, openSettings } = alerts;
  if (!status) {
    return failed ? <EmptyState title={say.loadFailed} action={{ label: say.retry, onPress: () => void load() }} /> : <Loading label={say.loading} />;
  }
  const { overview, delivery, attention } = status;
  const emailsOf = (ids: readonly string[]) => overview.accounts.flatMap(({ accountId, mode, email }) => (mode !== "off" && ids.includes(accountId) ? [email] : [])).join(", ");
  const late = delivery?.bestEffort ? emailsOf(delivery.accountIds) : "";
  const waiting = emailsOf(attention);
  const notes = [late && fill(say.delivery.downgraded, { accounts: late }), waiting && fill(say.delivery.attention, { accounts: waiting }), overview.removedPending && say.removalPending];
  return (
    <Screen testID="mail-alerts">
      <View style={{ gap: space.l }}>
        {failed ? <ErrorNote message={say.loadFailed} action={{ label: say.retry, onPress: () => void load() }} /> : null}
        {overview.permission === false ? (
          <View testID="alerts-permission" style={{ paddingHorizontal: space.l, gap: space.m }}>
            <Text>{overview.platform === "ios" ? say.permission.ios : say.permission.android}</Text>
            <Button testID="alerts-allow" kind="primary" wide label={say.permission.allow} disabled={busy} onPress={() => void allow()} />
            <Button wide label={say.permission.open} disabled={busy} onPress={() => void openSettings("notifications")} />
          </View>
        ) : null}
        {notes.map((note) => (note ? <Text key={note} style={{ paddingHorizontal: space.l }}>{note}</Text> : null))}
        {problem?.accountId === "" ? <AlertProblemNote problem={problem} /> : null}
        {overview.accounts.length === 0 ? <Text color="textSecondary" style={{ paddingHorizontal: space.l }}>{say.noAccounts}</Text> : null}
        {overview.accounts.map((account) => (
          <AccountAlerts key={account.accountId} account={account} overview={overview} alerts={alerts} />
        ))}
        {overview.platform === "other" ? null : (
          <RowGroup>
            <Row testID="alerts-battery" title={say.battery[overview.platform]} opens disabled={busy} onPress={() => void openSettings("battery")} />
          </RowGroup>
        )}
      </View>
    </Screen>
  );
}

function AccountAlerts({ account, overview: { platform, filtering }, alerts }: { account: AccountAlert; overview: AlertOverview; alerts: Alerts }) {
  const { busy, problem, computers, save, watch, stopWatching, setFast } = alerts;
  const [asking, setAsking] = useState(false);
  const { accountId, email, provider, mode, preview, reason, computer, fast } = account;
  const on = mode !== "off";
  const watched = Boolean(computer?.handle);
  const oauth = provider === "gmail" || provider === "outlook";
  const named = { computer: computer?.label ?? "" };
  const pending = on && computer && !watched && reason !== "computerPending" && !computers.some(({ id }) => id === computer.key);
  const checked = account.lastChecked === null ? say.neverChecked : fill(say.lastChecked, { time: new Date(account.lastChecked * 1000).toLocaleString() });
  const people = platform === "ios" && mode === "people";
  const footer = [
    pending && fill(say.reason.computerPending, named),
    account.removalPending && say.removalPending,
    people && (oauth || watched) && (filtering ? say.iosPeople.filtered : say.iosPeople.plain),
    people && fast?.on && say.iosPeople.fast,
  ].filter(Boolean).join(" ");
  const choices: MenuAction[] = [
    { label: say.computer.none, selected: !computer, onSelect: () => void (computer && stopWatching(account)) },
    ...computers.map((place) => ({ label: place.label, selected: computer?.key === place.id, onSelect: () => void (watched && computer?.key === place.id ? undefined : watch(account, place)) })),
  ];
  const switchTo = (next: boolean, version?: number) => {
    setAsking(false);
    void setFast(account, next, version);
  };
  return (
    <View testID={`alerts-${accountId}`} style={{ gap: space.m }}>
      <RowGroup title={email} footer={footer || undefined}>
        <Row testID={`alerts-state-${accountId}`} icon="notifications" title={fill(say.state[account.state], named)} detail={[reason && fill(say.reason[reason], named), checked].filter(Boolean).join("\n")} />
        {oauth && on && !watched && reason && SET_UP.has(reason) ? (
          <Row testID={`alerts-set-up-${accountId}`} title={say.setUp} disabled={busy} onPress={() => void save(account, mode, preview)} />
        ) : null}
        <Row
          testID={`alerts-mode-${accountId}`}
          title={say.mode.label}
          value={say.mode[mode]}
          disabled={busy}
          choices={MODES.map((one) => ({ label: say.mode[one], selected: one === mode, onSelect: () => void save(account, one, preview) }))}
        />
        <Row
          testID={`alerts-preview-${accountId}`}
          title={say.preview.label}
          value={say.preview[preview]}
          disabled={busy || !on}
          choices={PREVIEWS.map((one) => ({ label: say.preview[one], selected: one === preview, onSelect: () => void save(account, mode, one) }))}
        />
        <FastAlertsRow account={account} disabled={busy} asking={asking} onAsk={setAsking} onSwitch={switchTo} />
        {on && (computer || (computers.length > 0 && !fast?.on)) ? (
          <Row testID={`alerts-computer-${accountId}`} title={say.computer.label} detail={computer ? undefined : say.computer.detail} value={computer?.label ?? say.computer.none} disabled={busy} choices={choices} />
        ) : null}
      </RowGroup>
      {asking && !fast?.on ? <FastAlertsConsent account={account} disabled={busy} onSwitch={switchTo} onCancel={() => setAsking(false)} /> : null}
      {problem?.accountId === accountId ? <AlertProblemNote problem={problem} /> : null}
    </View>
  );
}
