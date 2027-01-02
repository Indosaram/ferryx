import { usePreventRemove } from "@react-navigation/native";
import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useEffect, useLayoutEffect, useRef, useState, useSyncExternalStore } from "react";
import { Alert, Keyboard, Platform, ScrollView, StyleSheet, TextInput, View } from "react-native";
import { KeyboardAvoidingView } from "react-native-keyboard-controller";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { Button, CONTENT_WIDTH, EmptyState, ErrorNote, type HeaderAction, headerActions, Icon, IconButton, type IconName, Loading, type MenuAction, MenuButton, radius, Row, space, Text, TOUCH, Touch, type, useTheme } from "../../../ui";
import type { PickedFile } from "../../chat/composer/files";
import { pickFiles } from "../../chat/composer/picking";
import { useAccounts, useMailStore, type Wire } from "../data";
import type { MailParams } from "../lists/params";
import { assistantProblem } from "../reader/message";
import { useNotices } from "../reader/Notices";
import { usePorts } from "../reader/ports";
import type { Compose, Composition, Security } from "./composition";
import { useCompositions, useWritten, type Written } from "./ComposeLayer";
import { EditorPage } from "./EditorPage";
import { MAX_PICTURE_BYTES, readFiles, sizeOf, toBase64 } from "./files";
import { type Mark, MARKS } from "./protocol";
import { RecipientField, type RecipientHandle } from "./RecipientField";
import { recipientLabel } from "./recipients";
import { composeWords as say } from "./words";

type Props = NativeStackScreenProps<MailParams, "MailCompose">;

export function ComposeScreen(props: Props) {
  const written = useWritten(props.route.params.id);
  // Its screen is on the way out.
  if (!written) return null;
  if (written.failed) return <EmptyState title={say.openFailed} action={{ label: say.retry, onPress: () => written.load() }} />;
  return written.composition ? <Composer {...props} written={written} composition={written.composition} /> : <Loading label={say.opening} />;
}

const TONES = ["professional", "friendly", "formal", "casual", "concise"] as const;
const MARK_ICONS: Record<Mark, IconName> = { bold: "bold", italic: "italic", strike: "strike", bulletList: "outline", orderedList: "numbers", blockquote: "quote" };

/** Resolves true when the person agrees. */
const agrees = ({ title, message, action }: { title: string; message: string; action: string }, destructive = false) =>
  new Promise<boolean>((resolve) =>
    Alert.alert(
      title,
      message,
      [
        { text: say.cancel, style: "cancel", onPress: () => resolve(false) },
        { text: action, style: destructive ? "destructive" : "default", onPress: () => resolve(true) },
      ],
      { onDismiss: () => resolve(false) },
    ),
  );

