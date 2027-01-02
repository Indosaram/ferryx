import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { Alert, StyleSheet, View } from "react-native";

import { Button, ErrorNote, type MenuAction, Row, RowGroup, Screen, space, SwitchRow, TextField } from "../../../ui";
import { mailError, useAccounts, useMailStore, type Wire } from "../data";
import type { MailParams } from "../lists/params";
import { useNotices } from "../reader/Notices";
import { signatureWords as say } from "./words/signatures";

type Props = NativeStackScreenProps<MailParams, "MailSignature">;
type BodyItem = { body_html: string; body_text: string };

const ENTITIES: Record<string, string> = {
  nbsp: " ",
  amp: "&",
  lt: "<",
  gt: ">",
  quot: '"',
  apos: "'",
};

/** Plain text from stored HTML without a DOM parser. */
export function htmlToText(html: string): string {
  return html
    .replace(/<(script|style)\b[^>]*>[\s\S]*?<\/\1>/gi, "")
    .replace(/<br\s*\/?>/gi, "\n")
    .replace(/<\/(?:p|div|li|tr|h[1-6]|blockquote)>/gi, "\n")
    .replace(/<[^>]+>/g, "")
    .replace(/&(#x[0-9a-f]+|#\d+|[a-z]+);/gi, (match, code: string) => {
      if (code.startsWith("#")) {
        const point = /^#x/i.test(code) ? parseInt(code.slice(2), 16) : parseInt(code.slice(1), 10);
        return point <= 0x10ffff ? String.fromCodePoint(point) : "";
      }
      return ENTITIES[code.toLowerCase()] ?? match;
    })
    .replace(/\r\n?/g, "\n")
    .replace(/\n{3,}/g, "\n\n")
    .trim();
}

function escapeHtml(text: string): string {
  return text
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#39;");
}

/** Escaped paragraph HTML from plain text. */
export function textToHtml(text: string): string {
  const trimmed = text.replace(/\r\n?/g, "\n").trim();
  if (!trimmed) return "";
  return trimmed
    .split(/\n{2,}/)
    .map((block) => `<p>${escapeHtml(block).replace(/\n/g, "<br>")}</p>`)
    .join("");
}

export function initialBodyText(item: BodyItem | undefined): string {
  if (!item) return "";
  return item.body_text.trim() ? item.body_text : htmlToText(item.body_html);
}

/** Keeps the original HTML when the plain text was not edited. */
export function resolvedBody(text: string, original: BodyItem | undefined): BodyItem {
  const initial = initialBodyText(original);
  if (original && text === initial) {
    return {
      body_html: original.body_html,
      body_text: original.body_text.trim() ? original.body_text : initial,
    };
  }
  const trimmed = text.trim();
  return { body_html: textToHtml(trimmed), body_text: trimmed };
}

export function hasRichHtml(item: BodyItem | undefined): boolean {
  if (!item || !item.body_html.trim()) return false;
  return item.body_html.trim() !== textToHtml(initialBodyText(item));
}

