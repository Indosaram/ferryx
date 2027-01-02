import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { Alert, Share, StyleSheet, View } from "react-native";

import { Button, EmptyState, ErrorNote, headerActions, Loading, type MenuAction, Row, RowGroup, Screen, Sheet, space, TextField } from "../../../ui";
import { pickFiles } from "../../chat/composer/picking";
import { mailError, useMailStore, type Wire } from "../data";
import type { MailParams } from "../lists/params";
import { useNotices } from "../reader/Notices";
import { securityWords as say } from "./words/security";

/** PGP keys for one mail account. */
export function PgpKeysScreen({ navigation, route: { params } }: NativeStackScreenProps<MailParams, "MailPgpKeys">) {
  const { source } = useMailStore();
  const notices = useNotices();
  const mountedRef = useRef(true);
  const reqRef = useRef(0);
  const focusedOnceRef = useRef(false);
  const busyRef = useRef(false);

  const [keys, setKeys] = useState<readonly Wire.PgpKeyInfo[] | null>(null);
  const [failed, setFailed] = useState(false);
  const [busyId, setBusyId] = useState<string | null>(null);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const load = useCallback(async () => {
    const req = ++reqRef.current;
    setFailed(false);
    try {
      const list = await source.call("ListPgpKeys", params.accountId);
      if (!mountedRef.current || req !== reqRef.current) return;
      setKeys(list);
    } catch (error) {
      if (!mountedRef.current || req !== reqRef.current) return;
      console.warn("[mail] PGP keys were not read", mailError(error).code);
      setFailed(true);
    }
  }, [source, params.accountId]);

  useEffect(() => {
    void load();
    return navigation.addListener("focus", () => {
      if (focusedOnceRef.current) void load();
      focusedOnceRef.current = true;
    });
  }, [navigation, load]);

  useLayoutEffect(() => {
    navigation.setOptions(
      headerActions([
        {
          icon: "add",
          label: say.pgp.add,
          menu: [
            { label: say.pgp.generate, icon: "lock", onSelect: () => navigation.navigate("MailPgpGenerate", params) },
            { label: say.pgp.import, icon: "document", onSelect: () => navigation.navigate("MailPgpImport", { accountId: params.accountId }) },
          ],
        },
      ]),
    );
  }, [navigation, params]);

  async function runKeyAction(keyId: string, work: () => Promise<void>, failMessage: string) {
    if (busyRef.current) return;
    busyRef.current = true;
    setBusyId(keyId);
    try {
      await work();
    } catch (error) {
      console.warn("[mail] PGP key action failed", mailError(error).code);
      if (mountedRef.current) notices.fail(failMessage);
    } finally {
      busyRef.current = false;
      if (mountedRef.current) setBusyId(null);
    }
  }

  const setDefault = (key: Wire.PgpKeyInfo) =>
    runKeyAction(
      key.id,
      async () => {
        await source.call("SetDefaultPgpKey", params.accountId, key.id);
        if (!mountedRef.current) return;
        notices.say(say.pgp.defaultSaved);
        await load();
      },
      say.pgp.defaultFailed,
    );

  const exportKey = (key: Wire.PgpKeyInfo, includePrivate: boolean) =>
    runKeyAction(
      key.id,
      async () => {
        const { key_data } = await source.call("ExportPgpKey", key.id, includePrivate);
        await Share.share({ message: key_data, title: key.email });
      },
      say.exportFailed,
    );

  const confirmExportPrivate = (key: Wire.PgpKeyInfo) =>
    Alert.alert(say.pgp.exportPrivateTitle, say.pgp.exportPrivateMessage, [
      { text: say.cancel, style: "cancel" },
      { text: say.pgp.exportPrivateAction, style: "destructive", onPress: () => void exportKey(key, true) },
    ]);

  const confirmDelete = (key: Wire.PgpKeyInfo) =>
    Alert.alert(
      key.is_private ? say.pgp.deletePairTitle(key.email) : say.pgp.deletePublicTitle(key.email),
      key.is_private ? say.pgp.deletePairMessage : say.pgp.deletePublicMessage,
      [
        { text: say.cancel, style: "cancel" },
        {
          text: say.pgp.deleteAction,
          style: "destructive",
          onPress: () =>
            void runKeyAction(
              key.id,
              async () => {
                await source.call("DeletePgpKey", key.id);
                if (!mountedRef.current) return;
                notices.say(say.pgp.deleted);
                await load();
              },
              say.pgp.deleteFailed,
            ),
        },
      ],
    );

  const actionsOf = (key: Wire.PgpKeyInfo): MenuAction[] => [
    ...(!key.is_default ? [{ label: say.setDefault, icon: "check" as const, onSelect: () => void setDefault(key) }] : []),
    { label: say.pgp.exportPublic, icon: "share", onSelect: () => void exportKey(key, false) },
    ...(key.is_private ? [{ label: say.pgp.exportPrivate, icon: "share" as const, onSelect: () => confirmExportPrivate(key) }] : []),
    { label: say.pgp.deleteAction, icon: "delete", destructive: true, onSelect: () => confirmDelete(key) },
  ];

  if (!keys) {
    return failed ? (
      <EmptyState title={say.pgp.loadFailed} action={{ label: say.retry, onPress: () => void load() }} />
    ) : (
      <Loading label={say.pgp.loading} />
    );
  }

  return (
    <Screen testID="mail-pgp-keys">
      <View style={styles.body}>
        {failed ? <ErrorNote message={say.pgp.loadFailed} action={{ label: say.retry, onPress: () => void load() }} /> : null}
        {keys.length === 0 ? (
          <EmptyState
            title={say.pgp.emptyTitle}
            message={say.pgp.emptyMessage}
            action={{ label: say.pgp.generate, onPress: () => navigation.navigate("MailPgpGenerate", params) }}
          />
        ) : (
          <RowGroup>
            {keys.map((key) => (
              <Row
                key={key.id}
                testID={`pgp-key-${key.id}`}
                icon="lock"
                overline={key.is_private ? say.pgp.keypair : say.pgp.publicKey}
                title={key.is_default ? `${key.email} (${say.defaultLabel})` : key.email}
                detail={key.fingerprint}
                disabled={busyId === key.id}
                choices={actionsOf(key)}
              />
            ))}
          </RowGroup>
        )}
      </View>
    </Screen>
  );
}