function Composer({ navigation, route, written, composition }: Props & { written: Written; composition: Composition }) {
  const { id } = route.params;
  const { colors } = useTheme();
  const insets = useSafeAreaInsets();
  const store = useMailStore();
  const notices = useNotices();
  const ports = usePorts();
  const compositions = useCompositions();
  const accounts = useAccounts().value ?? [];
  const now = useSyncExternalStore(composition.subscribe, composition.get);
  const { accountId, to, cc, bcc, subject, files, plain, security, busy } = now;
  const own = accounts.find((account) => account.id === accountId)?.email;
  const [copies, setCopies] = useState(cc.length + bcc.length > 0);
  const [writing, setWriting] = useState(false);
  const [format, setFormat] = useState<{ active: readonly Mark[]; link: string | null; undo: boolean; redo: boolean }>({ active: [], link: null, undo: false, redo: false });
  const [adjusting, setAdjusting] = useState(false);
  const leaving = useRef(false);
  const editor = written.editor;
  const fields = { to: useRef<RecipientHandle>(null), cc: useRef<RecipientHandle>(null), bcc: useRef<RecipientHandle>(null) };
  const signatures = useSignatures(accountId);

  useEffect(() => {
    composition.setEditor(() => editor.current!.content());
    return () => {
      composition.setEditor(null);
      compositions.close(id);
    };
  }, [composition, compositions, editor, id]);

  const finishTyping = () => {
    for (const field of ["to", "cc", "bcc"] as const) {
      const list = fields[field].current?.finish();
      if (list && list !== composition.get()[field]) composition.edit({ [field]: list });
    }
  };
  const leave = () => {
    leaving.current = true;
    if (navigation.isFocused()) navigation.goBack();
  };
  usePreventRemove(composition.encrypting(), ({ data }) => {
    if (leaving.current || written.sent) return navigation.dispatch(data.action);
    void agrees({ ...say.encrypted, action: say.discard }, true).then((yes) => {
      if (!yes) return;
      leaving.current = true;
      void compositions.discard(id).catch(() => notices.fail(say.errors.save));
      navigation.dispatch(data.action);
    });
  });

  async function send() {
    finishTyping();
    Keyboard.dismiss();
    if (await compositions.send(id)) leave();
  }
  function later() {
    finishTyping();
    Keyboard.dismiss();
    navigation.navigate("MailComposeTime", { id });
  }
  async function discard() {
    if (!(await agrees({ ...say.discarding, action: say.discard }, true))) return;
    try {
      await compositions.discard(id);
      notices.say(say.done.discarded);
    } catch {
      notices.fail(say.errors.save);
    }
    leave();
  }
  async function attach(from: "photos" | "camera" | "files") {
    try {
      const { files: more, problem } = await readFiles(await pickFiles(from), composition.get().files, own);
      if (more.length > 0) composition.edit({ files: [...composition.get().files, ...more] });
      if (problem) composition.explain(problem);
    } catch {
      composition.explain(say.errors.file);
    }
  }
  async function picture() {
    try {
      const picked: readonly PickedFile[] = await pickFiles("photos");
      for (const file of picked) {
        const bytes = file.size <= MAX_PICTURE_BYTES ? await file.bytes() : null;
        file.discard();
        if (!bytes || bytes.byteLength > MAX_PICTURE_BYTES) composition.explain(say.errors.pictureTooLarge);
        else editor.current?.run({ do: "image", src: `data:${file.type || "image/jpeg"};base64,${toBase64(bytes)}`, alt: file.name });
      }
    } catch {
      composition.explain(say.errors.file);
    }
  }
  async function adjust(tone: (typeof TONES)[number]) {
    const body = await editor.current?.content();
    if (!body?.own) return composition.explain(say.errors.toneEmpty);
    setAdjusting(true);
    try {
      const { adjusted_text: text } = await store.source.call("AdjustTone", { text: body.own, tone });
      editor.current?.run({ do: "rewrite", was: body.own, text });
    } catch (error) {
      const { text, settings } = assistantProblem(error, say.errors.tone);
      if (settings && ports.assistantSettings) notices.say(text, { label: say.open, onPress: ports.assistantSettings });
      else notices.fail(text);
    } finally {
      setAdjusting(false);
    }
  }
  function sign(signature: Wire.Signature | null) {
    composition.setSignature(signature?.id ?? null);
    editor.current?.run({ do: "signature", signature: signature && { body_html: signature.body_html, body_text: signature.body_text } });
  }
  async function sendFrom(next: string) {
    composition.edit({ accountId: next });
    try {
      const signature = (await store.source.call("ListSignatures", next)).find((one) => one.is_default) ?? null;
      if (composition.get().accountId === next) sign(signature);
    } catch {
      console.warn("[mail] the signature of the other account was not read");
    }
  }
  async function togglePlain() {
    const body = plain ? null : await editor.current?.content();
    if (body && /<(?!\/?p>|br>)[a-z]/i.test(body.html) && !(await agrees(say.plaining, true))) return;
    composition.edit({ plain: !plain });
    editor.current?.run({ do: "plain", on: !plain });
  }
  const protect = (change: Partial<Security>) => composition.edit({ security: { ...security, ...change } });

  const choose: MenuAction[] = [
    { label: say.photos, icon: "photo", onSelect: () => void attach("photos") },
    { label: say.camera, icon: "camera", onSelect: () => void attach("camera") },
    { label: say.files, icon: "document", onSelect: () => void attach("files") },
  ];
  const more: MenuAction[] = [
    { label: say.schedule, icon: "clock", onSelect: later },
    { label: say.template, icon: "document", onSelect: () => navigation.navigate("MailComposeTemplate", { id }) },
    { label: say.receipt, icon: "check", selected: now.receipt, onSelect: () => composition.edit({ receipt: !now.receipt }) },
    { label: say.plain, icon: "textSize", selected: plain, onSelect: () => void togglePlain() },
    { label: say.pgp, icon: "lock", selected: security.pgp, onSelect: () => protect({ pgp: !security.pgp, smimeSign: false, smimeEncrypt: false }) },
    { label: say.smimeSign, icon: "lock", selected: security.smimeSign, onSelect: () => protect({ smimeSign: !security.smimeSign, pgp: false }) },
    { label: say.smimeEncrypt, icon: "lock", selected: security.smimeEncrypt, onSelect: () => protect({ smimeEncrypt: !security.smimeEncrypt, pgp: false }) },
    { label: say.discard, icon: "delete", destructive: true, onSelect: () => void discard() },
  ];
  const actions = useRef({ send, choose, more });
  actions.current = { send, choose, more };
  const marks = JSON.stringify([now.receipt, plain, security]);
  useLayoutEffect(() => {
    const header: HeaderAction[] = [
      { icon: "attach", label: say.attach, menu: actions.current.choose },
      { icon: "more", label: say.more, menu: actions.current.more },
      { icon: "sendMail", label: say.send, onPress: () => void actions.current.send() },
    ];
    navigation.setOptions({ title: now.title, ...headerActions(header) });
  }, [navigation, now.title, marks, own]);

  const edge = { borderBottomWidth: StyleSheet.hairlineWidth, borderBottomColor: colors.border };
  const folded = writing && to.length > 0;
  return (
    <KeyboardAvoidingView testID="mail-compose" behavior="padding" automaticOffset style={styles.screen}>
      <View style={[styles.column, Platform.OS === "android" && { paddingBottom: insets.bottom }]} pointerEvents={busy ? "none" : "auto"}>
        {now.problem ? (
          <View style={styles.problem}>
            <ErrorNote message={now.problem} action={now.forwarded === "failed" ? { label: say.retry, onPress: () => void composition.loadForwarded() } : undefined} />
          </View>
        ) : null}
        {folded ? (
          <Touch testID="compose-folded" accessibilityLabel={`${say.to} ${to.map(recipientLabel).join(", ")}. ${subject}`} onPress={() => setWriting(false)} style={[styles.folded, edge]}>
            <Text variant="secondary" color="textSecondary" numberOfLines={1} style={styles.fill}>
              {[to.map(recipientLabel).join(", "), subject].filter(Boolean).join(" - ")}
            </Text>
            <Icon name="expand" size={18} color="textSecondary" />
          </Touch>
        ) : (
          <ScrollView style={styles.fields} keyboardShouldPersistTaps="handled">
            {accounts.length > 1 || !accountId ? (
              <View style={edge}>
                <Row
                  testID="compose-from"
                  title={own ?? say.errors.noAccount}
                  overline={say.from}
                  choices={accounts.map((account) => ({ label: account.email, selected: account.id === accountId, onSelect: () => void sendFrom(account.id) }))}
                />
              </View>
            ) : null}
            <RecipientField
              ref={fields.to}
              testID="compose-to"
              label={say.to}
              value={to}
              accountId={accountId}
              autoFocus={to.length === 0}
              onChange={(value) => composition.edit({ to: value })}
              more={copies ? undefined : { label: say.copies, onPress: () => setCopies(true) }}
            />
            {copies ? (
              <>
                <RecipientField ref={fields.cc} testID="compose-cc" label={say.cc} value={cc} accountId={accountId} onChange={(value) => composition.edit({ cc: value })} />
                <RecipientField ref={fields.bcc} testID="compose-bcc" label={say.bcc} value={bcc} accountId={accountId} onChange={(value) => composition.edit({ bcc: value })} />
              </>
            ) : null}
            <TextInput
              testID="compose-subject"
              accessibilityLabel={say.subject}
              placeholder={say.subject}
              placeholderTextColor={colors.textSecondary}
              value={subject}
              onChangeText={(text) => composition.edit({ subject: text })}
              returnKeyType="next"
              submitBehavior="submit"
              onSubmitEditing={() => editor.current?.focus()}
              selectionColor={colors.link}
              cursorColor={colors.link}
              style={[styles.subject, edge, { color: colors.text, fontSize: type.body.fontSize }]}
            />
          </ScrollView>
        )}
        <View style={styles.fill}>
          <EditorPage
            ref={editor}
            plain={plain}
            start={() => {
              const { body, start } = composition.get();
              return body ? { html: body.html } : start;
            }}
            onContent={(content, first) => composition.setBody(content, first)}
            onEvent={(event) => {
              if (event.on === "state") setFormat(event);
              else if (event.on === "focus") setWriting(event.focused);
              else composition.explain(event.on === "failed" ? say.errors.editor : say.errors.toneChanged);
            }}
          />
        </View>
        <Files now={now} composition={composition} />
        <View style={[styles.bar, { borderTopColor: colors.border }]}>
          <ScrollView horizontal keyboardShouldPersistTaps="always" showsHorizontalScrollIndicator={false}>
            {plain
              ? null
              : MARKS.map((mark) => (
                  <Tool key={mark} icon={MARK_ICONS[mark]} label={say.marks[mark]} on={format.active.includes(mark)} onPress={() => editor.current?.run({ do: "mark", mark })} />
                ))}
            {plain ? null : (
              <>
                <Tool icon="link" label={say.link.title} on={format.link !== null} onPress={() => navigation.navigate("MailComposeLink", { id, href: format.link })} />
                <Tool icon="image" label={say.picture} onPress={() => void picture()} />
              </>
            )}
            <Tool icon="undo" label={say.undoEdit} disabled={!format.undo} onPress={() => editor.current?.run({ do: "undo" })} />
            <Tool icon="redo" label={say.redoEdit} disabled={!format.redo} onPress={() => editor.current?.run({ do: "redo" })} />
            <MenuButton
              icon="signature"
              label={say.signature}
              actions={[
                { label: say.noSignature, selected: now.signatureId === null, onSelect: () => sign(null) },
                ...signatures.map((signature) => ({ label: signature.name, selected: signature.id === now.signatureId, onSelect: () => sign(signature) })),
              ]}
            />
            {adjusting ? (
              <Loading label={say.tone} />
            ) : (
              <MenuButton icon="assistant" label={say.tone} actions={TONES.map((tone) => ({ label: say.tones[tone], onSelect: () => void adjust(tone) }))} />
            )}
          </ScrollView>
          <Button testID="compose-send" kind="primary" label={say.send} busy={busy === "sending"} disabled={now.forwarded === "loading"} onPress={() => void send()} />
        </View>
      </View>
    </KeyboardAvoidingView>
  );
}

