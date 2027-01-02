import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useCallback, useEffect, useState } from "react";
import { View } from "react-native";

import type { AlertChoices, AlertKind, Loudness } from "../../../modules/ferryx-migration";
import { push, type PushPermission } from "../../../modules/ferryx-push";
import { useConnection, useEngine, useLinkState } from "../../connection/ConnectionProvider";
import { ConnectionStrip } from "../../connection/ConnectionStrip";
import type { Target } from "../../connection/types";
import { strings } from "../../strings";
import { EmptyState, ErrorNote, haptic, Menu, Row, RowGroup, Screen, SwitchRow } from "../../ui";
import { useAccount, usePhoneData } from "../account/AccountProvider";
import { useRosterState } from "../machines/MachinesProvider";
import type { MachineParams } from "../machines/screens";
import { AlertError, alertHostOf, reportPresence } from "./alerts";
import { useAlerts } from "./AlertsProvider";

const FINISHED = ["off", "longTurns", "everyTurn"] as const;
const LOUDNESS: readonly (Loudness | null)[] = [null, "passive", "active", "timeSensitive"];
const KINDS: readonly AlertKind[] = ["decision", "finished", "error"];

/** What a computer alerts this phone about. Without one named, the person chooses it, unless there is only one. */
export function AlertsScreen({ navigation, route }: NativeStackScreenProps<MachineParams, "Alerts">) {
  const reachable = useRosterState().machines.flatMap(({ key, target }) => (target ? [{ key, target }] : []));
  const named = route.params?.machine;
  const computer = named === undefined && reachable.length === 1 ? reachable[0] : reachable.find(({ key }) => key === named);
  if (computer) return <AlertSettings key={computer.key} target={computer.target} leave={navigation.popToTop} />;
  if (named !== undefined) return <EmptyState title={strings.machines.gone} />;
  if (reachable.length === 0) return <EmptyState title={strings.machines.none} message={strings.machines.noneDetail} />;
  return (
    <Screen testID="alert-computers">
      <RowGroup footer={strings.alerts.perComputer}>
        {reachable.map(({ key, target }) => (
          <ComputerRow key={key} target={target} onPress={() => navigation.push("Alerts", { machine: key })} />
        ))}
      </RowGroup>
    </Screen>
  );
}

function ComputerRow({ target, onPress }: { target: Target; onPress: () => void }) {
  const on = usePhoneData((data) => data.alerts(alertHostOf(target)).on);
  return <Row testID={`alerts-of-${alertHostOf(target)}`} icon="computer" title={target.name} value={on ? strings.alerts.on : strings.alerts.off} opens onPress={onPress} />;
}

