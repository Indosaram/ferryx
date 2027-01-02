import { memo, type ReactNode } from "react";
import { Pressable, StyleSheet, View } from "react-native";

import { strings } from "../../../../strings";
import { Button, Icon, radius, space, Text, TOUCH, Touch, useTheme } from "../../../../ui";
import { useActions, useChatLook, useCopy, useFold } from "../context";
import { Markdown } from "../markdown/Markdown";
import type { Row, RowOf } from "../rows";
import { type RowStore, useRow } from "../rowStore";
import { agentFailureLabel, type SkillActivity } from "../shared";
import { ActivityRow } from "./Activity";
import { Fold } from "./Fold";
import { IconAction } from "./IconAction";
import { Marked } from "./Marked";
import { Pictures } from "./Pictures";
import { Aside, Work } from "./Work";

const HOLD_MS = 500;
const say = strings.chat;
const clock = (at: number) => new Intl.DateTimeFormat(undefined, { hour: "numeric", minute: "2-digit" }).format(at);

/** One row of the transcript. It redraws when what it shows changes, without the list knowing. */
export const RowView = memo(function RowView({ store, id }: { store: RowStore; id: string }) {
  const row = useRow(store, id);
  const { findRow } = useChatLook();
  const { colors } = useTheme();
  if (!row) return null;
  return <View style={[styles.row, GAPS[row.kind], findRow === id && { backgroundColor: colors.surface, borderRadius: radius.control }]}>{draw(row)}</View>;
});

function draw(row: Row): ReactNode {
  switch (row.kind) {
    case "unread":
      return <Divider label={say.newMessages} testID="unread" />;
    case "user":
      return <UserRow row={row} />;
    case "runtime":
      return <Fold id={row.key} icon="computer" title={say.runtime} testID="runtime">{() => <Markdown text={row.text} quiet />}</Fold>;
    case "system":
      return <Text testID="system" variant="caption" color="textSecondary" style={styles.centered}><Marked>{row.text}</Marked></Text>;
    case "other":
      return <Fold id={row.key} icon="document" title={row.name} testID="other">{() => <Text variant="mono"><Marked>{row.text}</Marked></Text>}</Fold>;
    case "prose":
      return <Selectable entry={row.entry} text={row.text}><Markdown text={row.live ? `${row.text}\u258d` : row.text} live={row.live} /></Selectable>;
    case "thinking":
      return <Thinking row={row} />;
    case "plan":
      return <Plan id={row.key} text={row.text} />;
    case "skills":
      return <View>{row.skills.map((skill) => <Skill key={`${skill.evidence}/${skill.path ?? skill.name}`} id={`${row.key}/${skill.name}`} skill={skill} />)}</View>;
    case "compact":
      return row.text.trim() ? <Fold id={row.key} icon="fit" title={say.compacted} detail={row.at === null ? undefined : clock(row.at)} testID="compact">{() => <Markdown text={row.text} quiet />}</Fold> : <Divider label={say.compacted} testID="compact" />;
    case "notice":
      return <Notice row={row} />;
    case "abandoned":
      return (
        <Fold id={row.key} icon="branch" title={say.abandoned(row.branch.count, row.branch.branches)} testID="abandoned">
          {() => <Text variant="secondary" color="textSecondary">{row.branch.summary || say.abandonedDetail}</Text>}
        </Fold>
      );
    case "work":
      return <Work id={row.key} steps={row.steps} />;
    case "images":
      return <Pictures images={row.images} />;
    case "worked":
      return <Worked row={row} />;
    case "end":
      return <End row={row} />;
    case "activity":
      return <ActivityRow row={row} />;
  }
}

/** Holding a message opens it as text that can be selected. */
function Selectable({ entry, text, children }: { entry: string; text: string; children: ReactNode }) {
  const { selectText } = useActions();
  return (
    <Pressable
      accessible={false}
      delayLongPress={HOLD_MS}
      onLongPress={() => selectText({ entry, text })}
      accessibilityActions={[{ name: "longpress", label: say.selectText }]}
      onAccessibilityAction={() => selectText({ entry, text })}
    >
      {children}
    </Pressable>
  );
}

function UserRow({ row }: { row: RowOf<"user"> }) {
  const { colors } = useTheme();
  const { text, files, images, at, pending, read } = row;
  return (
    <View testID="user-message" style={styles.user}>
      {images.length > 0 ? <Pictures images={images} /> : null}
      {text || files.length > 0 ? (
        <Selectable entry={row.entry} text={text}>
          <View style={[styles.bubble, { backgroundColor: colors.control }]}>
            {files.map((name) => (
              <View key={name} style={styles.file}>
                <Icon name="attach" size={16} color="textSecondary" />
                <Text variant="secondary" color="textSecondary" numberOfLines={1}>{name}</Text>
              </View>
            ))}
            {text ? <Text><Marked>{text}</Marked></Text> : null}
          </View>
        </Selectable>
      ) : null}
      {pending || at !== null ? (
        <Text testID="receipt" variant="caption" color="textTertiary">{pending ? say.sending : read ? say.read(clock(at!)) : clock(at!)}</Text>
      ) : null}
    </View>
  );
}

function Thinking({ row }: { row: RowOf<"thinking"> }) {
  const { find } = useChatLook();
  return (
    <Fold id={row.key} title={say.thinking} testID="thinking" automatic={row.live || (find !== "" && row.text.toLowerCase().includes(find))}>
      {() => <Aside><Markdown text={row.text} live={row.live} quiet /></Aside>}
    </Fold>
  );
}

