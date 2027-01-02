import { useCallback, useEffect, useRef, useState } from "react";
import { Alert, View } from "react-native";

import { Button, ErrorNote, Row, RowGroup, space, Text, TextField } from "../../../ui";
import { mailError, useMailStore, usePhoneMail, type Wire } from "../data";
import { behaviorWords } from "./words/behavior";

const say = behaviorWords.sync;
const ERRORS: Readonly<Record<string, string>> = {
  MAIL_UNAVAILABLE: say.errors.unavailable,
  MAIL_AUTH_REQUIRED: say.errors.authRequired,
  MAIL_RATE_LIMITED: say.errors.rateLimited,
  MAIL_OWNER_ONLY: say.errors.ownerOnly,
  MAIL_SYNC_INVALID_CODE: say.errors.invalidCode,
  MAIL_SYNC_WRONG_CODE: say.errors.invalidCode,
};

/** The encrypted sync of this phone's mail decisions with the other devices of the same Ferryx account. */
export function SyncSection() {
  const { source } = useMailStore();
  const { local } = usePhoneMail();
  const [now, setNow] = useState<Wire.DecisionSync | null>(null);
  const [problem, setProblem] = useState<string | null>(null);
  const [recovery, setRecovery] = useState<string | null>(null);
  const [code, setCode] = useState("");
  const [busy, setBusy] = useState(true);
  const mounted = useRef(true);
  const working = useRef(false);

  const run = useCallback(async (work: () => Promise<void>) => {
    if (working.current) return;
    working.current = true;
    setBusy(true);
    setProblem(null);
    setRecovery(null);
    try {
      await work();
    } catch (error) {
      if (mounted.current) setProblem(mailError(error).code);
    } finally {
      working.current = false;
      if (mounted.current) setBusy(false);
    }
  }, []);
  const look = useCallback(() => run(async () => setNow(await local.sync())), [run, local]);
  useEffect(() => {
    mounted.current = true;
    void look();
    return () => {
      mounted.current = false;
    };
  }, [look]);

  const step = (work: () => Promise<Wire.DecisionSync>) =>
    void run(async () => {
      try {
        setNow(await work());
      } catch (error) {
        // What is true now, next to why the step failed.
        await local.sync().then(setNow, () => undefined);
        throw error;
      }
    });
  const join = () => {
    const given = code.trim();
    if (!given) return;
    step(async () => {
      const next = await source.call("MailSyncJoin", given);
      setCode("");
      return next;
    });
  };
  const reveal = () => (recovery ? setRecovery(null) : void run(async () => setRecovery((await source.call("MailSyncRecovery")).code)));
  const reset = () =>
    Alert.alert(say.resetTitle, say.resetMessage, [
      { text: behaviorWords.cancel, style: "cancel" },
      { text: say.reset, style: "destructive", onPress: () => step(() => source.call("MailSyncReset")) },
    ]);

  const failed = problem ?? now?.error;
  const on = now?.state === "on";
  return (
    <View testID="behavior-sync-section" style={{ gap: space.m }}>
      {failed ? <ErrorNote message={ERRORS[failed] ?? say.errors.other} action={now ? undefined : { label: behaviorWords.retry, onPress: () => void look() }} /> : null}
      <RowGroup title={say.title} footer={now?.state === "needsKey" ? say.lostKey : say.description}>
        <Row
          testID="sync-status"
          title={now ? say.state[now.state] : problem ? say.status : say.loading}
          detail={on ? (now.lastSyncedAt > 0 ? say.lastSynced(new Date(now.lastSyncedAt).toLocaleString()) : say.neverSynced) : undefined}
        />
        {now?.state === "notSetUp" ? <Row testID="sync-create" title={say.create} disabled={busy} onPress={() => step(() => source.call("MailSyncCreate"))} /> : null}
        {on ? (
          <>
            <Row testID="sync-now" title={say.syncNow} icon="refresh" disabled={busy} onPress={() => step(() => source.call("MailSyncNow"))} />
            <Row testID="sync-recovery-toggle" title={recovery ? say.hideCode : say.showCode} icon="lock" disabled={busy} onPress={reveal} />
            <Row testID="sync-disable" title={say.turnOff} disabled={busy} onPress={() => step(() => source.call("MailSyncDisable"))} />
          </>
        ) : null}
        {on || now?.state === "needsKey" ? <Row testID="sync-reset" title={say.reset} destructive disabled={busy} onPress={reset} /> : null}
      </RowGroup>
      {now?.state === "needsKey" ? (
        <>
          <TextField
            testID="sync-code-input"
            label={say.enterCode}
            help={say.enterCodeHelp}
            code
            value={code}
            onChangeText={setCode}
            onSubmitEditing={join}
            autoCapitalize="characters"
            autoCorrect={false}
            autoComplete="off"
            disabled={busy}
          />
          <View style={{ paddingHorizontal: space.l }}>
            <Button testID="sync-join" kind="primary" wide label={say.join} busy={busy} disabled={busy || !code.trim()} onPress={join} />
          </View>
        </>
      ) : null}
      {recovery ? (
        <View testID="sync-recovery-block" style={{ paddingHorizontal: space.l, gap: space.s }}>
          <Text variant="secondary" color="textSecondary">{say.codeHint}</Text>
          <Text testID="sync-recovery-code" variant="mono" selectable>{recovery}</Text>
        </View>
      ) : null}
    </View>
  );
}
