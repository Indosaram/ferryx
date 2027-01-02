import { useNavigation } from "@react-navigation/native";
import * as Clipboard from "expo-clipboard";
import type { ReactNode } from "react";
import { StyleSheet, View } from "react-native";

import { needsSignIn, useMessage, type Wire } from "../data";
import { Button, ErrorNote, Icon, IconButton, Loading, radius, space, Text, Touch, useTheme } from "../../../ui";
import { InviteCard } from "../calendar/InviteCard";
import { Attachments } from "./Attachments";
import { BodyView, type BodyViewProps } from "./BodyView";
import { addressOf, isPotentialIdnHomograph, messageTime, parseAddressList, relativeDate, senderName } from "./message";
import { useNotices } from "./Notices";
import type { ReaderNavigation } from "./params";
import { useReplies } from "./useMessageActions";
import { readerWords as say } from "./words";

export type CardProps = {
  summary: Pick<Wire.EmailSummary, "id" | "from_name" | "from_address" | "date" | "snippet" | "is_read" | "is_starred" | "has_attachments">;
  expanded: boolean;
  /** The message that was opened, among the others of its conversation. */
  chosen?: boolean;
  /** Missing for a message that stands alone, which cannot be folded. */
  onToggle?: () => void;
  children?: ReactNode;
};

/** One message of a conversation: a line that opens, and its content below. */
export function MessageCard({ summary, expanded, chosen = false, onToggle, children }: CardProps) {
  const { colors } = useTheme();
  const name = senderName(summary);
  const time = messageTime(summary.date);
  const marks = [summary.is_read ? null : say.thread.unread, summary.is_starred ? say.thread.starred : null, summary.has_attachments ? say.thread.attachments : null];
  return (
    <View style={[styles.card, { borderColor: colors.border }, chosen && { borderLeftColor: colors.link, borderLeftWidth: 3 }]}>
      <Touch
        testID={`mail-message-${summary.id}`}
        accessibilityRole={onToggle ? "button" : "none"}
        accessibilityLabel={[name, time, ...marks].filter(Boolean).join(", ")}
        accessibilityState={onToggle ? { expanded } : undefined}
        disabled={!onToggle}
        onPress={onToggle}
        style={styles.head}
      >
        <Avatar name={name} />
        <View style={styles.words}>
          <View style={styles.line}>
            <Text variant={summary.is_read ? "body" : "headline"} numberOfLines={1} style={styles.grow}>
              {name}
            </Text>
            <Text variant="caption" color="textSecondary">
              {time}
            </Text>
          </View>
          {expanded ? null : (
            <Text variant="secondary" color="textSecondary" numberOfLines={1}>
              {summary.snippet}
            </Text>
          )}
        </View>
        {summary.has_attachments ? <Icon name="attach" size={16} color="textSecondary" /> : null}
        {summary.is_starred ? <Icon name="starred" size={16} color="warning" /> : null}
        {onToggle ? <Icon name={expanded ? "collapse" : "expand"} size={20} color="textSecondary" /> : null}
      </Touch>
      {expanded ? children : null}
    </View>
  );
}

export function Avatar({ name }: { name: string }) {
  const { colors } = useTheme();
  const [first = "?"] = name.trim();
  return (
    <View accessible={false} importantForAccessibility="no-hide-descendants" style={[styles.avatar, { backgroundColor: colors.control }]}>
      <Text variant="headline" color="textSecondary">
        {first.toUpperCase()}
      </Text>
    </View>
  );
}

/** Another message of the conversation: read when it is opened, not before. */
export function OtherMessage({ emailId }: { emailId: string }) {
  const { value, error, refresh } = useMessage(emailId);
  if (value) return <MessageContent detail={value} />;
  if (error) return <ErrorNote message={needsSignIn(error) ? say.signIn.unnamed : say.failed} action={{ label: say.retry, onPress: () => void refresh() }} />;
  return <Loading inline label={say.thread.loadingMessage} />;
}