function AlertSettings({ target, leave }: { target: Target; leave: () => void }) {
  const { data } = useAccount();
  const alerts = useAlerts();
  const link = useConnection(target);
  useLinkState(link);
  const connection = link?.connection() ?? null;
  const hostId = alertHostOf(target);
  const on = usePhoneData((stored) => stored.alerts(hostId).on);
  const privacySilence = usePhoneData((stored) => stored.privacySilence());
  const stored = usePhoneData((known) => JSON.stringify(known.alertChoices(hostId)));
  const permission = usePermission();
  /** What the person just chose, until the computer took it or refused. */
  const [chosen, setChosen] = useState<{ on?: boolean; choices?: AlertChoices } | null>(null);
  const [problem, setProblem] = useState<string | null>(null);
  const [tested, setTested] = useState<string | null>(null);
  const [testing, setTesting] = useState(false);
  const say = strings.alerts;
  const choices = chosen?.choices ?? (JSON.parse(stored) as AlertChoices);

  const change = async (next: { on?: boolean; choices?: AlertChoices }, work: () => Promise<void>) => {
    haptic("select");
    setChosen(next);
    setProblem(null);
    setTested(null);
    try {
      await work();
    } catch (error) {
      // A permission that only the settings can give has its own note.
      const asked = error instanceof AlertError && error.problem === "denied";
      if (!asked) setProblem(reasonOf(error));
      else if ((await permission.look()) !== "denied") setProblem(say.notAllowed);
      haptic("error");
    } finally {
      void permission.look();
      setChosen(null);
    }
  };
  const choose = (part: Partial<AlertChoices>) => {
    const next = { ...choices, ...part };
    void change({ choices: next }, () => alerts.choose(hostId, connection, next));
  };
  const keepSilent = (silent: boolean) =>
    change({}, async () => {
      await data.setPrivacySilence(silent);
      // The computer hears of it again with every report; while it is away, the next one is enough.
      if (connection) await reportPresence(connection, { visible: false, screenCaptured: await push.captured(), privacySilence: silent });
    });
  const test = async () => {
    setTesting(true);
    setProblem(null);
    setTested(null);
    try {
      const reached = connection ? await alerts.test(connection) : 0;
      setTested(reached > 0 ? say.testSent : say.testReachedNone);
    } catch (error) {
      haptic("error");
      setProblem(reasonOf(error));
    } finally {
      setTesting(false);
    }
  };

  const busy = chosen !== null;
  // Choices for alerts that are off stay on the phone, so they need no connection.
  const fixed = busy || (on && !connection);
  const denied = permission.now === "denied";
  return (
    <Screen testID="alerts">
      {/* Its own screen says how to sign in again. */}
      <ConnectionStrip link={link} target={target} onSignIn={leave} />
      {alerts.provider === null ? (
        <ErrorNote message={say.problems.build} />
      ) : denied ? (
        <ErrorNote message={say.problems.denied} action={{ label: say.openSettings, onPress: () => void push.openSettings() }} />
      ) : null}
      <RowGroup footer={say.footer(target.name)}>
        <SwitchRow
          testID="phone-alerts"
          icon="notifications"
          title={say.phoneAlerts}
          on={chosen?.on ?? on}
          // Turning them off works also without the permission.
          disabled={busy || !connection || alerts.provider === null || (denied && !on)}
          onChange={(next) => void change({ on: next }, () => (next ? alerts.turnOn(hostId, connection!) : alerts.turnOff(hostId, connection!)))}
        />
      </RowGroup>
      {problem ? <ErrorNote message={problem} /> : null}
      <RowGroup title={say.about}>
        <SwitchRow testID="alert-needs-input" title={say.needsInput} detail={say.needsInputDetail} on={choices.phoneNeedsInput} disabled={fixed} onChange={(next) => choose({ phoneNeedsInput: next })} />
        <ChoiceRow
          testID="alert-finished"
          title={say.finished}
          options={FINISHED.map((mode) => ({ value: mode, label: say.finishedModes[mode] }))}
          value={choices.phoneFinishedMode}
          disabled={fixed}
          onChoose={(mode) => choose({ phoneFinishedMode: mode })}
        />
        <SwitchRow testID="alert-errors" title={say.errors} detail={say.errorsDetail} on={choices.phoneErrorEnabled} disabled={fixed} onChange={(next) => choose({ phoneErrorEnabled: next })} />
      </RowGroup>
      <RowGroup title={say.loudness} footer={say.loudnessFooter}>
        {KINDS.map((kind) => (
          <ChoiceRow
            key={kind}
            testID={`alert-loudness-${kind}`}
            title={say.kinds[kind]}
            options={LOUDNESS.map((level) => ({ value: level, label: say.levels[level ?? "default"] }))}
            value={choices.phoneLoudness[kind]}
            disabled={fixed}
            onChoose={(level) => choose({ phoneLoudness: { ...choices.phoneLoudness, [kind]: level } })}
          />
        ))}
      </RowGroup>
      <RowGroup title={say.thisPhone} footer={say.privacyFooter}>
        <SwitchRow testID="privacy-silence" title={say.privacySilence} on={privacySilence} disabled={busy} onChange={(next) => void keepSilent(next)} />
      </RowGroup>
      <RowGroup footer={tested ?? undefined}>
        <Row testID="send-test-alert" icon="notifications" title={testing ? say.testing : say.test} disabled={!on || !connection || testing || busy} onPress={() => void test()} />
      </RowGroup>
    </Screen>
  );
}

type ChoiceRowProps<T> = {
  title: string;
  options: readonly { value: T; label: string }[];
  value: T;
  disabled: boolean;
  onChoose: (value: T) => void;
  testID: string;
};

function ChoiceRow<T>({ title, options, value, disabled, onChoose, testID }: ChoiceRowProps<T>) {
  const shown = options.find((option) => option.value === value)?.label;
  const row = <Row title={title} value={shown} disabled={disabled} testID={disabled ? testID : undefined} />;
  if (disabled) return row;
  return (
    <Menu actions={options.map((option) => ({ label: option.label, selected: option.value === value, onSelect: () => onChoose(option.value) }))}>
      {(open) =>
        open ? (
          <Row testID={testID} title={title} value={shown} onPress={open} />
        ) : (
          <View testID={testID} accessible accessibilityRole="button" accessibilityLabel={title} accessibilityValue={{ text: shown }}>
            {row}
          </View>
        )
      }
    </Menu>
  );
}

/** Read again when the person comes back from the system's settings. */
function usePermission(): { now: PushPermission | null; look: () => Promise<PushPermission | null> } {
  const { app } = useEngine();
  const [now, setNow] = useState<PushPermission | null>(null);
  const look = useCallback(async () => {
    try {
      const known = await push.permission();
      setNow(known);
      return known;
    } catch (error) {
      console.warn("The alert permission could not be read", (error as Error).message);
      return null;
    }
  }, []);
  useEffect(() => {
    void look();
    return app.subscribe((visible) => void (visible && look()));
  }, [app, look]);
  return { now, look };
}

function reasonOf(error: unknown): string {
  const say = strings.alerts.problems;
  if (!(error instanceof AlertError)) return say.failed;
  return error.problem === "refused" ? say.refused(error.detail ?? "") : say[error.problem];
}
