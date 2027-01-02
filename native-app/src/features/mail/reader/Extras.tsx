// The parts of the open message that are not its text: receipt, labels, note, translation, assistant.
import { useNavigation } from "@react-navigation/native";
import { useEffect, useRef, useState } from "react";
import { StyleSheet, TextInput, View } from "react-native";

import { useMailStore, type Wire } from "../data";
import { Button, ErrorNote, Icon, IconButton, Loading, Menu, radius, space, Status, Text, TextField, Touch, type, useTheme } from "../../../ui";
import { useNotices } from "./Notices";
import { usePorts } from "./ports";
import type { ReaderNavigation } from "./params";
import type { useAssistant } from "./useAssistant";
import { useOptional } from "./useLoad";
import { LANGUAGES, type useTranslation } from "./useTranslation";
import { readerWords } from "./words";

export function Receipt({ email }: { email: Wire.Email }) {
  const say = readerWords.receipt;
  const { source } = useMailStore();
  const notices = useNotices();
  const [state, setState] = useState<"asked" | "sending" | "done">("asked");
  if (!email.mdn_requested || state === "done") return null;
  async function send() {
    setState("sending");
    try {
      await source.backend("SendMdnReceipt", { emailId: email.id, accountId: email.account_id });
      setState("done");
      notices.say(say.sent);
    } catch {
      setState("asked");
      notices.fail(say.failed);
    }
  }
  return (
    <Panel testID="mail-receipt">
      <Text variant="secondary">{say.asked}</Text>
      <View style={styles.line}>
        <Button label={say.send} busy={state === "sending"} onPress={() => void send()} />
        <Button kind="plain" label={say.dismiss} disabled={state === "sending"} onPress={() => setState("done")} />
      </View>
    </Panel>
  );
}

/** `visit` changes when the person comes back from the label sheet. */
export function Labels({ email, visit }: { email: Wire.Email; visit: number }) {
  const say = readerWords.labels;
  const { source } = useMailStore();
  const notices = useNotices();
  const navigation = useNavigation<ReaderNavigation>();
  const [labels, setLabels] = useOptional(() => source.call("ListEmailLabels", email.id), [source, email.id, visit]);

  async function change(method: "AddLabelToEmail" | "RemoveLabelFromEmail", label: Wire.Label) {
    try {
      await source.call(method, email.id, label.id);
      setLabels(await source.call("ListEmailLabels", email.id));
      if (method === "RemoveLabelFromEmail") {
        notices.say(say.removed(label.name), { label: readerWords.done.undo, onPress: () => void change("AddLabelToEmail", label) });
      }
    } catch {
      notices.fail(say.failed);
    }
  }

  return (
    <View testID="mail-labels" style={styles.chips}>
      {labels?.map((label) => (
        <Menu key={label.id} actions={[{ label: say.remove(label.name), icon: "delete", destructive: true, onSelect: () => void change("RemoveLabelFromEmail", label) }]}>
          {(open) => <Chip text={label.name} dot={label.color} onPress={open} />}
        </Menu>
      ))}
      <Chip text={say.add} icon onPress={() => navigation.navigate("MailLabels", { emailId: email.id, accountId: email.account_id })} />
    </View>
  );
}

function Chip({ text, dot, icon = false, onPress }: { text: string; dot?: string; icon?: boolean; onPress: (() => void) | null }) {
  const { colors } = useTheme();
  const content = (
    <View style={[styles.chip, { borderColor: colors.border, backgroundColor: colors.surface }]}>
      {icon ? <Icon name="label" size={16} color="textSecondary" /> : null}
      {dot ? <View style={[styles.dot, { backgroundColor: dot }]} /> : null}
      <Text variant="caption">{text}</Text>
    </View>
  );
  return onPress ? (
    <Touch accessibilityLabel={text} feedback="dim" onPress={onPress} style={styles.chipTouch}>
      {content}
    </Touch>
  ) : (
    <View accessible accessibilityRole="button" accessibilityLabel={text} style={styles.chipTouch}>
      {content}
    </View>
  );
}

