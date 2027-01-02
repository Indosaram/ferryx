import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useState } from "react";
import { View } from "react-native";

import { isProtonUnsupportedOnPhone, PROVIDER_SETUP_GUIDES } from "../../../../../ui/src/mail/common/mail/mail_onboarding_config";
import { strings } from "../../../strings";
import { Button, EmptyState, haptic, Row, RowGroup, Screen, space, Status, SwitchRow, Text, TextField } from "../../../ui";
import { mailError, useMailStore, type Wire } from "../data";
import { MailErrorNote } from "./MailErrorNote";
import type { MailAccountParams } from "./screens";
import { ServerFields } from "./ServerFields";
import { isAddress, NO_SERVERS, serverProblem, type ServerForm, wireOf } from "./servers";
import { SetupStep } from "./SetupStep";
import { TrustPanel } from "./TrustPanel";
import { useServerTrust } from "./useServerTrust";

type Problem = { lead: string; error?: unknown };

/** An account with a password: a known provider, or servers that are looked up or typed in. */
export function CredentialsScreen({ navigation, route }: NativeStackScreenProps<MailAccountParams, "MailCredentials">) {
  const { provider } = route.params;
  const { source } = useMailStore();
  const say = strings.mail.credentials;
  const [email, setEmail] = useState("");
  const [password, setPassword] = useState("");
  const [name, setName] = useState("");
  const [username, setUsername] = useState("");
  const [nameTyped, setNameTyped] = useState(false);
  const [usernameTyped, setUsernameTyped] = useState(false);
  const [servers, setServers] = useState<ServerForm>(NO_SERVERS);
  const [touched, setTouched] = useState(false);
  const [protocol, setProtocol] = useState<"imap" | "pop3">("imap");
  const [deleteAfter, setDeleteAfter] = useState(false);
  const [advanced, setAdvanced] = useState(provider === "other");
  const [busy, setBusy] = useState<"test" | "add" | null>(null);
  const [tested, setTested] = useState(false);
  const [problem, setProblem] = useState<Problem | null>(null);

  /** A test speaks only for what was tested. */
  const edit = <T,>(set: (value: T) => void) => (value: T) => {
    set(value);
    setTested(false);
    setProblem(null);
  };
  const trust = useServerTrust({
    source, email, provider, servers, touched,
    apply(found, login) {
      setServers(found);
      if (login && !usernameTyped) setUsername(login);
      setTested(false);
    },
  });
  const typeServers = (change: Partial<ServerForm>) => {
    edit(setServers)({ ...servers, ...change });
    setTouched(true);
    trust.typed();
  };
  const changeProtocol = (next: "imap" | "pop3") => {
    if (next === protocol) return;
    setProtocol(next);
    setAdvanced(true);
    typeServers({ imapHost: "", imapPort: next === "pop3" ? "995" : "993", imapEncryption: "Tls" });
  };
  const leaveEmail = () => {
    // What is looked up is an IMAP server, which never fills in a POP3 one.
    if (protocol === "imap") void trust.lookUp();
    if (!nameTyped && email.includes("@")) setName(nameFrom(email));
  };

  const request = (): Wire.CreateAccountRequest => ({
    ...wireOf(servers),
    email: email.trim(),
    display_name: name.trim() || nameFrom(email),
    auth_type: "password",
    username: username.trim() || email.trim(),
    password,
    tls_pin_sha256: trust.pin,
    ...(protocol === "pop3" ? { protocol, pop3_delete_after_download: deleteAfter } : {}),
  });

  async function run(what: "test" | "add") {
    const serverWrong = serverProblem(servers);
    const wrong = !isAddress(email) ? say.badEmail : !password ? say.missing : serverWrong && say[serverWrong];
    if (wrong) {
      haptic("error");
      if (serverWrong) setAdvanced(true);
      return setProblem({ lead: wrong });
    }
    setBusy(what);
    setProblem(null);
    setTested(false);
    try {
      if (what === "test") {
        const { ok } = await source.call("TestConnection", request());
        setTested(ok);
        if (!ok) setProblem({ lead: say.testFailed });
        return;
      }
      const account = await source.call("AddAccount", request());
      const folders = await source.call("SyncFolders", account.id).then(() => true, (error: unknown) => {
        console.warn("[mail] the folders of the new account were not read", mailError(error).code);
        return false;
      });
      haptic("success");
      // Who went back meanwhile finds the account in the list.
      if (navigation.isFocused()) navigation.replace("MailAdded", { account: account.id, folders });
    } catch (error) {
      haptic("error");
      if (!trust.certificateChanged(error)) setProblem({ lead: what === "test" ? say.testFailed : say.addFailed, error });
    } finally {
      setBusy(null);
    }
  }

  const proton = isProtonUnsupportedOnPhone(provider, email, source.kind === "phone");
  if (proton && provider === "proton") return <EmptyState title="Proton Mail" message={strings.mail.setup.proton} />;
  const guide = PROVIDER_SETUP_GUIDES[provider];
  const disabled = busy !== null;
  const open = advanced || trust.discovery?.status === "manual";
  return (
    <Screen testID="mail-credentials">
      <View style={{ gap: space.l }}>
        <SetupStep step={2} />
        {guide ? (
          <View style={{ paddingHorizontal: space.l, gap: space.xs }}>
            <Text variant="headline">{guide.titleFallback}</Text>
            {guide.steps.map(([key, text], at) => (
              <Text key={key} color="textSecondary">{`${at + 1}. ${text}`}</Text>
            ))}
          </View>
        ) : null}
        <TextField testID="mail-email" label={say.email} placeholder={say.emailPlaceholder} value={email} onChangeText={edit(setEmail)} onBlur={leaveEmail} disabled={disabled}
          error={proton ? strings.mail.setup.proton : undefined} inputMode="email" autoCapitalize="none" autoComplete="email" autoCorrect={false} textContentType="username" />
        <TextField testID="mail-password" label={say.password} help={say.passwordHelp} value={password} onChangeText={edit(setPassword)} disabled={disabled} secureTextEntry autoCapitalize="none" autoComplete="current-password" textContentType="password" />
        <TextField testID="mail-name" label={say.name} value={name} disabled={disabled} autoComplete="name" onChangeText={(value) => { setNameTyped(true); edit(setName)(value); }} />
        {/* Nothing typed here may reach a server that the person did not confirm. */}
        <TrustPanel trust={trust} />
        {open ? (
          <>
            <TextField testID="mail-username" label={say.username} help={say.usernameHelp} value={username} disabled={disabled} autoCapitalize="none" autoCorrect={false} onChangeText={(value) => { setUsernameTyped(true); edit(setUsername)(value); }} />
            <RowGroup title={say.protocol} footer={protocol === "pop3" ? say.popLimits : undefined}>
              {(["imap", "pop3"] as const).map((one) => (
                <Row key={one} testID={`protocol-${one}`} title={one.toUpperCase()} selected={one === protocol} disabled={disabled} onPress={() => changeProtocol(one)} />
              ))}
            </RowGroup>
            {protocol === "pop3" ? (
              <RowGroup>
                <SwitchRow title={say.popDelete} detail={say.popDeleteDetail} on={deleteAfter} disabled={disabled} onChange={setDeleteAfter} />
              </RowGroup>
            ) : null}
            <ServerFields servers={servers} protocol={protocol.toUpperCase()} disabled={disabled} onChange={typeServers} />
          </>
        ) : (
          <Button testID="mail-advanced" kind="plain" label={say.advanced} onPress={() => setAdvanced(true)} />
        )}
        {problem ? <MailErrorNote key={problem.lead} lead={problem.lead} error={problem.error ?? null} /> : null}
        {tested ? (
          <View style={{ paddingHorizontal: space.l }}>
            <Status kind="done" label={say.tested} />
          </View>
        ) : null}
        <View style={{ paddingHorizontal: space.l, gap: space.m }}>
          <Button testID="mail-add" kind="primary" wide label={say.add} busy={busy === "add"} disabled={disabled || proton || trust.blocked} onPress={() => void run("add")} />
          <Button testID="mail-test" wide label={say.test} busy={busy === "test"} disabled={disabled || proton || trust.blocked} onPress={() => void run("test")} />
        </View>
      </View>
    </Screen>
  );
}

function nameFrom(email: string): string {
  const name = email.trim().split("@")[0] ?? "";
  return name.charAt(0).toUpperCase() + name.slice(1);
}