function Tool({ icon, label, on = false, disabled, onPress }: { icon: IconName; label: string; on?: boolean; disabled?: boolean; onPress: () => void }) {
  const { colors } = useTheme();
  return (
    <View style={[styles.tool, on && { backgroundColor: colors.control }]} accessibilityState={{ selected: on }}>
      <IconButton icon={icon} label={label} disabled={disabled} onPress={onPress} />
    </View>
  );
}

function Files({ now: { files, forwarded }, composition }: { now: Compose; composition: Composition }) {
  const { colors } = useTheme();
  if (files.length === 0 && forwarded !== "loading") return null;
  return (
    <ScrollView horizontal testID="compose-files" keyboardShouldPersistTaps="always" showsHorizontalScrollIndicator={false} style={styles.files} contentContainerStyle={styles.fileRow}>
      {files.map((file, at) => (
        <View key={`${at}-${file.filename}`} style={[styles.file, { backgroundColor: colors.surface, borderColor: colors.border }]}>
          <Icon name="attach" size={18} color="textSecondary" />
          <View style={styles.fileText}>
            <Text variant="secondary" numberOfLines={1}>
              {file.filename}
            </Text>
            <Text variant="caption" color="textSecondary">
              {fileSize(sizeOf(file))}
            </Text>
          </View>
          <IconButton icon="close" label={say.removeFile(file.filename)} color="textSecondary" onPress={() => composition.edit({ files: files.filter((other) => other !== file) })} />
        </View>
      ))}
      {forwarded === "loading" ? <Loading label={say.attach} /> : null}
    </ScrollView>
  );
}
const fileSize = (bytes: number) => (bytes < 1024 ? `${bytes} B` : bytes < 1024 * 1024 ? `${Math.round(bytes / 1024)} KB` : `${(bytes / 1024 / 1024).toFixed(1)} MB`);

