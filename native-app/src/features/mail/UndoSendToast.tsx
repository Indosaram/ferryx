import { useCallback, useEffect, useRef, useState } from "react";
import { AppState, StyleSheet, useWindowDimensions, View } from "react-native";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { Button } from "../../ui/Button";
import { Status } from "../../ui/Status";
import { Text } from "../../ui/Text";
import { useTheme } from "../../ui/theme/ThemeProvider";
import { LARGE_TEXT, radius, space } from "../../ui/tokens";
import type { UndoSendToastProps } from "./types";

const TICK_MS = 1000;
const BASE_BOTTOM_PX = 24;
const STACK_STEP_PX = 60;

/**
 * Floating Undo Send toast with deadline-based countdown.
 * Fixes contract defects:
 * - Double-tap guard on Undo via `cancelledRef`.
 * - Computes remaining time from `deadlineMs - nowMs()` + `AppState` resync to avoid timer drift.
 * - Resets countdown cleanly when `delaySeconds` changes.
 */
export function UndoSendToast({
  delaySeconds,
  offsetIndex = 0,
  onUndo,
  onComplete,
  offline = false,
  sendingLabel = "Sending…",
  undoLabel = "Undo",
  offlineLabel = "Offline — cannot cancel right now",
  nowMs = () => Date.now(),
  testID = "undo-send-toast",
}: UndoSendToastProps) {
  const { colors } = useTheme();
  const insets = useSafeAreaInsets();
  const largeText = useWindowDimensions().fontScale >= LARGE_TEXT;

  const clampedSeconds = Math.max(1, Math.round(delaySeconds));
  const [remaining, setRemaining] = useState(clampedSeconds);
  const [cancelled, setCancelled] = useState(false);

  const deadlineRef = useRef(nowMs() + clampedSeconds * 1000);
  const cancelledRef = useRef(false);
  const completedRef = useRef(false);
  const onCompleteRef = useRef(onComplete);
  onCompleteRef.current = onComplete;
  const nowMsRef = useRef(nowMs);
  nowMsRef.current = nowMs;

  const syncRemaining = useCallback(() => {
    if (cancelledRef.current) return;
    const msLeft = deadlineRef.current - nowMsRef.current();
    const nextSeconds = Math.max(0, Math.ceil(msLeft / 1000));
    setRemaining(nextSeconds);
    if (nextSeconds === 0 && !completedRef.current) {
      completedRef.current = true;
      onCompleteRef.current();
    }
  }, []);

  useEffect(() => {
    const nextClamped = Math.max(1, Math.round(delaySeconds));
    deadlineRef.current = nowMsRef.current() + nextClamped * 1000;
    completedRef.current = false;
    cancelledRef.current = false;
    setCancelled(false);
    setRemaining(nextClamped);

    const interval = setInterval(syncRemaining, TICK_MS);
    const appStateSub = AppState.addEventListener("change", (state) => {
      if (state === "active") {
        syncRemaining();
      }
    });

    return () => {
      clearInterval(interval);
      appStateSub.remove();
    };
  }, [delaySeconds, syncRemaining]);

  const handleUndo = useCallback(() => {
    if (cancelledRef.current || completedRef.current) return;
    cancelledRef.current = true;
    setCancelled(true);
    void onUndo();
  }, [onUndo]);

  if (cancelled || remaining <= 0) {
    return null;
  }

  const progressFraction = Math.max(0, Math.min(1, remaining / clampedSeconds));
  const bottomOffset = Math.max(BASE_BOTTOM_PX, insets.bottom + space.m) + offsetIndex * STACK_STEP_PX;

  return (
    <View
      testID={testID}
      accessibilityLiveRegion="polite"
      style={[
        styles.toast,
        {
          bottom: bottomOffset,
          backgroundColor: colors.raised,
          borderColor: colors.border,
        },
      ]}
    >
      <View style={[styles.row, largeText && styles.rowStacked]}>
        <View style={styles.left}>
          {/* CHECK: Contract specifies a circular SVG progress ring; rendered as a native numeric badge + progress bar to avoid adding an unshown SVG library. */}
          <View
            testID={`${testID}-countdown`}
            accessibilityLabel={`${remaining} seconds remaining`}
            style={[styles.countdownBadge, { borderColor: colors.primary }]}
          >
            <Text variant="caption" color="text" style={styles.tabular}>
              {remaining}
            </Text>
          </View>
          <View style={styles.textWrap}>
            <Text variant="secondary" color="text">
              {sendingLabel}
            </Text>
            {offline ? <Status kind="offline" label={offlineLabel} /> : null}
          </View>
        </View>
        <Button
          testID={`${testID}-undo`}
          kind="plain"
          label={undoLabel}
          disabled={offline}
          onPress={handleUndo}
        />
      </View>
      <View style={[styles.progressTrack, { backgroundColor: colors.control }]}>
        <View
          style={[
            styles.progressFill,
            { backgroundColor: colors.primary, width: `${Math.round(progressFraction * 100)}%` },
          ]}
        />
      </View>
    </View>
  );
}

const styles = StyleSheet.create({
  toast: {
    position: "absolute",
    left: space.l,
    right: space.l,
    borderRadius: radius.card,
    borderWidth: StyleSheet.hairlineWidth,
    paddingHorizontal: space.m,
    paddingTop: space.s,
    paddingBottom: space.s,
    gap: space.s,
    elevation: 4,
  },
  row: {
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "space-between",
    gap: space.m,
  },
  rowStacked: {
    flexDirection: "column",
    alignItems: "stretch",
  },
  left: {
    flex: 1,
    flexDirection: "row",
    alignItems: "center",
    gap: space.m,
  },
  countdownBadge: {
    width: 30,
    height: 30,
    borderRadius: 15,
    borderWidth: 2,
    alignItems: "center",
    justifyContent: "center",
  },
  tabular: {
    fontVariant: ["tabular-nums"],
  },
  textWrap: {
    flex: 1,
    gap: 2,
  },
  progressTrack: {
    height: 3,
    borderRadius: 2,
    overflow: "hidden",
  },
  progressFill: {
    height: "100%",
  },
});
