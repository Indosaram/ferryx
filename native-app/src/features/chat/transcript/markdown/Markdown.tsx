import type { List, Nodes, PhrasingContent, RootContent } from "mdast";
import { memo, type ReactNode } from "react";
import { StyleSheet, Text as Span, View } from "react-native";

import { Icon, space, Text, useTheme } from "../../../../ui";
import { mono, radius } from "../../../../ui/tokens";
import { useActions, useChatLook } from "../context";
import { Marked } from "../parts/Marked";
import { MathBlock } from "../web/MathBlock";
import { MermaidBlock } from "../web/MermaidBlock";
import { CodeBlock } from "./CodeBlock";
import { plainText, sectionsOf } from "./parse";
import { TableBlock } from "./TableBlock";

export type MarkdownProps = {
  text: string;
  /** More of it may come: formulas and diagrams wait until it is whole. */
  live?: boolean;
  quiet?: boolean;
};

/** Draws markdown with native text. Nothing in it runs or loads by itself. */
export const Markdown = memo(function Markdown({ text, live = false, quiet = false }: MarkdownProps) {
  const { drawsMath } = useChatLook();
  return (
    <View style={styles.blocks}>
      {sectionsOf(text, drawsMath && !live, !live).map((section, index) =>
        section.kind === "math" ? <MathBlock key={index} text={section.text} /> : <Block key={index} node={section.node} live={live} quiet={quiet} />,
      )}
    </View>
  );
});

type BlockProps = { node: RootContent; live: boolean; quiet: boolean };

function Block({ node, live, quiet }: BlockProps): ReactNode {
  const { colors } = useTheme();
  const color = quiet ? "textSecondary" : "text";
  const children = (nodes: readonly RootContent[]) => nodes.map((child, index) => <Block key={index} node={child} live={live} quiet={quiet} />);
  switch (node.type) {
    case "paragraph":
      return (
        <Text color={color}>
          <Inline nodes={node.children} />
        </Text>
      );
    case "heading":
      return (
        <Text variant={node.depth === 1 ? "title" : "headline"} accessibilityRole="header" color={color} style={styles.heading}>
          <Inline nodes={node.children} />
        </Text>
      );
    case "list":
      return <ListBlock list={node} live={live} quiet={quiet} />;
    case "blockquote":
      return <View style={[styles.quote, { borderLeftColor: colors.border }]}>{node.children.map((child, index) => <Block key={index} node={child} live={live} quiet />)}</View>;
    case "code":
      return node.lang?.toLowerCase() === "mermaid" && !live ? <MermaidBlock key={node.value} source={node.value} /> : <CodeBlock code={node.value} language={node.lang} />;
    case "table":
      return <TableBlock table={node} />;
    case "thematicBreak":
      return <View style={[styles.rule, { backgroundColor: colors.border }]} />;
    case "math":
      return <CodeBlock code={node.value} language="tex" />;
    case "footnoteDefinition":
      return (
        <View style={styles.item}>
          <Text variant="caption" color="textSecondary">{`[${node.label ?? node.identifier}]`}</Text>
          <View style={styles.itemBody}>{children(node.children)}</View>
        </View>
      );
    case "definition":
      return null;
    // Markup is shown as it was written; the app has nothing that runs it.
    case "html":
      return (
        <Text color={color}>
          <Marked>{node.value}</Marked>
        </Text>
      );
    default:
      return "children" in node ? (
        <Text color={color}>
          <Inline nodes={node.children as PhrasingContent[]} />
        </Text>
      ) : null;
  }
}

function ListBlock({ list, live, quiet }: { list: List; live: boolean; quiet: boolean }) {
  return (
    <View style={styles.list}>
      {list.children.map((item, index) => (
        <View key={index} style={styles.item}>
          {typeof item.checked === "boolean" ? (
            <View style={styles.check}>
              <Icon name={item.checked ? "taskDone" : "taskOpen"} size={18} color={item.checked ? "success" : "textSecondary"} label={item.checked ? "Done" : "Not done"} />
            </View>
          ) : (
            <Text color="textSecondary" style={styles.marker}>
              {list.ordered ? `${(list.start ?? 1) + index}.` : "•"}
            </Text>
          )}
          <View style={styles.itemBody}>
            {item.children.map((child, at) => (
              <Block key={at} node={child} live={live} quiet={quiet} />
            ))}
          </View>
        </View>
      ))}
    </View>
  );
}

/** The pieces of a line. Goes inside a Text. */
export function Inline({ nodes }: { nodes: readonly PhrasingContent[] }) {
  return nodes.map((node, index) => <Piece key={index} node={node} />);
}

function Piece({ node }: { node: PhrasingContent }): ReactNode {
  const { colors } = useTheme();
  const { openLink } = useActions();
  switch (node.type) {
    case "text":
      return <Marked>{node.value}</Marked>;
    case "strong":
      return <Span style={styles.strong}><Inline nodes={node.children} /></Span>;
    case "emphasis":
      return <Span style={styles.emphasis}><Inline nodes={node.children} /></Span>;
    case "delete":
      return <Span style={styles.deleted}><Inline nodes={node.children} /></Span>;
    case "inlineCode":
    case "inlineMath":
      return <Span style={[styles.code, { backgroundColor: colors.control }]}><Marked>{node.value}</Marked></Span>;
    case "break":
      return "\n";
    case "link":
      return (
        <Span accessibilityRole="link" onPress={() => openLink(node.url)} style={{ color: colors.link }}>
          <Inline nodes={node.children} />
        </Span>
      );
    // The address of a picture was written by a model: it is opened when the person says so.
    case "image":
      return (
        <Span accessibilityRole="link" onPress={() => openLink(node.url)} style={{ color: colors.link }}>
          {node.alt || node.url}
        </Span>
      );
    case "html":
      return /^<br\s*\/?>$/i.test(node.value) ? "\n" : node.value;
    case "footnoteReference":
      return <Span style={{ color: colors.textSecondary }}>{`[${node.label ?? node.identifier}]`}</Span>;
    default:
      return plainText(node as Nodes);
  }
}

const styles = StyleSheet.create({
  blocks: { gap: space.m },
  heading: { marginTop: space.xs },
  list: { gap: space.xs },
  item: { flexDirection: "row", gap: space.s },
  itemBody: { flex: 1, gap: space.xs },
  marker: { minWidth: 18, textAlign: "right" },
  check: { paddingTop: 3 },
  quote: { borderLeftWidth: 3, paddingLeft: space.m, gap: space.s, borderRadius: radius.control / 6 },
  rule: { height: StyleSheet.hairlineWidth, marginVertical: space.xs },
  strong: { fontWeight: "600" },
  emphasis: { fontStyle: "italic" },
  deleted: { textDecorationLine: "line-through" },
  code: { fontFamily: mono, fontSize: 14 },
});
