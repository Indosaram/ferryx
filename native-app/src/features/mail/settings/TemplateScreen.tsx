import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { Alert, StyleSheet, View } from "react-native";

import { Button, ErrorNote, Row, RowGroup, Screen, space, TextField } from "../../../ui";
import { mailError, useMailStore, type Wire } from "../data";
import type { MailParams } from "../lists/params";
import { useNotices } from "../reader/Notices";
import { hasRichHtml, initialBodyText, resolvedBody } from "./SignatureScreen";
import { signatureWords as say } from "./words/signatures";

type Props = NativeStackScreenProps<MailParams, "MailTemplate">;

export function TemplateScreen({ navigation, route }: Props) {
  const existing = route.params?.template;
  const { source } = useMailStore();
  const notices = useNotices();
  const initialText = initialBodyText(existing);
  const [name, setName] = useState(existing?.name ?? "");
  const [subject, setSubject] = useState(existing?.subject ?? "");
  const [body, setBody] = useState(initialText);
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
    navigation.setOptions({ title: existing ? say.templates.editTitle : say.templates.newTitle });
  }, [navigation, existing]);

  const busy = saving || deleting;
  const bodyPresent = Boolean(body.trim()) || (Boolean(existing?.body_html.trim()) && body === initialText);
  const canSave = Boolean(name.trim()) && bodyPresent;
  const richKept = Boolean(existing && body === initialText && hasRichHtml(existing));

  async function save() {
    if (busyRef.current) return;
    if (!canSave) {
      setProblem(say.templates.fillRequired);
      return;
    }
    busyRef.current = true;
    setSaving(true);
    setProblem(null);
    const { body_html, body_text } = resolvedBody(body, existing);
    const request: Wire.CreateTemplateRequest = {
      name: name.trim(),
      subject: subject.trim(),
      body_html,
      body_text,
    };
    try {
      if (existing) await source.call("UpdateTemplate", existing.id, request);
      else await source.call("CreateTemplate", request);
      if (mounted.current) navigation.goBack();
    } catch (error) {
      console.warn("[mail] the template was not saved", mailError(error).code);
      if (mounted.current) setProblem(say.templates.saveFailed);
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
      await source.call("DeleteTemplate", existing.id);
      if (mounted.current) {
        notices.say(say.templates.deleted);
        navigation.goBack();
      }
    } catch (error) {
      console.warn("[mail] the template was not deleted", mailError(error).code);
      if (mounted.current) setProblem(say.templates.deleteFailed);
    } finally {
      busyRef.current = false;
      if (mounted.current) setDeleting(false);
    }
  }

  function confirmDelete() {
    if (!existing || busyRef.current) return;
    Alert.alert(say.templates.deleteTitle(existing.name), say.cannotUndo, [
      { text: say.cancel, style: "cancel" },
      { text: say.delete, style: "destructive", onPress: () => void remove() },
    ]);
  }

  return (
    <Screen testID="mail-template-edit">
      <View style={styles.form}>
        {problem ? <ErrorNote message={problem} /> : null}
        <TextField
          testID="template-name"
          label={say.templates.name}
          placeholder={say.templates.namePlaceholder}
          value={name}
          onChangeText={(text) => {
            setName(text);
            if (problem) setProblem(null);
          }}
          disabled={busy}
        />
        <TextField
          testID="template-subject"
          label={say.templates.subject}
          placeholder={say.templates.subjectPlaceholder}
          value={subject}
          onChangeText={setSubject}
          disabled={busy}
        />
        <TextField
          testID="template-body"
          label={say.templates.body}
          placeholder={say.templates.bodyPlaceholder}
          help={richKept ? say.templates.richKept : undefined}
          value={body}
          onChangeText={(text) => {
            setBody(text);
            if (problem) setProblem(null);
          }}
          multiline
          disabled={busy}
        />
        <View style={styles.actions}>
          <Button testID="template-save" kind="primary" wide label={say.save} busy={saving} disabled={!canSave || busy} onPress={() => void save()} />
        </View>
        {existing ? (
          <RowGroup>
            <Row testID="template-delete" title={say.templates.deleteAction} icon="delete" destructive disabled={busy} onPress={confirmDelete} />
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
