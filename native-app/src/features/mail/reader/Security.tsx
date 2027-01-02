import { useState } from "react";
import { StyleSheet, View } from "react-native";

import { Button, ErrorNote, Icon, type IconName, space, Status, Text, TextField } from "../../../ui";
import type { Method, Protection, useSecurity } from "./useSecurity";
import { readerWords } from "./words";

const say = readerWords.security;

/** Asks before it decrypts or checks anything. Nothing for an ordinary message. */
export function Security({ security }: { security: ReturnType<typeof useSecurity> }) {
  const { pgp, smime, decrypt, verify } = security;
  const methods = (["pgp", "smime"] as const).filter((method) => security[method].encrypted || security[method].signed);
  if (methods.length === 0) return null;
  return (
    <View testID="mail-security" style={styles.section}>
      {methods.map((method) => (
        <View key={method} style={styles.method}>
          <Encryption method={method} protection={{ pgp, smime }[method]} decrypt={decrypt} />
          <Signature method={method} protection={{ pgp, smime }[method]} verify={verify} />
        </View>
      ))}
    </View>
  );
}

function Encryption({ method, protection: { encrypted }, decrypt }: { method: Method; protection: Protection; decrypt: (method: Method, passphrase?: string) => Promise<void> }) {
  const [passphrase, setPassphrase] = useState("");
  if (!encrypted) return null;
  if (encrypted.state === "open") return <Status kind="done" label={say.decrypted} />;
  const submit = () => {
    setPassphrase("");
    void decrypt(method, passphrase);
  };
  return (
    <>
      <Fact icon="lock" text={method === "pgp" ? say.pgpEncrypted : say.smimeEncrypted} />
      {encrypted.state === "failed" ? <ErrorNote message={say.decryptFailed} /> : null}
      {encrypted.state === "passphrase" ? (
        <>
          <TextField
            testID="mail-passphrase"
            label={say.passphrase}
            help={say.passphraseRequired}
            error={encrypted.wrong ? say.passphraseWrong : undefined}
            value={passphrase}
            onChangeText={setPassphrase}
            secureTextEntry
            autoFocus
            autoCapitalize="none"
            autoCorrect={false}
            autoComplete="off"
            onSubmitEditing={submit}
          />
          <Button label={say.decrypt} disabled={passphrase === ""} onPress={submit} />
        </>
      ) : (
        <Button
          testID={`mail-decrypt-${method}`}
          label={encrypted.state === "failed" ? say.retry : say.decrypt}
          busy={encrypted.state === "working"}
          onPress={() => void decrypt(method)}
        />
      )}
    </>
  );
}

function Signature({ method, protection: { signed }, verify }: { method: Method; protection: Protection; verify: (method: Method) => Promise<void> }) {
  if (!signed) return null;
  switch (signed.state) {
    case "good":
      return <Status kind="done" label={say.signedBy(signed.signer)} />;
    case "mismatch":
      return <Status kind="waiting" label={say.mismatch(signed.signer)} />;
    case "untrusted":
      return <Status kind="waiting" label={say.untrusted} />;
    case "bad":
      return <Status kind="failed" label={signed.reason ?? say.invalid} />;
    default:
      return (
        <Button
          testID={`mail-verify-${method}`}
          label={method === "pgp" ? say.verifyPgp : say.verifySmime}
          busy={signed.state === "working"}
          onPress={() => void verify(method)}
        />
      );
  }
}

const Fact = ({ icon, text }: { icon: IconName; text: string }) => (
  <View style={styles.fact}>
    <Icon name={icon} size={18} color="textSecondary" />
    <Text variant="secondary" color="textSecondary">
      {text}
    </Text>
  </View>
);

const styles = StyleSheet.create({
  section: { gap: space.l, paddingHorizontal: space.l, paddingVertical: space.s },
  method: { gap: space.s, alignItems: "flex-start" },
  fact: { flexDirection: "row", alignItems: "center", gap: space.s },
});
