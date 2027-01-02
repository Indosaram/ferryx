import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useState } from "react";
import { View } from "react-native";

import { strings } from "../../../strings";
import { Button, haptic, Screen, space, Status, Text, TextField } from "../../../ui";
import { useMailStore, type Wire } from "../data";
import { MailErrorNote } from "./MailErrorNote";
import type { MailAccountParams } from "./screens";
import { isAddress } from "./servers";
import { SetupStep } from "./SetupStep";

/** What the password is sent to next, once the person agrees. `redirects` counts the addresses before it. */
type Ask = { email: string; url?: string; redirects: number };

const addressesOf = ({ email, url }: Ask): string[] => {
  const domain = email.slice(email.lastIndexOf("@") + 1).trim().toLowerCase();
  return url ? [url] : [`autodiscover.${domain}`, domain];
};

/** A mailbox on an Exchange server of an organization. */
export function ExchangeScreen({ navigation }: NativeStackScreenProps<MailAccountParams, "MailExchange">) {
  const { source } = useMailStore();
  const say = strings.mail.exchange;
  const words = strings.mail.credentials;
  const [form, setForm] = useState({ email: "", password: "", username: "", name: "", server: "" });
  const [ask, setAsk] = useState<Ask | null>(null);
  const [busy, setBusy] = useState<"find" | "test" | "add" | null>(null);
  const [tested, setTested] = useState(false);
  const [problem, setProblem] = useState<{ lead: string; error: unknown } | null>(null);

  const edit = (field: keyof typeof form) => (value: string) => {
    setForm((now) => ({ ...now, [field]: value }));
    setTested(false);
    setAsk(null);
    setProblem(null);
  };
  const username = form.username.trim() || form.email.trim();

  async function run(what: NonNullable<typeof busy>, lead: string, work: () => Promise<void>) {
    setBusy(what);
    setProblem(null);
    try {
      await work();
    } catch (error) {
      haptic("error");
      setProblem({ lead, error });
    } finally {
      setBusy(null);
    }
  }

  const find = ({ email, url, redirects }: Ask) =>
    run("find", say.findFailed, async () => {
      setAsk(null);
      const found = await source.call("DiscoverExchange", { email, username, password: form.password, ...(url ? { url } : {}), ...(redirects ? { redirects } : {}) });
      if (found.status === "found") {
        setForm((now) => ({ ...now, server: found.url }));
        setTested(false);
      } else if (found.status === "redirect") setAsk({ email: found.email ?? email, redirects: redirects + 1, ...(found.url ? { url: found.url } : {}) });
      else setProblem({ lead: say.notFound, error: found.reason });
    });

  const request = (): Wire.CreateAccountRequest => {
    const server = form.server.trim();
    return {
      email: form.email.trim(),
      display_name: form.name.trim() || form.email.split("@")[0]!,
      auth_type: "password",
      protocol: "ews",
      // Exchange reads and sends at one address.
      imap_host: server, imap_port: 443, imap_encryption: "Tls",
      smtp_host: server, smtp_port: 443, smtp_encryption: "Tls",
      username,
      password: form.password,
    };
  };
  const works = async () => {
    const { ok } = await source.call("TestConnection", request());
    if (!ok) setProblem({ lead: words.testFailed, error: null });
    return ok;
  };
  const add = () =>
    run("add", words.addFailed, async () => {
      // A wrong password must not leave an account behind.
      if (!(await works())) return;
      const { id } = await source.call("AddAccount", request());
      haptic("success");
      // Who went back meanwhile finds the account in the list.
      if (navigation.isFocused()) navigation.replace("MailAdded", { account: id, folders: true });
    });

  const disabled = busy !== null;
  const known = isAddress(form.email) && form.password !== "";
  const ready = known && form.server.trim() !== "" && !disabled;
  const field = { disabled, autoCapitalize: "none", autoCorrect: false } as const;
  return (
    <Screen testID="mail-exchange">
      <View style={{ gap: space.l }}>
        <SetupStep step={2} />
        <Text color="textSecondary" style={{ paddingHorizontal: space.l }}>{say.intro}</Text>
        <TextField {...field} testID="exchange-email" label={words.email} placeholder={words.emailPlaceholder} inputMode="email" autoComplete="email" textContentType="username" value={form.email} onChangeText={edit("email")} />
        <TextField {...field} testID="exchange-password" label={words.password} secureTextEntry autoComplete="current-password" textContentType="password" value={form.password} onChangeText={edit("password")} />
        <TextField {...field} testID="exchange-username" label={say.username} value={form.username} onChangeText={edit("username")} />
        <TextField testID="exchange-name" label={words.name} disabled={disabled} value={form.name} onChangeText={edit("name")} />
        <TextField {...field} testID="exchange-server" label={say.server} placeholder="mail.example.com" inputMode="url" value={form.server} onChangeText={edit("server")} />
        {ask ? (
          <View testID="exchange-ask" style={{ paddingHorizontal: space.l, gap: space.s }}>
            <Text>{say.confirmTitle}</Text>
            {addressesOf(ask).map((address) => <Text key={address} selectable variant="mono">{address}</Text>)}
            <Button testID="exchange-confirm" label={say.confirm} onPress={() => void find(ask)} />
          </View>
        ) : (
          <View style={{ paddingHorizontal: space.l }}>
            <Button testID="exchange-find" label={say.find} busy={busy === "find"} disabled={!known || disabled} onPress={() => setAsk({ email: form.email.trim(), redirects: 0 })} />
          </View>
        )}
        {problem ? <MailErrorNote lead={problem.lead} error={problem.error} /> : null}
        {tested ? <View style={{ paddingHorizontal: space.l }}><Status kind="done" label={words.tested} /></View> : null}
        <View style={{ paddingHorizontal: space.l, gap: space.m }}>
          <Button testID="exchange-add" kind="primary" wide label={words.add} busy={busy === "add"} disabled={!ready} onPress={() => void add()} />
          <Button testID="exchange-test" wide label={words.test} busy={busy === "test"} disabled={!ready} onPress={() => void run("test", words.testFailed, async () => setTested(await works()))} />
        </View>
      </View>
    </Screen>
  );
}
