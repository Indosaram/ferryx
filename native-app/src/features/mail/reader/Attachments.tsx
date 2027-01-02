import { useEffect, useRef, useState } from "react";
import { Alert, Image, StyleSheet, View } from "react-native";

import { safeAttachmentName } from "../../../../../ui/src/mail/app/utils/attachmentPolicy";
import { isDangerousAttachment } from "../../../../../ui/src/mail/app/utils/attachmentSafety";
import { MailError, useMailStore, type Wire } from "../data";
import { Button, Icon, IconButton, radius, space, Text, useTheme } from "../../../ui";
import { fileSize } from "./message";
import { useNotices } from "./Notices";
import { readerWords } from "./words";

const say = readerWords.attachments;
/** What the image decoder of the system shows by itself. An SVG is a document, not a picture. */
const PICTURES = new Set(["image/png", "image/jpeg", "image/jpg", "image/gif", "image/webp", "image/heic", "image/heif", "image/bmp"]);
const MAX_PICTURE = 25 * 1024 * 1024;

export function Attachments({ email, attachments }: { email: Wire.Email; attachments: readonly Wire.Attachment[] }) {
  if (attachments.length === 0) return null;
  return (
    <View testID="mail-attachments" style={styles.section}>
      <Text variant="headline" accessibilityRole="header">
        {say.title(attachments.length)}
      </Text>
      {attachments.map((attachment) => (
        <AttachmentCard key={attachment.id} email={email} attachment={attachment} />
      ))}
    </View>
  );
}

/** Resolves to true when the person agrees. */
const agree = (title: string, message: string, action: string, style?: "destructive") =>
  new Promise<boolean>((resolve) =>
    Alert.alert(
      title,
      message,
      [
        { text: say.cancel, style: "cancel", onPress: () => resolve(false) },
        { text: action, style, onPress: () => resolve(true) },
      ],
      { cancelable: true, onDismiss: () => resolve(false) },
    ),
  );

type Preview = "none" | "loading" | "failed" | { uri: string };

function AttachmentCard({ email, attachment }: { email: Wire.Email; attachment: Wire.Attachment }) {
  const { source } = useMailStore();
  const notices = useNotices();
  const { colors } = useTheme();
  const [busy, setBusy] = useState<"open" | "save" | null>(null);
  const [preview, setPreview] = useState<Preview>("none");
  const open = useRef(true);
  useEffect(() => {
    open.current = true;
    return () => {
      open.current = false;
    };
  }, []);

  const name = safeAttachmentName(attachment.filename ?? "");
  const type = attachment.mime_type.toLowerCase();
  const picture = PICTURES.has(type) && attachment.size <= MAX_PICTURE;
  const download = () => source.call("DownloadAttachment", email.account_id, email.uid, email.folder_id, attachment.part_id, name);

  async function work(kind: "open" | "save", run: () => Promise<void>, failed: string) {
    setBusy(kind);
    try {
      await run();
    } catch {
      notices.fail(failed);
    } finally {
      if (open.current) setBusy(null);
    }
  }

  const save = (token?: string) =>
    work(
      "save",
      async () => {
        if (await source.handOff(token ?? (await download()), "save", name)) notices.say(say.saved(name));
      },
      say.saveFailed,
    );

  async function openFile() {
    if (isDangerousAttachment({ filename: attachment.filename ?? "", mimeType: attachment.mime_type })) {
      // No second question while this one waits.
      setBusy("open");
      if (!(await agree(say.dangerTitle, say.danger(name), say.openAnyway, "destructive"))) return setBusy(null);
    }
    let refused: string | null = null;
    await work(
      "open",
      async () => {
        const token = await download();
        try {
          await source.handOff(token, "open", name);
        } catch (error) {
          if (!(error instanceof MailError) || error.code !== "MAIL_ATTACHMENT_BLOCKED") throw error;
          refused = token;
        }
      },
      say.openFailed,
    );
    if (refused !== null && open.current && (await agree(say.blockedTitle, say.blocked(name), say.save))) await save(refused);
  }

  async function show() {
    setPreview("loading");
    try {
      const bytes = await source.readAttachment(await download());
      if (open.current) setPreview({ uri: `data:${type};base64,${base64(bytes)}` });
    } catch {
      if (open.current) setPreview("failed");
    }
  }

  return (
    <View testID={`mail-attachment-${attachment.id}`} style={[styles.card, { backgroundColor: colors.surface, borderColor: colors.border }]}>
      <View style={styles.row}>
        <Icon name={type.startsWith("image/") ? "image" : "document"} color="textSecondary" />
        <View style={styles.words}>
          <Text numberOfLines={2}>{name}</Text>
          <Text variant="caption" color="textSecondary">
            {fileSize(attachment.size)}
          </Text>
        </View>
        <IconButton icon="download" label={`${say.save} ${name}`} disabled={busy !== null} onPress={() => void save()} />
      </View>
      {typeof preview === "object" ? (
        <Image accessibilityLabel={name} source={preview} resizeMode="contain" style={styles.picture} onError={() => setPreview("failed")} />
      ) : null}
      {preview === "failed" ? (
        <Text variant="caption" color="textSecondary" accessibilityLiveRegion="polite">
          {say.noPreview}
        </Text>
      ) : null}
      <View style={styles.actions}>
        <Button label={say.open} busy={busy !== null} onPress={() => void openFile()} />
        {picture && (preview === "none" || preview === "loading") ? (
          <Button kind="plain" label={say.preview} busy={preview === "loading"} onPress={() => void show()} />
        ) : null}
      </View>
    </View>
  );
}

function base64(bytes: Uint8Array): string {
  let text = "";
  // More arguments at once than this overflow the stack.
  for (let at = 0; at < bytes.length; at += 8_192) text += String.fromCharCode(...bytes.subarray(at, at + 8_192));
  return btoa(text);
}

const styles = StyleSheet.create({
  section: { gap: space.m, paddingHorizontal: space.l, paddingVertical: space.m },
  card: { gap: space.m, padding: space.m, borderRadius: radius.control, borderWidth: StyleSheet.hairlineWidth },
  row: { flexDirection: "row", alignItems: "center", gap: space.m },
  words: { flex: 1 },
  picture: { width: "100%", height: 260 },
  actions: { flexDirection: "row", flexWrap: "wrap", gap: space.s },
});