/** The addresses, the text, the files and the answers of one message. `children` come before the text. */
export function MessageContent({ detail: { email, attachments }, children, ...body }: { detail: Wire.EmailDetail; children?: ReactNode } & Omit<BodyViewProps, "email">) {
  const { star, compose } = useReplies();
  const actions = say.actions;
  return (
    <View style={styles.content}>
      <Addresses email={email} />
      {children}
      <InviteCard email={email} attachments={attachments} />
      <BodyView email={email} {...body} />
      <Attachments email={email} attachments={attachments} />
      <View style={styles.actions}>
        {compose ? (
          <>
            <Button icon="reply" label={actions.reply} onPress={() => void compose({ kind: "reply", email, all: false })} />
            <IconButton icon="replyAll" label={actions.replyAll} onPress={() => void compose({ kind: "reply", email, all: true })} />
            <IconButton icon="forwardMail" label={actions.forward} onPress={() => void compose({ kind: "forward", email })} />
          </>
        ) : null}
        <IconButton
          icon={email.is_starred ? "starred" : "star"}
          color={email.is_starred ? "warning" : undefined}
          label={email.is_starred ? actions.unstar : actions.star}
          onPress={() => star(email)}
        />
      </View>
    </View>
  );
}

function Addresses({ email }: { email: Wire.Email }) {
  const suspicious = isPotentialIdnHomograph(email.from_address);
  const notices = useNotices();
  return (
    <View style={styles.addresses}>
      <View style={styles.line}>
        <Address accountId={email.account_id} recipient={email.from_address} name={email.from_name ?? undefined} />
        <Text variant="caption" color="textSecondary">
          {relativeDate(email.date)}
        </Text>
      </View>
      {suspicious ? (
        <Button kind="plain" testID="mail-lookalike" icon="alert" label={say.header.lookalike} onPress={() => notices.say(say.header.lookalikeDetail)} />
      ) : null}
      <Recipients title={say.header.to} accountId={email.account_id} recipients={parseAddressList(email.to_addresses)} />
      <Recipients title={say.header.cc} accountId={email.account_id} recipients={parseAddressList(email.cc_addresses)} />
    </View>
  );
}

function Recipients({ title, accountId, recipients }: { title: string; accountId: string; recipients: readonly string[] }) {
  if (recipients.length === 0) return null;
  return (
    <View style={styles.recipients}>
      <Text variant="caption" color="textSecondary">
        {title}
      </Text>
      {recipients.map((recipient) => (
        <Address key={recipient} accountId={accountId} recipient={recipient} />
      ))}
    </View>
  );
}

function Address({ accountId, recipient, name }: { accountId: string; recipient: string; name?: string }) {
  const navigation = useNavigation<ReaderNavigation>();
  return (
    <Touch
      accessibilityLabel={say.header.optionsFor(name ? `${name}, ${recipient}` : recipient)}
      feedback="dim"
      onPress={() => navigation.navigate("MailAddress", { accountId, address: addressOf(recipient), name })}
      style={styles.address}
    >
      <Text variant="caption" color="link">
        {recipient}
      </Text>
    </Touch>
  );
}

/** The title of a conversation; a tap copies it. */
export function Subject({ subject }: { subject: string }) {
  const notices = useNotices();
  const copy = async () => {
    await Clipboard.setStringAsync(subject);
    notices.say(say.header.subjectCopied);
  };
  return (
    <Touch testID="mail-subject" accessibilityRole="header" accessibilityLabel={subject} accessibilityHint={say.header.copySubject} feedback="dim" onPress={() => void copy()} style={styles.subject}>
      <Text variant="title">{subject}</Text>
    </Touch>
  );
}

const styles = StyleSheet.create({
  card: { borderBottomWidth: StyleSheet.hairlineWidth },
  head: { flexDirection: "row", alignItems: "center", gap: space.m, minHeight: 64, paddingHorizontal: space.l, paddingVertical: space.s },
  avatar: { width: 38, height: 38, borderRadius: radius.control, alignItems: "center", justifyContent: "center" },
  words: { flex: 1 },
  line: { flexDirection: "row", alignItems: "center", gap: space.s },
  grow: { flex: 1 },
  content: { gap: space.s, paddingBottom: space.m },
  actions: { flexDirection: "row", flexWrap: "wrap", alignItems: "center", gap: space.s, paddingHorizontal: space.l },
  addresses: { paddingHorizontal: space.l },
  recipients: { flexDirection: "row", flexWrap: "wrap", alignItems: "center", columnGap: space.s },
  address: { minHeight: 44, flexShrink: 1, justifyContent: "center" },
  subject: { paddingHorizontal: space.l, paddingVertical: space.m },
});
