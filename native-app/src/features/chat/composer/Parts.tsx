// The small parts of the message box: what is attached, what can be completed, and a notice.
import { ScrollView, StyleSheet, View } from "react-native";

import { strings } from "../../../strings";
import { Icon, IconButton, type IconName, Loading, radius, space, Text, Touch, useTheme } from "../../../ui";
import type { NamedThing } from "./references";
import { type FileReceipt, formatFileSize } from "./shared";
import type { Suggestion } from "./suggestions";

const say = strings.chatWriting;

function Tile({ icon, label, detail, onRemove }: { icon: IconName; label: string; detail?: string; onRemove: () => void }) {
  const { colors } = useTheme();
  return (
    <View testID="tile" style={[styles.tile, { backgroundColor: colors.control }]}>
      <Icon name={icon} size={18} color="textSecondary" />
      <View style={styles.tileWords}>
        <Text variant="secondary" numberOfLines={1}>{label}</Text>
        {detail ? <Text variant="caption" color="textSecondary" numberOfLines={1}>{detail}</Text> : null}
      </View>
      <IconButton icon="close" label={say.files.remove(label)} color="textSecondary" onPress={onRemove} />
    </View>
  );
}

type TilesProps = { named: readonly NamedThing[]; files: readonly FileReceipt[]; uploading: number; onDrop: (thing: NamedThing) => void; onRemove: (file: FileReceipt) => void };

/** Quotes, sessions, pull requests and files that go with the message. */
export function Tiles({ named, files, uploading, onDrop, onRemove }: TilesProps) {
  if (named.length === 0 && files.length === 0 && uploading === 0) return null;
  return (
    <ScrollView horizontal keyboardShouldPersistTaps="always" showsHorizontalScrollIndicator={false} contentContainerStyle={styles.tiles}>
      {named.map((thing) => <Tile key={thing.link} icon={thing.quote ? "chat" : "link"} label={thing.label} onRemove={() => onDrop(thing)} />)}
      {files.map((file) => <Tile key={file.receipt.attachmentId} icon={file.receipt.mediaType.startsWith("image/") ? "photo" : "document"} label={file.receipt.displayName} detail={formatFileSize(file.receipt.sizeBytes)} onRemove={() => onRemove(file)} />)}
      {uploading > 0 ? <Loading label={say.files.uploading(uploading)} inline /> : null}
    </ScrollView>
  );
}

export function Suggestions({ items, onPick }: { items: readonly Suggestion[]; onPick: (item: Suggestion) => void }) {
  const { colors } = useTheme();
  return (
    <ScrollView testID="suggestions" accessibilityLabel={say.suggestions.title} keyboardShouldPersistTaps="always" style={[styles.suggestions, { borderColor: colors.border }]}>
      {items.map((item) => (
        <Touch key={item.id} testID={`suggestion:${item.id}`} accessibilityLabel={[item.label, item.detail].filter(Boolean).join(", ")} onPress={() => onPick(item)} style={styles.suggestion}>
          {/* The name of a file is at the end of its path. */}
          <Text numberOfLines={1} ellipsizeMode="middle">{item.label}</Text>
          {item.detail ? <Text variant="caption" color="textSecondary" numberOfLines={1}>{item.detail}</Text> : null}
        </Touch>
      ))}
    </ScrollView>
  );
}

export type Notice = { readonly text: string; readonly problem: boolean; readonly action?: { readonly label: string; readonly onPress: () => void }; /** The screen knows how to open it. */ readonly offer?: "newChat" };

export function NoticeLine({ notice, onDismiss }: { notice: Notice; onDismiss?: () => void }) {
  return (
    <View testID="chat-notice" style={styles.notice}>
      {notice.problem ? <Icon name="alert" size={18} color="warning" /> : null}
      <Text variant="secondary" color={notice.problem ? "text" : "textSecondary"} accessibilityRole={notice.problem ? "alert" : undefined} accessibilityLiveRegion="polite" style={styles.noticeText}>{notice.text}</Text>
      {notice.action ? (
        <Touch testID="chat-notice-action" accessibilityLabel={notice.action.label} feedback="dim" onPress={notice.action.onPress} style={styles.noticeAction}>
          <Text variant="secondary" color="link">{notice.action.label}</Text>
        </Touch>
      ) : null}
      {onDismiss ? <IconButton icon="close" label={say.dismiss} color="textSecondary" onPress={onDismiss} /> : null}
    </View>
  );
}

const styles = StyleSheet.create({
  tiles: { gap: space.s, paddingHorizontal: space.m, paddingTop: space.s, alignItems: "center" },
  tile: { maxWidth: 240, flexDirection: "row", alignItems: "center", gap: space.s, paddingLeft: space.m, borderRadius: radius.control },
  tileWords: { flexShrink: 1 },
  suggestions: { flexGrow: 0, maxHeight: 220, borderTopWidth: StyleSheet.hairlineWidth },
  suggestion: { minHeight: 48, justifyContent: "center", paddingHorizontal: space.l, paddingVertical: space.s },
  notice: { minHeight: 48, flexDirection: "row", alignItems: "center", gap: space.s, paddingLeft: space.l, paddingRight: space.s },
  noticeText: { flex: 1, paddingVertical: space.s },
  noticeAction: { minHeight: 48, justifyContent: "center", paddingHorizontal: space.s },
});