/** Saved when the field is left, and when the message is closed. */
export function PrivateNote({ emailId }: { emailId: string }) {
  const say = readerWords.note;
  const { source } = useMailStore();
  const { colors, scheme } = useTheme();
  const [text, setText] = useState<string | null>(null);
  const [state, setState] = useState<"loading" | "closed" | "open" | "unread">("loading");
  const [unsaved, setUnsaved] = useState(false);
  const stored = useRef("");
  const written = useRef("");

  useEffect(() => {
    let current = true;
    source.call("GetEmailNote", emailId).then(
      (note) => {
        // What was written here and is not saved yet stays, also when the connection is another one.
        if (!current || written.current !== stored.current) return;
        stored.current = written.current = note?.body ?? "";
        setText(note?.body ?? "");
        setState(note?.body ? "open" : "closed");
      },
      () => current && setState("unread"),
    );
    return () => {
      current = false;
    };
  }, [source, emailId]);

  const save = useRef(async () => {});
  const saving = useRef(Promise.resolve());
  save.current = () => {
    // One after the other, each with what is written by then.
    saving.current = saving.current.then(async () => {
      const body = written.current;
      if (body.trim() === stored.current.trim()) return setUnsaved(false);
      try {
        await source.call("SetEmailNote", emailId, body);
        stored.current = body;
        setUnsaved(false);
        if (body.trim() === "") setState("closed");
      } catch {
        setUnsaved(true);
      }
    });
    return saving.current;
  };
  useEffect(() => () => void save.current(), []);

  if (state === "loading") return null;
  if (state === "unread") {
    return (
      <Text variant="caption" color="textSecondary" style={styles.inset}>
        {say.loadFailed}
      </Text>
    );
  }
  if (state === "closed") {
    return (
      <View style={styles.start}>
        <Button kind="plain" icon="edit" label={say.add} onPress={() => setState("open")} />
      </View>
    );
  }
  return (
    <View style={styles.note}>
      <Text variant="caption" color="textSecondary" accessible={false}>
        {say.label}
      </Text>
      <TextInput
        testID="mail-note"
        accessibilityLabel={say.label}
        value={text ?? ""}
        multiline
        autoFocus={text === ""}
        keyboardAppearance={scheme}
        onChangeText={(next) => {
          written.current = next;
          setText(next);
        }}
        onBlur={() => void save.current()}
        style={[styles.noteField, { fontSize: type.secondary.fontSize, color: colors.text, borderColor: colors.inputBorder, backgroundColor: colors.surface }]}
      />
      {unsaved ? <ErrorNote message={say.saveFailed} action={{ label: readerWords.retry, onPress: () => void save.current() }} /> : null}
    </View>
  );
}

export function TranslationBar({ translation }: { translation: ReturnType<typeof useTranslation> }) {
  const say = readerWords.translation;
  const { working, shown, to, start, clear } = translation;
  if (working) return <Loading inline label={say.working} />;
  if (!shown) return null;
  const languages = Object.entries(LANGUAGES).map(([code, name]) => ({ label: name, selected: code === to, onSelect: () => void start(code) }));
  return (
    <Panel testID="mail-translation">
      <View style={styles.line}>
        <Icon name="translate" size={18} color="textSecondary" />
        <Text variant="secondary" style={styles.grow}>
          {say.status(LANGUAGES[shown.from] ?? shown.from, LANGUAGES[shown.to] ?? shown.to)}
        </Text>
        <IconButton icon="close" label={say.close} color="textSecondary" onPress={clear} />
      </View>
      <Menu actions={languages}>{(open) => <Chip text={say.into} onPress={open} />}</Menu>
    </Panel>
  );
}

export function AssistantPanel({ assistant }: { assistant: ReturnType<typeof useAssistant> }) {
  const say = readerWords.assistant;
  const { assistantSettings } = usePorts();
  const [folded, setFolded] = useState(false);
  const { working, summary, category, problem, dismiss } = assistant;
  return (
    <>
      {working.size > 0 ? <Loading inline label={say.working} /> : null}
      {problem ? (
        <ErrorNote message={problem.text} action={problem.settings && assistantSettings ? { label: say.settings, onPress: assistantSettings } : undefined} />
      ) : null}
      {category ? <View style={styles.inset}><Status kind="done" label={say.categoryLabel(say.category[category] ?? category)} /></View> : null}
      {problem || category ? (
        <View style={styles.start}>
          <Button kind="plain" label={say.dismiss} onPress={dismiss} />
        </View>
      ) : null}
      {summary !== null ? (
        <Panel testID="mail-summary">
          <Touch accessibilityState={{ expanded: !folded }} feedback="dim" onPress={() => setFolded(!folded)} style={styles.summaryHead}>
            <Text variant="headline" style={styles.grow}>
              {say.summary}
            </Text>
            <Icon name={folded ? "expand" : "collapse"} color="textSecondary" />
          </Touch>
          {folded ? null : (
            <Text variant="secondary" selectable>
              {summary}
            </Text>
          )}
        </Panel>
      ) : null}
    </>
  );
}

