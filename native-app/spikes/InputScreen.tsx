import { useRef, useState } from "react";
import { Pressable, StyleSheet, Text, View } from "react-native";
import { KeyboardAvoidingView } from "react-native-keyboard-controller";

import { TerminalView, type TerminalRef } from "../modules/ferryx-terminal";
import { Loopback, percentile, utf8Hex } from "./loopback";
import { THEME } from "./theme";

/**
 * Typing: every byte the view reports is logged (TERM_IN), echoed through the loopback and timed from
 * the keyboard's edit to the echoed cell on screen.
 */
export function InputScreen() {
  const terminal = useRef<TerminalRef>(null);
  const loopback = useRef(new Loopback(48, 20));
  const latencies = useRef<number[]>([]);
  const [status, setStatus] = useState("tap the terminal and type");

  const report = () => {
    const { received } = loopback.current;
    const times = latencies.current;
    const summary = `n=${times.length} p50=${percentile(times, 50).toFixed(1)} p95=${percentile(times, 95).toFixed(1)} max=${percentile(times, 100).toFixed(1)}`;
    console.log(`TERM_REPORT text=${JSON.stringify(received)} hex=${utf8Hex(received)}`);
    console.log(`TERM_LATENCY ${summary}`);
    setStatus(`${JSON.stringify(received)}\n${utf8Hex(received)}\n${summary}`);
  };
  const reset = () => {
    latencies.current = [];
    // What the view still composes is dropped first, so it cannot reach the cleared record.
    void terminal.current?.reset().then(() => terminal.current?.applyFrame(loopback.current.clear()));
    setStatus("cleared");
  };

  return (
    <KeyboardAvoidingView behavior="padding" style={styles.fill}>
      <View style={styles.bar}>
        <Pressable accessibilityRole="button" onPress={report} style={styles.button}>
          <Text style={styles.label}>Report</Text>
        </Pressable>
        <Pressable accessibilityRole="button" onPress={reset} style={styles.button}>
          <Text style={styles.label}>Clear</Text>
        </Pressable>
      </View>
      <Text numberOfLines={6} style={styles.status}>
        {status}
      </Text>
      <TerminalView
        ref={terminal}
        fontSize={13}
        theme={THEME}
        style={styles.fill}
        onInput={({ nativeEvent: { data, timeStamp } }) => {
          console.log(`TERM_IN ${JSON.stringify(data)} ${utf8Hex(data)}`);
          void terminal.current?.applyFrame(loopback.current.input(data)).then(drawn => {
            if (drawn !== null) latencies.current.push(drawn - timeStamp);
          });
        }}
        onPaste={({ nativeEvent }) => console.log(`TERM_PASTE ${JSON.stringify(nativeEvent.text)}`)}
      />
    </KeyboardAvoidingView>
  );
}

const styles = StyleSheet.create({
  fill: { flex: 1 },
  bar: { flexDirection: "row", gap: 8, padding: 8 },
  button: { backgroundColor: "#333", paddingHorizontal: 20, paddingVertical: 10 },
  label: { color: "#fff" },
  status: { color: "#9f9", fontFamily: "monospace", fontSize: 11, height: 96, paddingHorizontal: 8 },
});