export function SignatureScreen({ navigation, route }: Props) {
  const existing = route.params?.signature;
  const { source } = useMailStore();
  const accounts = useAccounts();
  const notices = useNotices();
  const initialText = initialBodyText(existing);
  const [name, setName] = useState(existing?.name ?? "");
  const [body, setBody] = useState(initialText);
  const [accountId, setAccountId] = useState<string | null>(existing ? existing.account_id : (route.params?.accountId ?? null));
  const [isDefault, setIsDefault] = useState(existing?.is_default ?? false);
  const [saving, setSaving] = useState(false);
  const [deleting, setDeleting] = useState(false);
  const [problem, setProblem] = useState<string | null>(null);
  const mounted = useRef(true);
  const busyRef = useRef(false);

  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);

  useLayoutEffect(() => {
    navigation.setOptions({ title: existing ? say.signatures.editTitle : say.signatures.newTitle });
  }, [navigation, existing]);

  const busy = saving || deleting;
  const bodyPresent = Boolean(body.trim()) || (Boolean(existing?.body_html.trim()) && body === initialText);
  const canSave = Boolean(name.trim()) && bodyPresent;
  const richKept = Boolean(existing && body === initialText && hasRichHtml(existing));

  async function save() {
    if (busyRef.current) return;
    if (!canSave) {
      setProblem(say.signatures.fillRequired);
      return;
    }
    busyRef.current = true;
    setSaving(true);
    setProblem(null);
    const { body_html, body_text } = resolvedBody(body, existing);
    const request: Wire.CreateSignatureRequest = {
      ...(accountId ? { account_id: accountId } : {}),
      name: name.trim(),
      body_html,
      body_text,
      is_default: isDefault,
    };
    try {
      if (existing) await source.call("UpdateSignature", existing.id, request);
      else await source.call("CreateSignature", request);
      if (mounted.current) navigation.goBack();
    } catch (error) {
      console.warn("[mail] the signature was not saved", mailError(error).code);
      if (mounted.current) setProblem(say.signatures.saveFailed);
    } finally {
      busyRef.current = false;
      if (mounted.current) setSaving(false);
    }
  }

  async function remove() {
    if (!existing || busyRef.current) return;
    busyRef.current = true;
    setDeleting(true);
    setProblem(null);
    try {
      await source.call("DeleteSignature", existing.id);
      if (mounted.current) {
        notices.say(say.signatures.deleted);
        navigation.goBack();
      }
    } catch (error) {
      console.warn("[mail] the signature was not deleted", mailError(error).code);
      if (mounted.current) setProblem(say.signatures.deleteFailed);
    } finally {
      busyRef.current = false;
      if (mounted.current) setDeleting(false);
    }
  }

  function confirmDelete() {
    if (!existing || busyRef.current) return;
    Alert.alert(say.signatures.deleteTitle(existing.name), say.cannotUndo, [
      { text: say.cancel, style: "cancel" },
      { text: say.delete, style: "destructive", onPress: () => void remove() },
    ]);
  }

  const accountList = accounts.value ?? [];
  const accountChoices: MenuAction[] = [
    { label: say.signatures.allAccounts, selected: accountId === null, onSelect: () => setAccountId(null) },
    ...accountList.map((account) => ({
      label: account.email,
      selected: accountId === account.id,
      onSelect: () => setAccountId(account.id),
    })),
  ];
  const accountLabel = accountList.find((account) => account.id === accountId)?.email ?? say.signatures.allAccounts;

  return (
    <Screen testID="mail-signature-edit">
      <View style={styles.form}>
        {problem ? <ErrorNote message={problem} /> : null}
        <TextField
          testID="signature-name"
          label={say.signatures.name}
          placeholder={say.signatures.namePlaceholder}
          value={name}
          onChangeText={(text) => {
            setName(text);
            if (problem) setProblem(null);
          }}
          disabled={busy}
        />
        <TextField
          testID="signature-body"
          label={say.signatures.body}
          placeholder={say.signatures.bodyPlaceholder}
          help={richKept ? say.signatures.richKept : undefined}
          value={body}
          onChangeText={(text) => {
            setBody(text);
            if (problem) setProblem(null);
          }}
          multiline
          disabled={busy}
        />
        <RowGroup>
          {accountList.length > 0 ? (
            <Row testID="signature-account" title={say.signatures.account} value={accountLabel} choices={accountChoices} disabled={busy} />
          ) : null}
          <SwitchRow
            testID="signature-default"
            title={say.signatures.defaultTitle}
            detail={say.signatures.defaultDetail}
            on={isDefault}
            onChange={setIsDefault}
            disabled={busy}
          />
        </RowGroup>
        <View style={styles.actions}>
          <Button testID="signature-save" kind="primary" wide label={say.save} busy={saving} disabled={!canSave || busy} onPress={() => void save()} />
        </View>
        {existing ? (
          <RowGroup>
            <Row testID="signature-delete" title={say.signatures.deleteAction} icon="delete" destructive disabled={busy} onPress={confirmDelete} />
          </RowGroup>
        ) : null}
      </View>
    </Screen>
  );
}

const styles = StyleSheet.create({
  form: { gap: space.l },
  actions: { paddingHorizontal: space.l },
});
