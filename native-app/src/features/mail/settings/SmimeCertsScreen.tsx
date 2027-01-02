import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { Alert, Share, StyleSheet, View } from "react-native";

import { Button, EmptyState, ErrorNote, headerActions, Loading, type MenuAction, Row, RowGroup, Screen, Sheet, space, TextField } from "../../../ui";
import type { PickedFile } from "../../chat/composer/files";
import { pickFiles } from "../../chat/composer/picking";
import { toBase64 } from "../compose/files";
import { mailError, useMailStore, type Wire } from "../data";
import type { MailParams } from "../lists/params";
import { useNotices } from "../reader/Notices";
import { securityWords as say } from "./words/security";

/** S/MIME certificates for one mail account. */
export function SmimeCertsScreen({ navigation, route: { params } }: NativeStackScreenProps<MailParams, "MailSmimeCerts">) {
  const { source } = useMailStore();
  const notices = useNotices();
  const mountedRef = useRef(true);
  const reqRef = useRef(0);
  const focusedOnceRef = useRef(false);
  const busyRef = useRef(false);

  const [identities, setIdentities] = useState<readonly Wire.SmimeIdentity[] | null>(null);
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
      const list = await source.call("ListSmimeIdentities", params.accountId);
      if (!mountedRef.current || req !== reqRef.current) return;
      setIdentities(list);
    } catch (error) {
      if (!mountedRef.current || req !== reqRef.current) return;
      console.warn("[mail] S/MIME certificates were not read", mailError(error).code);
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
          label: say.smime.import,
          onPress: () => navigation.navigate("MailSmimeImport", { accountId: params.accountId }),
        },
      ]),
    );
  }, [navigation, params.accountId]);

  async function runCertAction(id: string, work: () => Promise<void>, failMessage: string) {
    if (busyRef.current) return;
    busyRef.current = true;
    setBusyId(id);
    try {
      await work();
    } catch (error) {
      console.warn("[mail] S/MIME certificate action failed", mailError(error).code);
      if (mountedRef.current) notices.fail(failMessage);
    } finally {
      busyRef.current = false;
      if (mountedRef.current) setBusyId(null);
    }
  }

  const setDefault = (identity: Wire.SmimeIdentity) =>
    runCertAction(
      identity.id,
      async () => {
        await source.call("SetDefaultSmimeIdentity", params.accountId, identity.id);
        if (!mountedRef.current) return;
        notices.say(say.smime.defaultSaved);
        await load();
      },
      say.smime.defaultFailed,
    );

  const exportCert = (identity: Wire.SmimeIdentity) =>
    runCertAction(
      identity.id,
      async () => {
        const { cert_pem } = await source.call("ExportSmimeCert", identity.id);
        await Share.share({ message: cert_pem, title: identity.email });
      },
      say.exportFailed,
    );

  const confirmDelete = (identity: Wire.SmimeIdentity) =>
    Alert.alert(say.smime.deleteTitle(identity.email), say.smime.deleteMessage, [
      { text: say.cancel, style: "cancel" },
      {
        text: say.smime.deleteAction,
        style: "destructive",
        onPress: () =>
          void runCertAction(
            identity.id,
            async () => {
              await source.call("DeleteSmimeIdentity", identity.id);
              if (!mountedRef.current) return;
              notices.say(say.smime.deleted);
              await load();
            },
            say.smime.deleteFailed,
          ),
      },
    ]);

  const actionsOf = (identity: Wire.SmimeIdentity): MenuAction[] => [
    ...(!identity.is_default ? [{ label: say.setDefault, icon: "check" as const, onSelect: () => void setDefault(identity) }] : []),
    { label: say.smime.exportCert, icon: "share", onSelect: () => void exportCert(identity) },
    { label: say.smime.deleteAction, icon: "delete", destructive: true, onSelect: () => confirmDelete(identity) },
  ];

  if (!identities) {
    return failed ? (
      <EmptyState title={say.smime.loadFailed} action={{ label: say.retry, onPress: () => void load() }} />
    ) : (
      <Loading label={say.smime.loading} />
    );
  }

  return (
    <Screen testID="mail-smime-certs">
      <View style={styles.body}>
        {failed ? <ErrorNote message={say.smime.loadFailed} action={{ label: say.retry, onPress: () => void load() }} /> : null}
        {identities.length === 0 ? (
          <EmptyState
            title={say.smime.emptyTitle}
            message={say.smime.emptyMessage}
            action={{ label: say.smime.import, onPress: () => navigation.navigate("MailSmimeImport", { accountId: params.accountId }) }}
          />
        ) : (
          <RowGroup>
            {identities.map((identity) => (
              <Row
                key={identity.id}
                testID={`smime-cert-${identity.id}`}
                icon="document"
                title={identity.is_default ? `${identity.email} (${say.defaultLabel})` : identity.email}
                detail={identity.subject || identity.issuer || undefined}
                disabled={busyId === identity.id}
                choices={actionsOf(identity)}
              />
            ))}
          </RowGroup>
        )}
      </View>
    </Screen>
  );
}

