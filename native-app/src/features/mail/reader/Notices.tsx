import { createContext, type ReactNode, useCallback, useContext, useEffect, useMemo, useRef, useState } from "react";
import { AccessibilityInfo, AppState, Platform, StyleSheet, View } from "react-native";
import Animated, { FadeInDown, FadeOut } from "react-native-reanimated";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { Button, CONTENT_WIDTH, haptic, Icon, radius, space, Text, useTheme } from "../../../ui";
import { type MessageChange, useMailStoreNow } from "../data";
import { readerWords } from "./words";

export const UNDO_MS = 6_000;
const SHOWN_MS = 4_000;

type Action = { label: string; onPress: () => void };
type Notice = { id: number; text: string; failed?: boolean; action?: Action; shownMs?: number };

export type Undoable = {
  text: string;
  /** Shown at once, and taken back by an undo or a failure. */
  change?: MessageChange;
  /** Runs when the time to undo is over, or when the person leaves the app before. */
  commit: () => Promise<unknown>;
  onFailed: (error: unknown) => void;
};

export interface Notices {
  say(text: string, action?: Action, shownMs?: number): void;
  fail(text: string): void;
  undoable(work: Undoable): void;
}

const UNDONE = Symbol("undone");
const Context = createContext<Notices | null>(null);

export function useNotices(): Notices {
  const notices = useContext(Context);
  if (!notices) throw new Error("useNotices needs a MailNoticeProvider above it");
  return notices;
}

/** Short notices above every mail screen, so that an undo outlives the message it was about. */
export function MailNoticeProvider({ children }: { children: ReactNode }) {
  const store = useMailStoreNow();
  const [notice, setNotice] = useState<Notice | null>(null);
  const count = useRef(0);
  const undecided = useRef(new Set<(undone: boolean) => void>());

  const show = useCallback((next: Omit<Notice, "id">) => {
    setNotice({ ...next, id: ++count.current });
    if (Platform.OS === "ios") AccessibilityInfo.announceForAccessibility(next.text);
  }, []);

  useEffect(() => {
    if (!notice) return;
    const timer = setTimeout(() => setNotice((shown) => (shown === notice ? null : shown)), notice.shownMs ?? (notice.action ? UNDO_MS : SHOWN_MS));
    return () => clearTimeout(timer);
  }, [notice]);

  useEffect(() => {
    const open = undecided.current;
    const commitAll = () => {
      for (const decide of [...open]) decide(false);
    };
    const app = AppState.addEventListener("change", (state) => {
      if (state !== "background") return;
      commitAll();
      // Its undo would come too late.
      setNotice((shown) => (shown?.action ? null : shown));
    });
    return () => {
      app.remove();
      commitAll();
    };
  }, [store]);

  const notices = useMemo<Notices>(
    () => ({
      say: (text, action, shownMs) => show({ text, action, shownMs }),
      fail(text) {
        haptic("error");
        show({ text, failed: true });
      },
      undoable({ text, change, commit, onFailed }) {
        let decide = (_undone: boolean) => {};
        const decision = new Promise<boolean>((resolve) => {
          decide = (undone) => {
            clearTimeout(timer);
            undecided.current.delete(decide);
            resolve(undone);
          };
        });
        const timer = setTimeout(() => decide(false), UNDO_MS);
        undecided.current.add(decide);
        const work = async () => {
          if (await decision) throw UNDONE;
          await commit();
        };
        (change && store ? store.change(change, work) : work()).catch((error: unknown) => {
          if (error !== UNDONE) onFailed(error);
        });
        show({ text, action: { label: readerWords.done.undo, onPress: () => decide(true) } });
      },
    }),
    [show, store],
  );

  return (
    <Context.Provider value={notices}>
      {children}
      {notice ? <Bar key={notice.id} notice={notice} onClose={() => setNotice(null)} /> : null}
    </Context.Provider>
  );
}

function Bar({ notice: { text, failed, action }, onClose }: { notice: Notice; onClose: () => void }) {
  const { colors } = useTheme();
  const insets = useSafeAreaInsets();
  return (
    <View pointerEvents="box-none" style={[styles.place, { bottom: insets.bottom + ABOVE_BAR }]}>
      <Animated.View
        testID="mail-notice"
        entering={FadeInDown.duration(180)}
        exiting={FadeOut.duration(120)}
        accessibilityLiveRegion="polite"
        style={[styles.bar, { backgroundColor: colors.raised, borderColor: colors.border }]}
      >
        {failed ? <Icon name="error" color="danger" /> : null}
        <Text variant="secondary" style={styles.text}>
          {text}
        </Text>
        {action ? (
          <Button
            kind="plain"
            label={action.label}
            onPress={() => {
              action.onPress();
              onClose();
            }}
          />
        ) : null}
      </Animated.View>
    </View>
  );
}

/** Clear of the buttons of an open message. */
const ABOVE_BAR = 64;

const styles = StyleSheet.create({
  place: { position: "absolute", left: space.m, right: space.m, alignItems: "center" },
  bar: {
    width: "100%",
    maxWidth: CONTENT_WIDTH,
    minHeight: 52,
    flexDirection: "row",
    alignItems: "center",
    gap: space.m,
    paddingLeft: space.l,
    paddingRight: space.s,
    borderRadius: radius.control,
    borderWidth: StyleSheet.hairlineWidth,
    elevation: 6,
    shadowColor: "#000000",
    shadowOpacity: 0.2,
    shadowRadius: 12,
    shadowOffset: { width: 0, height: 4 },
  },
  text: { flex: 1, paddingVertical: space.m },
});
