import { useRef } from "react";
import { StyleSheet } from "react-native";

import recorded from "../modules/ferryx-terminal/fixtures/recorded.json";
import { TerminalView, type TerminalRef } from "../modules/ferryx-terminal";
import { THEME } from "./theme";

/** A screen recorded from the host with wide, emoji, combining and box-drawing characters. */
export function GlyphScreen() {
  const terminal = useRef<TerminalRef>(null);
  return (
    <TerminalView
      ref={terminal}
      fontSize={13}
      theme={THEME}
      style={styles.fill}
      onInput={() => {}}
      // The first report of a size means the view is laid out and can draw.
      onGeometryChange={() => {
        for (const frame of recorded.symbols) void terminal.current?.applyFrame(JSON.stringify(frame));
      }}
    />
  );
}

const styles = StyleSheet.create({ fill: { flex: 1 } });