/** Generates a 2048-bit RSA PGP keypair for the account. */
export function GeneratePgpSheet({ navigation, route: { params } }: NativeStackScreenProps<MailParams, "MailPgpGenerate">) {
  const { source } = useMailStore();
  const notices = useNotices();
  const mountedRef = useRef(true);
  const busyRef = useRef(false);

  const [email, setEmail] = useState(params.email);
  const [passphrase, setPassphrase] = useState("");
  const [busy, setBusy] = useState(false);
  const [problem, setProblem] = useState<string | null>(null);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const submit = async () => {
    const trimmed = email.trim();
    if (!trimmed || busyRef.current) return;
    busyRef.current = true;
    setBusy(true);
    setProblem(null);
    try {
      await source.call("GeneratePgpKey", { account_id: params.accountId, email: trimmed, name: trimmed, key_type: "rsa2048", ...(passphrase ? { passphrase } : {}) });
      if (!mountedRef.current) return;
      notices.say(say.pgp.generated);
      navigation.goBack();
    } catch (error) {
      console.warn("[mail] PGP key generation failed", mailError(error).code);
      if (mountedRef.current) setProblem(say.pgp.generateFailed);
    } finally {
      busyRef.current = false;
      if (mountedRef.current) setBusy(false);
    }
  };

  return (
    <Sheet title={say.pgp.generateTitle} onClose={() => navigation.goBack()}>
      <View style={styles.form}>
        {problem ? <ErrorNote message={problem} /> : null}
        <TextField
          testID="pgp-generate-email"
          label={say.pgp.emailLabel}
          help={say.pgp.emailHelp}
          value={email}
          onChangeText={(next) => {
            setEmail(next);
            setProblem(null);
          }}
          disabled={busy}
          keyboardType="email-address"
          autoCapitalize="none"
          autoCorrect={false}
          autoFocus
        />
        <TextField
          testID="pgp-generate-passphrase"
          label={say.pgp.passphraseLabel}
          help={say.pgp.passphraseHelp}
          value={passphrase}
          onChangeText={setPassphrase}
          secureTextEntry
          disabled={busy}
          autoCapitalize="none"
          autoCorrect={false}
        />
        <View style={styles.actions}>
          <Button
            testID="pgp-generate-submit"
            kind="primary"
            wide
            label={say.pgp.generateAction}
            busy={busy}
            disabled={!email.trim() || busy}
            onPress={() => void submit()}
          />
        </View>
      </View>
    </Sheet>
  );
}

