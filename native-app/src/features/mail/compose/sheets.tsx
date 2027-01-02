import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useCallback, useEffect, useState } from "react";
import { Alert, StyleSheet, View } from "react-native";

import { Button, ErrorNote, Loading, Row, RowGroup, Sheet, space, Text, TextField } from "../../../ui";
import { mailError, useMailStore, type Wire } from "../data";
import type { MailParams } from "../lists/params";
import { TimeChoice } from "../lists/TimeSheet";
import { useCompositions, useWritten } from "./ComposeLayer";
import { composeWords as say } from "./words";

/** When the message goes out. */
export function ComposeTimeSheet({ navigation, route: { params } }: NativeStackScreenProps<MailParams, "MailComposeTime">) {
  const compositions = useCompositions();
  const { source } = useMailStore();
  const close = () => navigation.goBack();
  return (
    <TimeChoice
      title={say.schedule}
      note={source.kind === "phone" ? say.asksNote : undefined}
      failed={say.errors.send}
      onClose={close}
      onChoose={async (at) => {
        if (await compositions.send(params.id, at)) navigation.pop(2);
        // The message says what it lacks.
        else close();
      }}
    />
  );
}

/** A web or mail address, or null. Everything else would run as something else in the mail of the reader. */
export function linkTarget(text: string): string | null {
  const trimmed = text.trim();
  const url = /^[a-z][a-z0-9+.-]*:/i.test(trimmed) && !/^[^/]+:\d/.test(trimmed) ? trimmed : /^[^\s@/]+@[^\s@]+\.[^\s@]+$/.test(trimmed) ? `mailto:${trimmed}` : `https://${trimmed}`;
  return /^https?:\/\/[^\s/]+\.?[^\s]*$/i.test(url) || /^mailto:[^\s@]+@[^\s@]+$/i.test(url) ? url : null;
}

export function ComposeLinkSheet({ navigation, route: { params } }: NativeStackScreenProps<MailParams, "MailComposeLink">) {
  const written = useWritten(params.id);
  const [text, setText] = useState(params.href ?? "");
  const [wrong, setWrong] = useState(false);
  const set = (href: string | null) => {
    navigation.goBack();
    written?.editor.current?.run({ do: "link", href });
  };
  const add = () => {
    const href = linkTarget(text);
    if (href) set(href);
    else setWrong(true);
  };
  return (
    <Sheet title={say.link.title} onClose={() => navigation.goBack()}>
      <View style={styles.form}>
        <TextField testID="link-address" label={say.link.address} help={say.link.help} error={wrong ? say.link.invalid : undefined} value={text} onChangeText={setText} onSubmitEditing={add} keyboardType="url" autoCapitalize="none" autoCorrect={false} autoFocus />
        <View style={styles.buttons}>
          <Button testID="link-set" kind="primary" wide label={say.link.set} disabled={!text.trim()} onPress={add} />
          {params.href ? <Button wide label={say.link.remove} onPress={() => set(null)} /> : null}
        </View>
      </View>
    </Sheet>
  );
}

export function ComposeTemplateSheet({ navigation, route: { params } }: NativeStackScreenProps<MailParams, "MailComposeTemplate">) {
  const { source } = useMailStore();
  const written = useWritten(params.id);
  const [templates, setTemplates] = useState<readonly Wire.EmailTemplate[] | null>(null);
  const [failed, setFailed] = useState(false);
  const read = useCallback(() => {
    setFailed(false);
    source.call("ListTemplates").then(setTemplates, (error: unknown) => {
      console.warn("[mail] the templates were not read", mailError(error).code);
      setFailed(true);
    });
  }, [source]);
  useEffect(read, [read]);

  async function use({ subject, body_html, body_text }: Wire.EmailTemplate) {
    const composition = written?.composition;
    const editor = written?.editor.current;
    if (!composition || !editor) return;
    const put = () => {
      navigation.goBack();
      const prefix = /^(re|fwd?): /i.exec(composition.get().subject)?.[0] ?? "";
      if (subject) composition.edit({ subject: prefix + subject });
      editor.run({ do: "template", body: { body_html, body_text } });
    };
    if (!(await editor.content()).own) return put();
    Alert.alert(say.templating.title, say.templating.message, [
      { text: say.cancel, style: "cancel" },
      { text: say.templating.action, style: "destructive", onPress: put },
    ]);
  }
  return (
    <Sheet title={say.template} onClose={() => navigation.goBack()}>
      <View style={styles.list}>
        {failed ? <ErrorNote message={say.openFailed} action={{ label: say.retry, onPress: read }} /> : !templates ? <Loading label={say.template} /> : null}
        {templates?.length === 0 ? (
          <Text color="textSecondary" style={styles.none}>
            {say.noTemplates}
          </Text>
        ) : null}
        {templates && templates.length > 0 ? (
          <RowGroup>
            {templates.map((template) => (
              <Row key={template.id} testID={`template-${template.id}`} title={template.name} detail={template.subject || undefined} onPress={() => void use(template)} />
            ))}
          </RowGroup>
        ) : null}
      </View>
    </Sheet>
  );
}

const styles = StyleSheet.create({
  form: { gap: space.l, paddingBottom: space.l },
  buttons: { gap: space.m, paddingHorizontal: space.l },
  list: { gap: space.m, paddingBottom: space.l },
  none: { paddingHorizontal: space.l },
});
