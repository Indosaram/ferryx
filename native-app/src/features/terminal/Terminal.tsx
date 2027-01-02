import { useIsFocused } from "@react-navigation/native";
import { randomUUID } from "expo-crypto";
import { type ComponentRef, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Linking, StyleSheet, type TextInput, View } from "react-native";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { Terminal as device, type TerminalRef, TerminalView } from "../../../modules/ferryx-terminal";
import { useEngine } from "../../connection/ConnectionProvider";
import type { Link } from "../../connection/link";
import { strings } from "../../strings";
import { Button, haptic, Loading, type MenuAction, space, useTheme } from "../../ui";
import { useAccount, usePhoneData } from "../account/AccountProvider";
import { FindBar } from "./FindBar";
import { ImageRefused, uploadImage } from "./images";
import { KeyDock } from "./KeyDock";
import { encodeKey, encodeTyped, type Modifiers, NO_MODIFIERS, releaseOnce } from "./keys";
import { LineField } from "./LineField";
import { linkAt } from "./links";
import { MiniDock } from "./MiniDock";
import { Chip, OutcomeCard, TypedText } from "./Notices";
import type { SessionHandlers } from "./session";
import { clampSize, useHostSettings } from "./settings";
import { terminalPaste } from "./shared";
import { useDockConfig } from "./useDockConfig";
import { useFind } from "./useFind";
import { useKeyboard } from "./useKeyboard";
import { useTerminalSession } from "./useTerminalSession";

const INTERRUPT = "\u0003";
const NOTICE_MS = 2_500;
/** A connection that comes back at once is not worth a word. */
const PATIENCE_MS = 1_000;

/** What the screen around a terminal offers it. Without one of these the terminal does without. */
export type TerminalHost = {
  readonly onNeighbour?: (direction: "next" | "previous") => void;
  readonly onBackToChat?: () => void;
  /** Questions of the agent that wait for an answer. */
  readonly questions?: { readonly count: number; readonly onJump: () => void };
  readonly onOpenFile?: (path: string, line?: number, column?: number) => void;
  /** Keeps the size the computer gave the terminal, for a phone that only watches. */
  readonly followsHost?: boolean;
};

export type TerminalProps = TerminalHost & {
  readonly link: Link;
  readonly target: { readonly kind: "account" | "paired"; readonly sessionId: string; readonly daemonEpoch: string };
  readonly onCustomizeKeys: () => void;
};