function useSignatures(accountId: string | null): readonly Wire.Signature[] {
  const { source } = useMailStore();
  const [all, setAll] = useState<readonly Wire.Signature[]>([]);
  useEffect(() => {
    if (!accountId) return;
    let wanted = true;
    source.call("ListSignatures", accountId).then(
      (signatures) => wanted && setAll(signatures),
      () => console.warn("[mail] the signatures were not read"),
    );
    return () => void (wanted = false);
  }, [source, accountId]);
  return all;
}

const styles = StyleSheet.create({
  screen: { flex: 1 },
  column: { flex: 1, width: "100%", maxWidth: CONTENT_WIDTH, alignSelf: "center" },
  fill: { flex: 1 },
  fields: { flexGrow: 0, flexShrink: 1 },
  folded: { flexDirection: "row", alignItems: "center", gap: space.s, minHeight: TOUCH, paddingHorizontal: space.l },
  problem: { paddingHorizontal: space.l, paddingVertical: space.s },
  subject: { minHeight: TOUCH, paddingHorizontal: space.l, paddingVertical: space.m },
  bar: { flexDirection: "row", alignItems: "center", gap: space.s, paddingLeft: space.xs, paddingRight: space.m, paddingVertical: space.xs, borderTopWidth: StyleSheet.hairlineWidth },
  tool: { borderRadius: radius.control },
  files: { flexGrow: 0 },
  fileRow: { gap: space.s, paddingHorizontal: space.l, paddingVertical: space.s },
  file: { flexDirection: "row", alignItems: "center", gap: space.s, maxWidth: 260, paddingLeft: space.m, borderRadius: radius.control, borderWidth: StyleSheet.hairlineWidth },
  fileText: { flexShrink: 1 },
});
