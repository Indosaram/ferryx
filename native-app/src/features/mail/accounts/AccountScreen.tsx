import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useEffect, useState } from "react";
import { Alert, View } from "react-native";

import { strings } from "../../../strings";
import { Button, EmptyState, haptic, Loading, Screen, space, Status, Text, TextField } from "../../../ui";
import { mailError, useAccounts, useMailStore, type Wire } from "../data";
import { GraphOffer } from "./GraphOffer";
import { MailErrorNote } from "./MailErrorNote";
import type { MailAccountParams } from "./screens";
import { ServerFields } from "./ServerFields";
import { formOfWire, serverProblem, type ServerForm, wireOf } from "./servers";
import { TrustPanel } from "./TrustPanel";
import { useServerTrust } from "./useServerTrust";

type Props = NativeStackScreenProps<MailAccountParams, "MailAccount">;

/** The settings of one account, and its removal. */
export function AccountScreen({ navigation, route }: Props) {
  const { account: id } = route.params;
  const { source } = useMailStore();
  const [account, setAccount] = useState<Wire.Account | null>(null);
  const [error, setError] = useState<unknown>(null);
  const [attempt, setAttempt] = useState(0);
  const known = useAccounts().value;
  const say = strings.mail.account;
  useEffect(() => {
    let over = false;
    setError(null);
    source.call("GetAccount", id).then(
      (found) => void (over || setAccount(found)),
      (failure: unknown) => void (over || setError(failure)),
    );
    return () => {
      over = true;
    };
  }, [source, id, attempt]);
  // It may have been removed on the computer, or in another screen.
  if (known && !known.some((one) => one.id === id)) return <EmptyState title={say.gone} />;
  if (error) return <Screen><MailErrorNote lead={say.loadFailed} error={error} action={{ label: strings.mail.retry, onPress: () => setAttempt(attempt + 1) }} /></Screen>;
  if (!account || account.id !== id) return <Loading label={strings.mail.preparing} />;
  return <AccountForm key={account.id} account={account} onDone={() => navigation.isFocused() && navigation.goBack()} />;
}

