import { memo, useState } from "react";
import { Modal, StyleSheet, View } from "react-native";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { strings } from "../../../../strings";
import { IconButton, radius, space, Text, useTheme } from "../../../../ui";
import { packed } from "../generated/mermaidPage";
import { CodeBlock } from "../markdown/CodeBlock";
import { IconAction } from "../parts/IconAction";
import { WebBlock } from "./WebBlock";

const GUESS = 260;

/** A diagram, or the text it is made of. One that cannot be drawn shows its text and says why. */
export const MermaidBlock = memo(function MermaidBlock({ source }: { source: string }) {
  const { colors } = useTheme();
  const insets = useSafeAreaInsets();
  const [view, setView] = useState<"diagram" | "source" | "failed">("diagram");
  const [large, setLarge] = useState(false);
  const say = strings.chat.diagram;
  const content = { kind: "text", text: source, name: "diagram", language: "mermaid", line: null } as const;
  const drawing = (inLarge: boolean) => <WebBlock testID={inLarge ? "mermaid-large" : "mermaid-block"} content={content} page={packed} guess={GUESS} large={inLarge} onFailed={() => setView("failed")} />;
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
      <Modal visible={large} animationType="fade" onRequestClose={() => setLarge(false)} supportedOrientations={["portrait", "landscape"]}>
        <View style={[styles.large, { backgroundColor: colors.screen, paddingTop: insets.top, paddingBottom: insets.bottom }]}>
          <View style={styles.close}>
            <IconButton icon="close" label={strings.chat.close} onPress={() => setLarge(false)} />
          </View>
          {drawing(true)}
        </View>
      </Modal>
    </View>
  );
});

const styles = StyleSheet.create({
  block: { borderWidth: StyleSheet.hairlineWidth, borderRadius: radius.control, overflow: "hidden" },
  bar: { flexDirection: "row", alignItems: "center", paddingLeft: space.m },
  name: { flex: 1 },
  drawing: { padding: space.s },
  large: { flex: 1 },
  close: { alignItems: "flex-end" },
});
