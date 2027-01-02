import { useEffect, useRef, useState } from "react";
import { AppState, StyleSheet, Text, useWindowDimensions, View } from "react-native";

import { Button } from "../../ui/Button";
import { Status } from "../../ui/Status";
import type { UndoSendToastProps } from "./types";

const TICK_MS = 250;

/**
 * Floating countdown toast allowing the user to cancel a send before the delay expires.
 *
 * Uses a wall-clock deadline (`Date.now()`) rather than counting interval ticks so
 * backgrounding the app does not drift the countdown (fixes contract Section 8 defect).
 *
 * CHECK: Contract Section 7a draws a circular SVG progress ring, but no SVG library
 * is included in the shared UI components. Rendered with a numeric countdown and
 * linear progress bar instead.
 *
 * CHECK: Contract Section 7a positions stacked toasts at fixed `24 + offsetIndex * 60`px,
 * which can overlap at largest text. Uses font-scaled offset here.
 *
 * CHECK: Contract Section 7a does not define offline behavior during the undo window;
 * shows an offline status indicator here so the user knows the send may queue/fail.
 */
export function UndoSendToast({
  delaySeconds,
  offsetIndex = 0,
  offline,
  onUndo,
  onComplete,
  deps,
}: UndoSendToastProps) {
  const nowFn = deps.now ?? Date.now;
  const nowFnRef = useRef(nowFn);
  nowFnRef.current = nowFn;
  const { fontScale } = useWindowDimensions();
  const largeText = fontScale >= deps.tokens.largeTextScale;

  const cancelledRef = useRef(false);
  const completedRef = useRef(false);
  const onCompleteRef = useRef(onComplete);
  onCompleteRef.current = onComplete;

  const [cancelled, setCancelled] = useState(false);
  const safeDelay = Number.isFinite(delaySeconds) && delaySeconds > 0 ? Math.ceil(delaySeconds) : 0;
  const deadlineRef = useRef<number>(nowFnRef.current() + safeDelay * 1000);
  const [remaining, setRemaining] = useState<number>(safeDelay);

  // Reset deadline cleanly whenever delaySeconds changes (fixes Section 8 defect).
  useEffect(() => {
    if (cancelledRef.current || completedRef.current) return;
    if (safeDelay <= 0) {
      completedRef.current = true;
      setRemaining(0);
      onCompleteRef.current();
      return;
    }

    deadlineRef.current = nowFnRef.current() + safeDelay * 1000;
    setRemaining(safeDelay);

    const syncRemaining = () => {
      if (cancelledRef.current || completedRef.current) return;
      const msLeft = Math.max(0, deadlineRef.current - nowFnRef.current());
      const secsLeft = Math.ceil(msLeft / 1000);
      setRemaining(secsLeft);
      if (secsLeft <= 0) {
        completedRef.current = true;
        onCompleteRef.current();
      }
    };

    const interval = setInterval(syncRemaining, TICK_MS);
    const appStateSub = AppState.addEventListener("change", (state) => {
      if (state === "active") syncRemaining();
    });

    return () => {
      clearInterval(interval);
      appStateSub.remove();
    };
  }, [safeDelay]);

  const handleUndo = () => {
    // Synchronous guard prevents double-tap calling onUndo twice (fixes Section 8 defect).
    if (cancelledRef.current || completedRef.current) return;
    cancelledRef.current = true;
    setCancelled(true);
    deps.haptic("commit");
    onUndo();
  };

  if (cancelled || remaining <= 0 || safeDelay <= 0) {
    return null;
  }

  const progressRatio = Math.max(0, Math.min(1, remaining / safeDelay));
  const bottomOffset = 24 + offsetIndex * Math.round(64 * Math.min(fontScale, 2));

  return (
    <View
      testID="undo-send-toast"
      accessible={false}
      accessibilityLiveRegion="polite"
      style={[
        styles.container,
        {
          bottom: bottomOffset,
          backgroundColor: deps.colors.raised,
          borderColor: deps.colors.border,
          borderRadius: deps.tokens.radius.card,
          padding: deps.tokens.space.m,
          gap: deps.tokens.space.s,
        },
      ]}
    >
      <View style={[styles.row, largeText && styles.rowStacked, { gap: deps.tokens.space.m }]}>
        <View style={styles.messageBlock}>
          <View style={styles.titleRow}>
            <View
              accessibilityElementsHidden
              importantForAccessibility="no-hide-descendants"
              style={[
                styles.badge,
                { backgroundColor: deps.colors.control, borderColor: deps.colors.border },
              ]}
            >
              <Text style={[styles.seconds, { color: deps.colors.text }]}>{remaining}</Text>
            </View>
            <Text
              accessibilityRole="text"
              accessibilityLabel={`Sending message in ${remaining} ${remaining === 1 ? "second" : "seconds"}`}
              style={[styles.label, { color: deps.colors.text }]}
            >
              Sending… ({remaining}s)
            </Text>
          </View>
          {offline ? <Status kind="offline" label="Offline" /> : null}
        </View>

        <Button
          testID="undo-send-button"
          kind="primary"
          wide={largeText}
          label="Undo"
          onPress={handleUndo}
        />
      </View>

      <View
        accessibilityElementsHidden
        importantForAccessibility="no-hide-descendants"
        style={[styles.track, { backgroundColor: deps.colors.control }]}
      >
        <View
          style={[
            styles.fill,
            { backgroundColor: deps.colors.primary, width: `${Math.round(progressRatio * 100)}%` },
          ]}
        />
      </View>
    </View>
  );
}

const styles = StyleSheet.create({
  container: {
    position: "absolute",
    left: 16,
    right: 16,
    borderWidth: StyleSheet.hairlineWidth,
  },
  row: {
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "space-between",
  },
  rowStacked: {
    flexDirection: "column",
    alignItems: "stretch",
  },
  messageBlock: {
    flex: 1,
    gap: 4,
  },
  titleRow: {
    flexDirection: "row",
    alignItems: "center",
    gap: 10,
  },
  badge: {
    minWidth: 32,
    minHeight: 32,
    borderRadius: 16,
    borderWidth: StyleSheet.hairlineWidth,
    alignItems: "center",
    justifyContent: "center",
    paddingHorizontal: 6,
  },
  seconds: {
    fontWeight: "600",
    fontVariant: ["tabular-nums"],
  },
  label: {
    flexShrink: 1,
    fontSize: 16,
    fontWeight: "500",
  },
  track: {
    height: 3,
    borderRadius: 2,
    overflow: "hidden",
  },
  fill: {
    height: "100%",
  },
});