/** Imports a PKCS#12 (.p12 or .pfx) S/MIME certificate bundle from a picked file. */
export function ImportSmimeSheet({ navigation, route: { params } }: NativeStackScreenProps<MailParams, "MailSmimeImport">) {
  const { source } = useMailStore();
  const notices = useNotices();
  const mountedRef = useRef(true);
  const busyRef = useRef(false);
  // Keep the picked handle outside state so private key bytes are never stored in React state.
  const fileRef = useRef<PickedFile | null>(null);

  const [fileName, setFileName] = useState<string | null>(null);
  const [password, setPassword] = useState("");
  const [busy, setBusy] = useState(false);
  const [problem, setProblem] = useState<string | null>(null);

  const clearFile = useCallback(() => {
    fileRef.current?.discard();
    fileRef.current = null;
  }, []);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      clearFile();
    };
  }, [clearFile]);

  const close = () => {
    setPassword("");
    clearFile();
    setFileName(null);
    navigation.goBack();
  };

  const pickCertFile = async () => {
    if (busyRef.current) return;
    setProblem(null);
    try {
      const picked = await pickFiles("files");
      const first = picked[0];
      for (const extra of picked.slice(1)) extra.discard();
      if (!first) return;
      if (!mountedRef.current) {
        first.discard();
        return;
      }
      clearFile();
      fileRef.current = first;
      setFileName(first.name);
    } catch {
      if (mountedRef.current) {
        clearFile();
        setFileName(null);
        setProblem(say.fileReadFailed);
      }
    }
  };

  const submit = async () => {
    const file = fileRef.current;
    if (!file || busyRef.current) return;
    const secret = password;
    busyRef.current = true;
    setBusy(true);
    setProblem(null);
    let encoded: string;
    try {
      encoded = toBase64(await file.bytes());
    } catch {
      clearFile();
      busyRef.current = false;
      if (mountedRef.current) {
        setFileName(null);
        setProblem(say.fileReadFailed);
        setBusy(false);
      }
      return;
    }
    try {
      await source.call("ImportSmimeIdentity", { account_id: params.accountId, p12_data: encoded, password: secret });
      clearFile();
      if (!mountedRef.current) return;
      setFileName(null);
      notices.say(say.smime.imported);
      navigation.goBack();
    } catch (error) {
      console.warn("[mail] S/MIME certificate import failed", mailError(error).code);
      if (mountedRef.current) setProblem(say.smime.importFailed);
    } finally {
      busyRef.current = false;
      if (mountedRef.current) setBusy(false);
    }
  };

  return (
    <Sheet title={say.smime.importTitle} onClose={close}>
      <View style={styles.form}>
        {problem ? <ErrorNote message={problem} /> : null}
        <RowGroup>
          <Row
            testID="smime-import-file"
            icon="document"
            title={say.smime.chooseFile}
            detail={fileName ?? say.smime.noFile}
            disabled={busy}
            onPress={() => void pickCertFile()}
          />
        </RowGroup>
        <TextField
          testID="smime-import-passphrase"
          label={say.smime.passphraseLabel}
          help={say.smime.passphraseHelp}
          value={password}
          onChangeText={(next) => {
            setPassword(next);
            setProblem(null);
          }}
          secureTextEntry
          disabled={busy}
          autoCapitalize="none"
          autoCorrect={false}
        />
        <View style={styles.actions}>
          <Button
            testID="smime-import-submit"
            kind="primary"
            wide
            label={say.smime.importAction}
            busy={busy}
            disabled={!fileName || busy}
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
