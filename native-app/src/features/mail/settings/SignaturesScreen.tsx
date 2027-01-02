import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { Alert, StyleSheet, View } from "react-native";

import { EmptyState, ErrorNote, headerActions, Loading, type MenuAction, Row, RowGroup, Screen, space } from "../../../ui";
import { mailError, useAccounts, useMailStore, type Wire } from "../data";
import type { MailParams } from "../lists/params";
import { useNotices } from "../reader/Notices";
import { initialBodyText } from "./SignatureScreen";
import { signatureWords as say } from "./words/signatures";

type Props = NativeStackScreenProps<MailParams, "MailSignatures">;

function previewOf(signature: Wire.Signature): string | undefined {
  const line = initialBodyText(signature).replace(/\s+/g, " ").trim();
  return line || undefined;
}

export function SignaturesScreen({ navigation }: Props) {
  const { source } = useMailStore();
  const accounts = useAccounts();
  const notices = useNotices();
  const [items, setItems] = useState<readonly Wire.Signature[] | null>(null);
  const [failed, setFailed] = useState(false);
  const [busyId, setBusyId] = useState<string | null>(null);
  const mounted = useRef(true);
  const readSeq = useRef(0);
  const loaded = useRef(false);
  const busyRef = useRef(false);

  const read = useCallback(async () => {
    const seq = ++readSeq.current;
    try {
      const list = await source.call("ListSignatures", "");
      if (!mounted.current || seq !== readSeq.current) return;
      loaded.current = true;
      setItems(list);
      setFailed(false);
    } catch (error) {
      if (!mounted.current || seq !== readSeq.current) return;
      console.warn("[mail] the signatures were not read", mailError(error).code);
      setFailed(true);
    }
  }, [source]);

  useEffect(() => {
    mounted.current = true;
    void read();
    return () => {
      mounted.current = false;
    };
  }, [read]);

  useEffect(
    () =>
      navigation.addListener("focus", () => {
        if (loaded.current) void read();
      }),
    [navigation, read],
  );

  useLayoutEffect(() => {
    navigation.setOptions({
      title: say.signatures.title,
      ...headerActions([{ icon: "add", label: say.signatures.add, onPress: () => navigation.navigate("MailSignature") }]),
    });
  }, [navigation]);

  async function makeDefault(sig: Wire.Signature) {
    if (busyRef.current || !items) return;
    busyRef.current = true;
    setBusyId(sig.id);
    const previous = items;
    setItems(previous.map((item) => (item.account_id === sig.account_id ? { ...item, is_default: item.id === sig.id } : item)));
    try {
      await source.call("UpdateSignature", sig.id, {
        ...(sig.account_id ? { account_id: sig.account_id } : {}),
        name: sig.name,
        body_html: sig.body_html,
        body_text: sig.body_text,
        is_default: true,
      });
      if (mounted.current) void read();
    } catch (error) {
      console.warn("[mail] the default signature was not changed", mailError(error).code);
      if (mounted.current) {
        setItems(previous);
        notices.fail(say.signatures.saveFailed);
      }
    } finally {
      busyRef.current = false;
      if (mounted.current) setBusyId(null);
    }
  }

  async function remove(sig: Wire.Signature) {
    if (busyRef.current || !items) return;
    busyRef.current = true;
    setBusyId(sig.id);
    const previous = items;
    setItems(previous.filter((item) => item.id !== sig.id));
    try {
      await source.call("DeleteSignature", sig.id);
      if (mounted.current) {
        notices.say(say.signatures.deleted);
        void read();
      }
    } catch (error) {
      console.warn("[mail] the signature was not deleted", mailError(error).code);
      if (mounted.current) {
        setItems(previous);
        notices.fail(say.signatures.deleteFailed);
      }
    } finally {
      busyRef.current = false;
      if (mounted.current) setBusyId(null);
    }
  }

  function confirmDelete(sig: Wire.Signature) {
    if (busyRef.current) return;
    Alert.alert(say.signatures.deleteTitle(sig.name), say.cannotUndo, [
      { text: say.cancel, style: "cancel" },
      { text: say.delete, style: "destructive", onPress: () => void remove(sig) },
    ]);
  }

  function menuOf(sig: Wire.Signature): MenuAction[] {
    return [
      { label: say.edit, icon: "edit", onSelect: () => navigation.navigate("MailSignature", { signature: sig }) },
      ...(sig.is_default ? [] : [{ label: say.signatures.makeDefault, icon: "check", onSelect: () => void makeDefault(sig) } as const]),
      { label: say.delete, icon: "delete", destructive: true, onSelect: () => confirmDelete(sig) },
    ];
  }

  if (!items) {
    return failed ? (
      <EmptyState title={say.signatures.loadFailed} action={{ label: say.retry, onPress: () => void read() }} />
    ) : (
      <Loading label={say.signatures.loading} />
    );
  }

  if (items.length === 0) {
    return (
      <EmptyState
        title={say.signatures.emptyTitle}
        message={say.signatures.emptyMessage}
        action={{ label: say.signatures.add, onPress: () => navigation.navigate("MailSignature") }}
      />
    );
  }

  const accountList = accounts.value ?? [];
  const knownIds = new Set(accountList.map((account) => account.id));
  const groups: { key: string; title?: string; items: readonly Wire.Signature[] }[] = [
    { key: "all", title: accountList.length > 0 ? say.signatures.allAccounts : undefined, items: items.filter((sig) => !sig.account_id) },
    ...accountList.map((account) => ({
      key: account.id,
      title: account.email,
      items: items.filter((sig) => sig.account_id === account.id),
    })),
    { key: "other", title: say.signatures.otherAccount, items: items.filter((sig) => sig.account_id !== null && !knownIds.has(sig.account_id)) },
  ];

  return (
    <Screen testID="mail-signatures">
      <View style={styles.list}>
        {failed ? <ErrorNote message={say.signatures.loadFailed} action={{ label: say.retry, onPress: () => void read() }} /> : null}
        {groups.map((group) =>
          group.items.length === 0 ? null : (
            <RowGroup key={group.key} title={group.title}>
              {group.items.map((sig) => (
                <Row
                  key={sig.id}
                  testID={`signature-${sig.id}`}
                  title={sig.name}
                  detail={previewOf(sig)}
                  value={sig.is_default ? say.signatures.defaultBadge : undefined}
                  opens
                  disabled={busyId === sig.id}
                  onPress={() => navigation.navigate("MailSignature", { signature: sig })}
                  menu={menuOf(sig)}
                />
              ))}
            </RowGroup>
          ),
        )}
      </View>
    </Screen>
  );
}

const styles = StyleSheet.create({ list: { gap: space.l } });
