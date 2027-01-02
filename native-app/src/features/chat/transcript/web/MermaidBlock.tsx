import { memo, useEffect, useState } from "react";
import { StyleSheet, View } from "react-native";

import { strings } from "../../../../strings";
import { radius, space, Text, useTheme } from "../../../../ui";
import { packed } from "../generated/mermaidPage";
import { Overlay } from "../Overlay";
import { CodeBlock } from "../markdown/CodeBlock";
import { IconAction } from "../parts/IconAction";
import { WebBlock } from "./WebBlock";

const GUESS = 260;

/** A diagram, or the text it is made of. One that cannot be drawn shows its text and says why. */
export const MermaidBlock = memo(function MermaidBlock({ source }: { source: string }) {
  const { colors } = useTheme();
  const [view, setView] = useState<"diagram" | "source" | "failed">("diagram");
  const [large, setLarge] = useState(false);
  useEffect(() => {
    setView((current) => (current === "failed" ? "diagram" : current));
  }, [source]);
  const say = strings.chat.diagram;
  const content = { kind: "text", text: source, name: "diagram", language: "mermaid", line: null } as const;
  const fail = () => {
    setView("failed");
    setLarge(false);
  };
  const drawing = (inLarge: boolean) => <WebBlock testID={inLarge ? "mermaid-large" : "mermaid-block"} content={content} page={packed} guess={GUESS} large={inLarge} onFailed={fail} />;
  return (
    <View style={[styles.block, { borderColor: colors.border }]}>
      <View style={styles.bar}>
        <Text variant="caption" color="textSecondary" style={styles.name}>
          {view === "failed" ? say.failed : say.title}
        </Text>
        {view === "failed" ? null : (
          <>
            {view === "diagram" ? <IconAction icon="fullscreen" label={say.large} onPress={() => setLarge(true)} /> : null}
            <IconAction testID="mermaid-toggle" icon={view === "diagram" ? "document" : "fit"} label={view === "diagram" ? say.source : say.drawing} onPress={() => setView(view === "diagram" ? "source" : "diagram")} />
          </>
        )}
      </View>
      {view === "diagram" ? <View style={styles.drawing}>{drawing(false)}</View> : <CodeBlock code={source} language="mermaid" />}
      {large ? <Overlay full title={say.title} onClose={() => setLarge(false)}>{drawing(true)}</Overlay> : null}
    </View>
  );
});

const styles = StyleSheet.create({
  block: { borderWidth: StyleSheet.hairlineWidth, borderRadius: radius.control, overflow: "hidden" },
  bar: { flexDirection: "row", alignItems: "center", paddingLeft: space.m },
  name: { flex: 1 },
  drawing: { padding: space.s },
});