/** One terminal of a computer, with everything around it that a phone needs to work in it. */
export function Terminal({ link, target, onCustomizeKeys, onNeighbour, onBackToChat, questions, onOpenFile, followsHost = false }: TerminalProps) {
  const say = strings.terminal;
  const { colors } = useTheme();
  const insets = useSafeAreaInsets();
  const engine = useEngine();
  const focused = useIsFocused();
  const { data, clock } = useAccount();
  const keepAwake = usePhoneData((values) => values.preference("keepScreenOn"));
  const line = usePhoneData((values) => values.preference("terminalInputMode")) === "line";
  const chosenSize = usePhoneData((values) => values.preference("terminalFontSize"));
  const settings = useHostSettings(link);
  const [config, saveConfig] = useDockConfig();

  const terminal = useRef<TerminalRef>(null);
  const field = useRef<ComponentRef<typeof TextInput>>(null);
  const [modes, setModes] = useState({ bracketedPaste: false, search: false });
  const [modifiers, setModifiers] = useModifiers();
  const [notice, setNotice] = useNotice();
  const [uploading, setUploading] = useState(false);
  const [writing, setWriting] = useState(false);
  useEffect(() => { if (!line) setWriting(false); }, [line]);
  const [dock, setDock] = useState<"keys" | "all" | "mini">("keys");
  const [room, setRoom] = useState({ width: 0, height: 0 });
  const [hasScreen, setHasScreen] = useState(false);
  const [screens, setScreens] = useState(0);
  const keyboard = useKeyboard();
  // A phone has no room for the terminal beside both the keyboard and every key of the dock.
  useEffect(() => { if (keyboard.open) setDock((now) => (now === "all" ? "keys" : now)); }, [keyboard.open]);

  const handlers = useRef<SessionHandlers>({ onGrid() {}, onSearch() {}, onReady() {} });
  const { session, view, fit, send } = useTerminalSession(link, target, handlers, clock, followsHost);
  const find = useFind(session, terminal, modes.search, screens);
  const looksAtScreen = find.open && !modes.search;
  handlers.current = {
    onGrid(message) {
      terminal.current?.applyFrame(message).then(
        () => looksAtScreen && setScreens((count) => count + 1),
        (error: unknown) => console.warn("A screen of the terminal was not shown", error),
      );
      if (!hasScreen) setHasScreen(true);
    },
    onSearch: find.onMessage,
    onReady: find.onReady,
  };

  useEffect(() => {
    if (!session) return;
    const tell = () => session.setVisible(focused && engine.app.visible());
    tell();
    return engine.app.subscribe(tell);
  }, [session, focused, engine]);

  const store = <Name extends "keepScreenOn" | "terminalInputMode" | "terminalFontSize">(name: Name, value: ReturnType<typeof data.preference<Name>>) =>
    void data.setPreference(name, value).catch((error: unknown) => console.warn("A setting of the terminal was not stored", error));

  /** Every byte goes through the view, after what its keyboard still holds. */
  const write = (text: string) => void terminal.current?.send(text);
  const press = (key: string) => {
    const sequence = encodeKey(key, modifiers.current);
    setModifiers(releaseOnce(modifiers.current));
    write(sequence);
  };
  const onInput = (text: string, written: boolean) => {
    if (written) {
      if (!text.endsWith(INTERRUPT)) return send(text);
      if (text !== INTERRUPT) send(text.slice(0, -INTERRUPT.length));
      return session?.interrupt();
    }
    if (text === "\u001ba" && questions && questions.count > 0) return questions.onJump();
    const chord = encodeTyped(text, modifiers.current);
    if (chord === null) return text === INTERRUPT ? session?.interrupt() : send(text);
    setModifiers(releaseOnce(modifiers.current));
    if (chord === INTERRUPT) session?.interrupt();
    else send(chord);
    // The letter did not reach the program, so the keyboard must not go on with it.
    write("");
  };
  const paste = (text: string) => write(terminalPaste(text, modes.bracketedPaste));
  const pasteClipboard = async () => {
    if ((await terminal.current?.pasteClipboard()) === false) setNotice(say.nothingToPaste);
  };
  const showKeyboard = () => {
    if (line) field.current?.focus();
    else void terminal.current?.focus();
  };
  const hideKeyboard = () => {
    field.current?.blur();
    void terminal.current?.blur();
  };
  const onTap = ({ text, offset }: { text: string; offset: number }) => {
    const found = linkAt(text, offset);
    if (found?.type === "url" && isHttpUrl(found.target)) return void Linking.openURL(found.target).catch(() => setNotice(say.linkFailed));
    if (found?.type === "file" && onOpenFile) return onOpenFile(found.path, found.line, found.col);
    showKeyboard();
  };
  const onFontSize = ({ size, done }: { size: number | null; done: boolean }) => {
    setNotice(say.textSize(size ?? settings.fontSize));
    if (done) store("terminalFontSize", size);
  };
  const alive = useRef(true);
  useEffect(() => {
    alive.current = true;
    return () => void (alive.current = false);
  }, []);
  const pasteImage = async (image: Parameters<typeof uploadImage>[0]) => {
    setUploading(true);
    try {
      const path = await uploadImage(image, link.connection(), device, randomUUID);
      if (alive.current) paste(path);
    } catch (error) {
      console.warn("A pasted picture did not reach the computer", error);
      if (alive.current) setNotice(error instanceof ImageRefused ? error.message : say.image.failed);
    }
    if (alive.current) setUploading(false);
  };
  const copyScreen = async () => setNotice((await terminal.current?.copyScreen()) ? say.copied : say.nothingToCopy);

  const actions: readonly MenuAction[] = [
    { label: say.menu.find, icon: "search", onSelect: find.show },
    { label: say.menu.copyScreen, icon: "copy", onSelect: () => void copyScreen() },
    { label: say.menu.paste, icon: "paste", onSelect: () => void pasteClipboard() },
    { label: say.menu.resetFontSize, icon: "textSize", disabled: chosenSize === null, onSelect: () => onFontSize({ size: null, done: true }) },
    { label: say.menu.showKeyboard, icon: "keyboard", onSelect: showKeyboard },
    { label: say.menu.keepAwake, icon: "sun", selected: keepAwake, onSelect: () => store("keepScreenOn", !keepAwake) },
  ];

  const ended = view?.status === "ended" ? view.outcome : null;
  const held = view?.held ?? "";
  const unknown = view?.unknown ?? "";
  // All of these leave the terminal fewer rows for a while. The program keeps its size meanwhile.
  const borrowed = keyboard.open || find.open || dock === "all" || held !== "" || unknown !== "";
  const copyText = (text: string) => void device.copy(text).then(() => haptic("success"));
  const keys = {
    modifiers: modifiers.shown, onModifiers: setModifiers, onKey: press, onSequence: write,
    onInterrupt: () => write(INTERRUPT), onPaste: () => void pasteClipboard(), 
    keyboardOpen: keyboard.open, onKeyboard: keyboard.open ? hideKeyboard : showKeyboard,
  };

  return (
    <View testID="session" style={[styles.fill, { backgroundColor: colors.screen, paddingBottom: keyboard.open ? keyboard.height : insets.bottom }]}>
      {find.open ? <FindBar find={find} /> : null}
      <View style={[styles.fill, { backgroundColor: settings.theme.background }]} onLayout={({ nativeEvent: { layout } }) => setRoom({ width: layout.width, height: layout.height })}>
        <TerminalView
          ref={terminal}
          testID="terminal"
          accessibilityLabel={say.screen}
          style={styles.terminal}
          fontSize={clampSize(chosenSize ?? settings.fontSize)}
          fontFamilies={settings.fontFamilies}
          theme={settings.theme}
          optionAsMeta={settings.optionAsMeta}
          keepAwake={keepAwake && focused}
          menuLabels={say.menu}
          found={find.marks}
          onInput={({ nativeEvent }) => onInput(nativeEvent.data, nativeEvent.written)}
          onPaste={({ nativeEvent }) => paste(nativeEvent.text)}
          onPasteImage={({ nativeEvent }) => void pasteImage(nativeEvent)}
          onGeometryChange={({ nativeEvent: { cols, rows } }) => fit({ cols, rows }, borrowed)}
          onTap={({ nativeEvent }) => onTap(nativeEvent)}
          onScroll={({ nativeEvent }) => session?.scroll(nativeEvent.rows)}
          onSwipe={({ nativeEvent }) => onNeighbour?.(nativeEvent.direction)}
          onFontSize={({ nativeEvent }) => onFontSize(nativeEvent)}
          onModes={({ nativeEvent: { bracketedPaste, search } }) => setModes({ bracketedPaste, search })}
        />
        {!hasScreen && !ended ? <View style={[StyleSheet.absoluteFill, styles.middle]} pointerEvents="none"><Loading label={say.connecting} /></View> : null}
        <View style={styles.top} pointerEvents="box-none">
          {questions && questions.count > 0 ? <Button kind="primary" icon="question" label={say.questions(questions.count)} onPress={questions.onJump} /> : null}
        </View>
        {dock === "mini" ? <MiniDock {...keys} room={room} onExpand={() => setDock("keys")} /> : null}
        <View style={styles.bottom} pointerEvents="box-none">
          {view?.skipped ? <Chip text={say.skipped} /> : null}
          {view?.dropped ? <Chip text={say.dropped} /> : null}
          {view?.doubted ? <Chip text={say.doubted} /> : null}
          {view?.sending ? <Chip text={say.sending} delayMs={PATIENCE_MS} /> : null}
          {uploading ? <Chip text={say.image.sending} /> : null}
          {notice ? <Chip text={notice} /> : null}
          {view?.status === "reconnecting" ? <Chip text={say.reconnecting} delayMs={PATIENCE_MS} action={{ label: say.retry, onPress: () => session?.retry() }} /> : null}
          {ended && session ? <OutcomeCard outcome={ended} onRetry={session.retry} onTakeOver={session.takeOver} onBackToChat={onBackToChat} /> : null}
        </View>
      </View>
      {unknown && session ? (
        <TypedText title={say.unknown} text={unknown}>
          <Button label={say.copy} onPress={() => copyText(unknown)} />
          <Button kind="plain" label={say.discard} onPress={session.forgetUnknown} />
        </TypedText>
      ) : null}
      {held && session ? (
        <TypedText title={say.unsent} text={held}>
          <Button kind="primary" label={say.send} disabled={view?.status !== "live"} onPress={session.sendHeld} />
          <Button label={say.copy} onPress={() => copyText(held)} />
          <Button kind="plain" label={say.dismiss} onPress={session.forgetHeld} />
        </TypedText>
      ) : null}
      {line ? <LineField ref={field} sessionId={target.sessionId} onFocused={setWriting} onSend={(text) => write(`${text}\r`)} /> : null}
      {dock === "mini" ? null : (
        <KeyDock
          {...keys}
          config={config}
          onPack={(activePackId) => void saveConfig((now) => ({ ...now, activePackId }))}
          onCustomize={onCustomizeKeys}
          expanded={dock === "all"}
          onExpanded={(all) => {
            if (all) hideKeyboard();
            setDock(all ? "all" : "keys");
          }}
          onMini={() => setDock("mini")}
          line={line}
          onLine={(on) => store("terminalInputMode", on ? "line" : "direct")}
          compact={line && writing}
          menu={actions}
        />
      )}
    </View>
  );
}