export type QuickReplyProps = {
  onCompose?: (body: string) => void;
  /** Resolves to true when the reply is on its way. */
  onSend: (text: string, all: boolean) => Promise<boolean>;
};

export function QuickReply({ onCompose, onSend }: QuickReplyProps) {
  const say = readerWords.quickReply;
  const { colors } = useTheme();
  const [text, setText] = useState("");
  const [open, setOpen] = useState(false);
  const [sending, setSending] = useState<"one" | "all" | null>(null);
  const blank = text.trim() === "";

  async function send(all: boolean) {
    setSending(all ? "all" : "one");
    const sent = await onSend(text, all);
    setSending(null);
    if (!sent) return;
    setText("");
    setOpen(false);
  }

  if (!open) {
    return (
      <Touch testID="mail-quick-reply" accessibilityLabel={say.label} onPress={() => setOpen(true)} style={[styles.folded, { borderColor: colors.inputBorder, backgroundColor: colors.surface }]}>
        <Text color={blank ? "textSecondary" : "text"} numberOfLines={1}>
          {blank ? say.placeholder : text}
        </Text>
      </Touch>
    );
  }
  return (
    <View style={styles.reply}>
      <TextField testID="mail-quick-reply-text" label={say.label} multiline autoFocus disabled={sending !== null} value={text} onChangeText={setText} />
      <View style={[styles.line, styles.inset]}>
        <Button kind="primary" icon="reply" label={say.reply} disabled={blank || sending === "all"} busy={sending === "one"} onPress={() => void send(false)} />
        <Button icon="replyAll" label={say.replyAll} disabled={blank || sending === "one"} busy={sending === "all"} onPress={() => void send(true)} />
        {onCompose ? (
          <IconButton
            icon="edit"
            label={say.compose}
            disabled={sending !== null}
            onPress={() => {
              onCompose(text);
              setText("");
              setOpen(false);
            }}
          />
        ) : null}
        <IconButton icon="collapse" label={say.fold} onPress={() => setOpen(false)} />
      </View>
    </View>
  );
}

function Panel({ testID, children }: { testID: string; children: React.ReactNode }) {
  const { colors } = useTheme();
  return (
    <View testID={testID} style={[styles.panel, { backgroundColor: colors.surface, borderColor: colors.border }]}>
      {children}
    </View>
  );
}

const styles = StyleSheet.create({
  panel: { gap: space.s, marginHorizontal: space.l, padding: space.m, borderRadius: radius.control, borderWidth: StyleSheet.hairlineWidth },
  line: { flexDirection: "row", flexWrap: "wrap", alignItems: "center", gap: space.s },
  grow: { flex: 1 },
  inset: { paddingHorizontal: space.l },
  start: { alignItems: "flex-start" },
  chips: { flexDirection: "row", flexWrap: "wrap", columnGap: space.s, paddingHorizontal: space.l },
  chipTouch: { minHeight: 44, justifyContent: "center" },
  chip: { flexDirection: "row", alignItems: "center", gap: space.xs + 2, paddingHorizontal: space.m, paddingVertical: space.xs + 1, borderRadius: 16, borderWidth: StyleSheet.hairlineWidth },
  dot: { width: 10, height: 10, borderRadius: 5 },
  note: { gap: space.s - 2, paddingHorizontal: space.l },
  noteField: { minHeight: 64, padding: space.m, borderWidth: 1, borderRadius: radius.control, textAlignVertical: "top" },
  summaryHead: { flexDirection: "row", alignItems: "center", minHeight: 44 },
  folded: { minHeight: 50, justifyContent: "center", marginHorizontal: space.l, paddingHorizontal: space.m, borderWidth: 1, borderRadius: radius.control },
  reply: { gap: space.m },
});