/** Imports an armored PGP key pasted or picked from a file. */
export function ImportPgpSheet({ navigation, route: { params } }: NativeStackScreenProps<MailParams, "MailPgpImport">) {
  const { source } = useMailStore();
  const notices = useNotices();
  const mountedRef = useRef(true);
  const busyRef = useRef(false);

  const [keyBlock, setKeyBlock] = useState("");
  const [passphrase, setPassphrase] = useState("");
  const [busy, setBusy] = useState(false);
  const [problem, setProblem] = useState<string | null>(null);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const pickKeyFile = async () => {
    if (busyRef.current) return;
    setProblem(null);
    try {
      const picked = await pickFiles("files");
      const first = picked[0];
      for (const extra of picked.slice(1)) extra.discard();
      if (!first) return;
      try {
        const text = new TextDecoder().decode(await first.bytes());
        if (mountedRef.current) setKeyBlock(text);
      } finally {
        first.discard();
      }
    } catch {
      if (mountedRef.current) setProblem(say.fileReadFailed);
    }
  };

  const submit = async () => {
    if (!keyBlock.trim() || busyRef.current) return;
    busyRef.current = true;
    setBusy(true);
    setProblem(null);
    try {
      await source.call("ImportPgpKey", { account_id: params.accountId, key_data: keyBlock, ...(passphrase ? { passphrase } : {}) });
      if (!mountedRef.current) return;
      notices.say(say.pgp.imported);
      navigation.goBack();
    } catch (error) {
      console.warn("[mail] PGP key import failed", mailError(error).code);
      if (mountedRef.current) setProblem(say.pgp.importFailed);
    } finally {
      busyRef.current = false;
      if (mountedRef.current) setBusy(false);
    }
  };

  return (
    <Sheet title={say.pgp.importTitle} onClose={() => navigation.goBack()}>
      <View style={styles.form}>
        {problem ? <ErrorNote message={problem} /> : null}
        <TextField
          testID="pgp-import-block"
          label={say.pgp.keyBlockLabel}
          placeholder={say.pgp.keyBlockPlaceholder}
          value={keyBlock}
          onChangeText={(next) => {
            setKeyBlock(next);
            setProblem(null);
          }}
          multiline
          code
          disabled={busy}
          autoCapitalize="none"
          autoCorrect={false}
          spellCheck={false}
        />
        <TextField
          testID="pgp-import-passphrase"
          label={say.pgp.importPassphraseLabel}
          help={say.pgp.importPassphraseHelp}
          value={passphrase}
          onChangeText={setPassphrase}
          secureTextEntry
          disabled={busy}
          autoCapitalize="none"
          autoCorrect={false}
        />
        <View style={styles.actions}>
          <Button
            testID="pgp-import-file"
            kind="secondary"
            wide
            icon="document"
            label={say.pgp.chooseFile}
            disabled={busy}
            onPress={() => void pickKeyFile()}
          />
          <Button
            testID="pgp-import-submit"
            kind="primary"
            wide
            label={say.pgp.importAction}
            busy={busy}
            disabled={!keyBlock.trim() || busy}
            onPress={() => void submit()}
          />
        </View>
      </View>
    </Sheet>
  );
}

const styles = StyleSheet.create({
  body: { gap: space.m },
  form: { gap: space.l, paddingBottom: space.l },
  actions: { gap: space.m, paddingHorizontal: space.l },
});
