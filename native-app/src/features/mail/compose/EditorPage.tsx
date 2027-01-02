import * as Crypto from "expo-crypto";
import { type Ref, useEffect, useImperativeHandle, useMemo, useRef, useState } from "react";
import { PixelRatio, StyleSheet } from "react-native";
import { WebView } from "react-native-webview";

import { type as typeScale, useTheme } from "../../../ui";
import { editorHtml } from "./editorHtml";
import { type EditorCommand, type EditorContent, type EditorEvent, type EditorLook, type EditorStart, parseEditorEvent } from "./protocol";
import { composeWords as say } from "./words";

export type EditorHandle = {
  run(command: EditorCommand): void;
  focus(): void;
  /** What the editor holds at this moment. */
  content(): Promise<EditorContent>;
};

type Props = {
  /** What to open with; read again when the page had to start anew. */
  start: () => EditorStart;
  plain: boolean;
  onContent: (content: EditorContent, first: boolean) => void;
  onEvent: (event: Exclude<EditorEvent, { on: "ready" | "content" }>) => void;
  ref?: Ref<EditorHandle>;
};

/** So long an editor has to answer before its last report counts. */
const ANSWER_MS = 3_000;
const PAGE = "about:blank";

function useEditorLook(): EditorLook {
  const { scheme, colors } = useTheme();
  const fontSize = typeScale.body.fontSize * PixelRatio.getFontScale();
  return useMemo(
    () => ({
      scheme,
      fontSize,
      colors: { screen: colors.screen, text: colors.text, textSecondary: colors.textSecondary, border: colors.border, link: colors.link },
      placeholder: say.placeholder,
      label: say.body,
    }),
    [scheme, colors, fontSize],
  );
}

/** The rich text of a message, in a page that has no network and runs only Ferryx's own script. */
export function EditorPage({ start, plain, onContent, onEvent, ref }: Props) {
  const web = useRef<WebView<object>>(null);
  const look = useEditorLook();
  const [restarts, setRestarts] = useState(0);
  const last = useRef<EditorContent | null>(null);
  const ready = useRef(false);
  const waiting = useRef(new Map<number, (content: EditorContent) => void>());
  const asked = useRef(0);
  const shown = useRef(look);
  const html = useMemo(() => editorHtml({ start: start(), look: shown.current, plain, nonce: Crypto.randomUUID() }), [restarts]);

  const run = (command: EditorCommand) => web.current?.injectJavaScript(`window.ferryxCommand?.(${JSON.stringify(command)});true;`);
  useImperativeHandle(ref, () => ({
    run,
    focus() {
      web.current?.requestFocus();
      run({ do: "focus" });
    },
    content: () =>
      new Promise((resolve, reject) => {
        const id = ++asked.current;
        const timer = setTimeout(() => {
          waiting.current.delete(id);
          if (last.current) resolve(last.current);
          else reject(new Error("The editor did not answer"));
        }, ANSWER_MS);
        waiting.current.set(id, (content) => {
          clearTimeout(timer);
          waiting.current.delete(id);
          resolve(content);
        });
        run({ do: "tell", id });
      }),
  }));
  useEffect(() => {
    if (look === shown.current) return;
    shown.current = look;
    if (ready.current) run({ do: "look", look });
  }, [look]);

  // The system may end the process of a page. The new one opens with the last text that was heard of.
  const restart = () => {
    ready.current = false;
    setRestarts((count) => count + 1);
  };
  function hear(raw: string) {
    const event = parseEditorEvent(raw);
    if (!event) return;
    switch (event.on) {
      case "ready":
        ready.current = true;
        return;
      case "content": {
        const { html: markup, text, own, id } = event;
        const content = { html: markup, text, own };
        onContent(content, last.current === null);
        last.current = content;
        if (id !== undefined) waiting.current.get(id)?.(content);
        return;
      }
      default:
        onEvent(event);
    }
  }
  return (
    <WebView<object>
      key={restarts}
      ref={web}
      testID="mail-editor"
      source={{ html, baseUrl: PAGE }}
      style={[styles.page, { backgroundColor: look.colors.screen }]}
      originWhitelist={["*"]}
      onShouldStartLoadWithRequest={({ url }) => url === PAGE || url.startsWith("data:text/html")}
      onMessage={({ nativeEvent }) => hear(nativeEvent.data)}
      allowFileAccess={false}
      cacheEnabled={false}
      domStorageEnabled={false}
      setSupportMultipleWindows={false}
      hideKeyboardAccessoryView
      keyboardDisplayRequiresUserAction={false}
      textZoom={100}
      webviewDebuggingEnabled={__DEV__}
      onContentProcessDidTerminate={restart}
      onRenderProcessGone={restart}
    />
  );
}

const styles = StyleSheet.create({ page: { flex: 1 } });