function AccountForm({ account, onDone }: { account: Wire.Account; onDone: () => void }) {
  const { source } = useMailStore();
  const say = strings.mail.account;
  const words = strings.mail.credentials;
  const original = formOfWire(account);
  const [email, setEmail] = useState(account.email);
  const [name, setName] = useState(account.display_name);
  const [username, setUsername] = useState(account.username);
  const [password, setPassword] = useState("");
  const [servers, setServers] = useState<ServerForm>(original);
  const [busy, setBusy] = useState<"test" | "save" | "remove" | null>(null);
  const [tested, setTested] = useState(false);
  const [problem, setProblem] = useState<{ lead: string; error?: unknown } | null>(null);
  const trust = useServerTrust({
    source, email, servers, touched: true, apply: () => {},
    saved: account.tls_pin_sha256 ? { servers: original, fingerprint: account.tls_pin_sha256 } : undefined,
  });
  const atProvider = account.auth_type.startsWith("oauth2");
  const exchange = account.protocol === "ews";
  const login = username.trim() || email.trim();

  const edit = <T,>(set: (value: T) => void) => (value: T) => {
    set(value);
    setTested(false);
    setProblem(null);
  };

  function changes(): Wire.UpdateAccountRequest {
    const wanted = { ...wireOf(servers), email: email.trim(), display_name: name.trim(), username: login };
    const different = Object.entries(wanted).filter(([field, value]) => value !== account[field as keyof typeof wanted]);
    return {
      id: account.id,
      ...Object.fromEntries(different),
      ...(password ? { password } : {}),
      ...(trust.pin && trust.pin !== account.tls_pin_sha256 ? { tls_pin_sha256: trust.pin } : {}),
    };
  }

  async function run(what: "test" | "save", lead: string, work: () => Promise<void>) {
    const wrong = !email.trim() ? "missing" : atProvider ? null : serverProblem(servers);
    if (wrong) {
      haptic("error");
      return setProblem({ lead: words[wrong] });
    }
    setBusy(what);
    setTested(false);
    setProblem(null);
    try {
      await work();
    } catch (error) {
      haptic("error");
      if (trust.certificateChanged(error)) return;
      // Another server must not get the stored password without the person.
      setProblem({ lead: mailError(error).code === "MAIL_CREDENTIALS_REQUIRED" ? say.passwordNeeded : lead, error });
    } finally {
      setBusy(null);
    }
  }

  const save = () => {
    const wanted = changes();
    if (Object.keys(wanted).length === 1) return onDone();
    void run("save", say.saveFailed, async () => {
      await source.call("UpdateAccount", wanted);
      haptic("success");
      onDone();
    });
  };
  const test = () =>
    run("test", words.testFailed, async () => {
      const { ok } = await source.call("TestConnection", {
        ...wireOf(servers),
        email: email.trim(), display_name: name.trim(), auth_type: account.auth_type as Wire.CreateAccountRequest["auth_type"], username: login,
        password: password || undefined, tls_pin_sha256: trust.pin,
        ...(account.protocol === "pop3" || account.protocol === "ews" ? { protocol: account.protocol } : {}),
      });
      setTested(ok);
      if (!ok) setProblem({ lead: words.testFailed });
    });
  const remove = () =>
    Alert.alert(say.removeTitle(account.email), say.removeDetail, [
      { text: strings.mail.cancel, style: "cancel" },
      {
        text: say.remove,
        style: "destructive",
        onPress: () => {
          haptic("warning");
          setBusy("remove");
          setProblem(null);
          source.call("DeleteAccount", account.id).then(onDone, (error: unknown) => {
            setBusy(null);
            setProblem({ lead: say.removeFailed, error });
          });
        },
      },
    ]);

  const disabled = busy !== null;
  const unconfirmed = password !== "" && trust.blocked;
  return (
    <Screen testID="mail-account">
      <View style={{ gap: space.l }}>
        <GraphOffer account={account.id} />
        <TextField testID="account-email" label={words.email} inputMode="email" autoCapitalize="none" autoCorrect={false} value={email} disabled={disabled || atProvider} onChangeText={edit(setEmail)} />
        <TextField testID="account-name" label={words.name} value={name} disabled={disabled} onChangeText={edit(setName)} />
        {atProvider ? (
          <Text color="textSecondary" style={{ paddingHorizontal: space.l }}>{say.managed}</Text>
        ) : (
          <>
            <TextField testID="account-username" label={words.username} help={words.usernameHelp} autoCapitalize="none" autoCorrect={false} value={username} disabled={disabled} onChangeText={edit(setUsername)} />
            <TextField testID="account-password" label={words.password} help={words.keepPassword} secureTextEntry autoCapitalize="none" value={password} disabled={disabled} onChangeText={edit(setPassword)} />
            <TrustPanel trust={trust} />
            {exchange ? (
              <TextField testID="account-server" label={strings.mail.exchange.server} placeholder="mail.example.com" inputMode="url" autoCapitalize="none" autoCorrect={false} value={servers.imapHost} disabled={disabled} onChangeText={(host) => edit(setServers)({ ...servers, imapHost: host, smtpHost: host })} />
            ) : (
              <ServerFields servers={servers} protocol={(account.protocol ?? "imap").toUpperCase()} disabled={disabled} onChange={(change) => edit(setServers)({ ...servers, ...change })} />
            )}
          </>
        )}
        {problem ? <MailErrorNote key={problem.lead} lead={problem.lead} error={problem.error ?? null} /> : null}
        {tested ? <View style={{ paddingHorizontal: space.l }}><Status kind="done" label={words.tested} /></View> : null}
        <View style={{ paddingHorizontal: space.l, gap: space.m }}>
          <Button testID="account-save" kind="primary" wide label={words.save} busy={busy === "save"} disabled={disabled || unconfirmed} onPress={save} />
          {atProvider ? null : <Button testID="account-test" wide label={words.test} busy={busy === "test"} disabled={disabled || trust.blocked} onPress={() => void test()} />}
          <Button testID="account-remove" kind="destructive" wide label={say.remove} busy={busy === "remove"} disabled={disabled} onPress={remove} />
        </View>
      </View>
    </Screen>
  );
}