function Skill({ id, skill }: { id: string; skill: SkillActivity }) {
  const words = say.skill;
  const [failed, used] = [skill.status === "failed", skill.evidence === "invocation"];
  const title = used ? (failed ? words.invokedFailed : words.invoked) : failed ? words.loadedFailed : words.loaded;
  return (
    <Fold id={id} testID="skill" icon={failed ? "error" : "check"} title={title} detail={skill.name}>
      {() => (
        <>
          {failed ? null : <Text variant="secondary" color="textSecondary">{used ? words.invokedDetail : words.loadedDetail}</Text>}
          {skill.path ? <Text variant="mono" color="textSecondary">{skill.path}</Text> : null}
        </>
      )}
    </Fold>
  );
}

function Notice({ row: { key, text, failure, attempts } }: { row: RowOf<"notice"> }) {
  const [first = "", ...rest] = text.trim().split("\n");
  if (failure) return <Fold id={key} testID="notice" icon="error" title={agentFailureLabel(text, attempts)} detail={say.details}>{() => <Text variant="mono"><Marked>{text}</Marked></Text>}</Fold>;
  if (rest.length === 0) return <Text testID="notice" variant="caption" color="textSecondary" style={styles.centered}><Marked>{first}</Marked></Text>;
  return <Fold id={key} testID="notice" icon="alert" title={first || say.notice}>{() => <Markdown text={text} quiet />}</Fold>;
}

const LONG_CHARS = 900;
const LONG_LINES = 20;
const SHORT_LINES = 10;

function Plan({ id, text }: { id: string; text: string }) {
  const { colors } = useTheme();
  const [copied, copy] = useCopy();
  const words = say.plan;
  const heading = /^#{1,6}\s+(.+)$/m.exec(text);
  const body = heading && text.slice(0, heading.index).trim() === "" ? text.slice(heading.index + heading[0].length).trim() : text;
  const long = body.length > LONG_CHARS || body.split("\n").length > LONG_LINES;
  const { find } = useChatLook();
  const [open, toggle] = useFold(id, find !== "" && body.toLowerCase().includes(find));
  return (
    <View testID="plan" style={[styles.card, { borderColor: colors.border, backgroundColor: colors.surface }]}>
      <View style={styles.cardHead}>
        <Text variant="headline" accessibilityRole="header" style={styles.fill}>{heading?.[1]?.trim() ?? words.title}</Text>
        <IconAction testID="plan-copy" icon={copied ? "check" : "copy"} label={copied ? say.copied : words.copy} onPress={() => copy(text)} />
      </View>
      <Markdown text={long && !open ? body.split("\n").slice(0, SHORT_LINES).join("\n").slice(0, LONG_CHARS) : body} />
      {long ? <Button kind="plain" label={open ? words.less : words.more} onPress={toggle} /> : null}
    </View>
  );
}

function Worked({ row }: { row: RowOf<"worked"> }) {
  const { toggleWork } = useActions();
  return (
    <Touch testID="worked" accessibilityLabel={say.workedFor(row.label)} accessibilityState={{ expanded: row.open }} onPress={() => toggleWork(row.entry)} style={styles.worked}>
      <Text variant="secondary" color="textSecondary">{say.workedFor(row.label)}</Text>
      <Icon name={row.open ? "collapse" : "expand"} size={16} color="textTertiary" />
    </Touch>
  );
}

function End({ row: { entry, text, usage, at } }: { row: RowOf<"end"> }) {
  const { quote, selectText } = useActions();
  const [copied, copy] = useCopy();
  return (
    <View testID="message-end" style={styles.end}>
      {text ? (
        <>
          <IconAction testID="message-copy" icon={copied ? "check" : "copy"} label={copied ? say.copied : say.copyMessage} onPress={() => copy(text)} />
          {quote ? <IconAction testID="message-quote" icon="quote" label={say.quote} onPress={() => quote({ entry, text })} /> : null}
          <IconAction testID="message-select" icon="selectText" label={say.selectText} onPress={() => selectText({ entry, text })} />
        </>
      ) : null}
      <Text testID="usage" variant="caption" color="textTertiary" style={styles.fill} numberOfLines={2}>
        {[at === null ? null : clock(at), usage].filter(Boolean).join(" · ")}
      </Text>
    </View>
  );
}

export function Divider({ label, testID }: { label: string; testID?: string }) {
  const { colors } = useTheme();
  const line = <View style={[styles.line, { backgroundColor: colors.border }]} />;
  return (
    <View testID={testID} style={styles.divider}>
      {line}
      <Text variant="caption" color="textSecondary">{label}</Text>
      {line}
    </View>
  );
}

const GAPS: { readonly [Kind in Row["kind"]]?: { marginTop: number } } = { user: { marginTop: space.l }, prose: { marginTop: space.s }, plan: { marginTop: space.s }, unread: { marginTop: space.m } };

const styles = StyleSheet.create({
  row: { paddingHorizontal: space.l, paddingVertical: space.xs },
  fill: { flex: 1 },
  centered: { textAlign: "center" },
  user: { alignItems: "flex-end", gap: space.xs, paddingLeft: space.xxl },
  bubble: { borderRadius: radius.card, paddingHorizontal: space.l, paddingVertical: space.s, gap: space.xs },
  file: { flexDirection: "row", alignItems: "center", gap: space.xs },
  card: { borderWidth: StyleSheet.hairlineWidth, borderRadius: radius.card, padding: space.l, gap: space.s },
  cardHead: { flexDirection: "row", alignItems: "center" },
  worked: { flexDirection: "row", alignItems: "center", gap: space.xs, minHeight: TOUCH },
  end: { flexDirection: "row", alignItems: "center", marginLeft: -space.m },
  divider: { flexDirection: "row", alignItems: "center", gap: space.m, minHeight: 32 },
  line: { flex: 1, height: StyleSheet.hairlineWidth },
});