/** Keys come faster than screens are drawn: `current` is what the next key finds, `shown` what the dock draws. */
function useModifiers() {
  const [shown, setShown] = useState<Modifiers>(NO_MODIFIERS);
  const current = useRef(shown);
  const set = useCallback((next: Modifiers | ((now: Modifiers) => Modifiers)) => {
    const value = typeof next === "function" ? next(current.current) : next;
    current.current = value;
    setShown(value);
  }, []);
  return [useMemo(() => ({ shown, get current() { return current.current; } }), [shown]), set] as const;
}

/** A sentence that goes away by itself. */
function useNotice() {
  const [notice, setNotice] = useState<{ text: string } | null>(null);
  useEffect(() => {
    if (!notice) return;
    const timer = setTimeout(() => setNotice(null), NOTICE_MS);
    return () => clearTimeout(timer);
  }, [notice]);
  return [notice?.text ?? null, useCallback((text: string) => setNotice({ text }), [])] as const;
}

function isHttpUrl(target: string): boolean {
  try {
    const { protocol } = new URL(target);
    return protocol === "http:" || protocol === "https:";
  } catch {
    return false;
  }
}

const styles = StyleSheet.create({
  fill: { flex: 1 },
  terminal: { flex: 1, marginHorizontal: 2 },
  middle: { justifyContent: "center" },
  top: { position: "absolute", top: space.s, right: space.s, alignItems: "flex-end", gap: space.s },
  bottom: { position: "absolute", left: 0, right: 0, bottom: space.s, gap: space.s },
});
