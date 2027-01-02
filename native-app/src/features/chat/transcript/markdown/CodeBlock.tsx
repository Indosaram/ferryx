import { memo, useState } from "react";
import { ScrollView, StyleSheet, Text as Span, View } from "react-native";

import { strings } from "../../../../strings";
import { Button, radius, space, Text, useTheme } from "../../../../ui";
import { useCopy } from "../context";
import { IconAction } from "../parts/IconAction";
import { Marked } from "../parts/Marked";
import { highlight, isDiff } from "./highlight";

/** A longer block opens with its first lines: measuring thousands of them at once can be felt. */
const LINES = 80;

export type CodeBlockProps = { code: string; language?: string | null };

export const CodeBlock = memo(function CodeBlock({ code, language }: CodeBlockProps) {
  const { colors } = useTheme();
  const [wraps, setWraps] = useState(false);
  const [whole, setWhole] = useState(false);
  const [copied, copy] = useCopy();
  const say = strings.chat.code;
  const lines = code.split("\n");
  const shown = whole || lines.length <= LINES * 1.25 ? code : lines.slice(0, LINES).join("\n");
  const body = (
    <Text variant="mono" style={styles.code}>
      {isDiff(language) ? <DiffLines code={shown} /> : highlight(shown, language).map(({ text, color }, index) => <Span key={index} style={color && { color: colors[color] }}><Marked>{text}</Marked></Span>)}
    </Text>
  );
  return (
    <View style={[styles.block, { backgroundColor: colors.surface, borderColor: colors.border }]}>
      <View style={styles.bar}>
        <Text variant="caption" color="textSecondary" numberOfLines={1} style={styles.name}>
          {language || say.plain}
        </Text>
        <IconAction testID="code-wrap" icon="wrap" label={wraps ? say.noWrap : say.wrap} selected={wraps} onPress={() => setWraps(!wraps)} />
        <IconAction testID="code-copy" icon={copied ? "check" : "copy"} label={copied ? strings.chat.copied : say.copy} onPress={() => copy(code)} />
      </View>
      {wraps ? body : <ScrollView horizontal nestedScrollEnabled showsHorizontalScrollIndicator={false}>{body}</ScrollView>}
      {shown !== code ? <Button kind="plain" label={strings.chat.tool.showAll(lines.length)} onPress={() => setWhole(true)} /> : null}
    </View>
  );
});

/** Whole lines in the color of what happened to them. The lines that name the file are no change. */
function DiffLines({ code }: { code: string }) {
  const { colors } = useTheme();
  return code.split("\n").map((line, index) => {
    const name = /^(\+\+\+|---|@@|diff |index )/.test(line);
    const color = name ? colors.textSecondary : line.startsWith("+") ? colors.success : line.startsWith("-") ? colors.danger : colors.text;
    return <Span key={index} style={{ color }}><Marked>{index === 0 ? line : `\n${line}`}</Marked></Span>;
  });
}

const styles = StyleSheet.create({
  block: { borderWidth: StyleSheet.hairlineWidth, borderRadius: radius.control, overflow: "hidden" },
  bar: { flexDirection: "row", alignItems: "center", paddingLeft: space.m },
  name: { flex: 1 },
  code: { paddingHorizontal: space.m, paddingBottom: space.m },
});
