import { useEffect, useRef, useState } from "react";
import { Pressable, StyleSheet, Text, View } from "react-native";

import { TerminalView, type TerminalRef } from "../modules/ferryx-terminal";
import { launchArgument } from "./launch";
import { busyFrame, percentile } from "./loopback";
import { THEME } from "./theme";

const RATE = 60;
const SECONDS = 60;

/** 60 updates per second for 60 seconds, without waiting for the last one: a backlog would show. */
export function StreamScreen() {
  const terminal = useRef<TerminalRef>(null);
  const size = useRef({ cols: 48, rows: 40 });
  const [running, setRunning] = useState(() => launchArgument("SpikeAuto") !== undefined);
  const [status, setStatus] = useState("idle");

  useEffect(() => {
    if (!running) return;
    const times: number[] = [];
    let sent = 0;
    let done = 0;
    let unseen = 0;
    let maxBacklog = 0;
    let start: number | null = null;
    let second = 0;
    let frame = 0;
    const tick = (now: number) => {
      start ??= now;
      const elapsed = (now - start) / 1000;
      const due = Math.min(RATE * SECONDS, Math.floor(elapsed * RATE) + 1);
      while (sent < due) {
        const { cols, rows } = size.current;
        const message = busyFrame(cols, rows, sent++);
        const asked = performance.now();
        void terminal.current?.applyFrame(message).then(drawn => {
          done++;
          if (drawn === null) unseen++;
          else times.push(performance.now() - asked);
        });
      }
      maxBacklog = Math.max(maxBacklog, sent - done);
      if (Math.floor(elapsed) > second) {
        second = Math.floor(elapsed);
        const line = `t=${second}s sent=${sent} done=${done} backlog=${sent - done} maxBacklog=${maxBacklog} p50=${percentile(times, 50).toFixed(1)} p95=${percentile(times, 95).toFixed(1)}`;
        console.log(`TERM_STREAM ${line}`);
        setStatus(line);
      }
      if (elapsed < SECONDS) frame = requestAnimationFrame(tick);
      else {
        console.log(`TERM_STREAM_END sent=${sent} done=${done} unseen=${unseen} maxBacklog=${maxBacklog} cols=${size.current.cols} rows=${size.current.rows}`);
        setRunning(false);
      }
    };
    frame = requestAnimationFrame(tick);
    return () => cancelAnimationFrame(frame);
  }, [running]);

  return (
    <View style={styles.fill}>
      <Pressable accessibilityRole="button" onPress={() => setRunning(true)} style={styles.button}>
        <Text style={styles.label}>Start 60 s</Text>
      </Pressable>
      <Text style={styles.status}>{status}</Text>
      <TerminalView
        ref={terminal}
        fontSize={13}
        theme={THEME}
        style={styles.fill}
        onInput={() => {}}
        onGeometryChange={({ nativeEvent }) => {
          size.current = nativeEvent;
        }}
      />
    </View>
  );
}

const styles = StyleSheet.create({
  fill: { flex: 1 },
  button: { alignSelf: "flex-start", backgroundColor: "#333", margin: 8, paddingHorizontal: 20, paddingVertical: 10 },
  label: { color: "#fff" },
  status: { color: "#9f9", fontFamily: "monospace", fontSize: 11, height: 32, paddingHorizontal: 8 },
});
