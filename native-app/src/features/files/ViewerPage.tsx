import * as Crypto from "expo-crypto";
import { type Ref, useEffect, useImperativeHandle, useMemo, useRef, useState } from "react";
import { PixelRatio, StyleSheet } from "react-native";
import { useSafeAreaInsets } from "react-native-safe-area-context";
import { WebView } from "react-native-webview";

import { strings } from "../../strings";
import { type as typeScale, useTheme } from "../../ui";
import { packed as documentPage } from "./generated/documentPage";
import { packed as pdfPage } from "./generated/pdfPage";
import { style } from "./generated/style";
import { pageHtml } from "./pageHtml";
import { type PageCommand, type PageDocument, type PageEvent, type PageLook, parsePageEvent } from "./protocol";

export type ViewerPageHandle = { run: (command: PageCommand) => void };

export type ViewerPageProps = {
  document: PageDocument;
  /** The origin of the loopback proxy, which the page reads the file from as its own. */
  origin: string | null;
  onEvent: (event: PageEvent) => void;
  ref?: Ref<ViewerPageHandle>;
};

const NO_ORIGIN = "about:blank";

export function useLook(): PageLook {
  const { scheme, colors } = useTheme();
  const { bottom } = useSafeAreaInsets();
  const fontSize = typeScale.body.fontSize * PixelRatio.getFontScale();
  return useMemo(() => ({ scheme, colors, fontSize, bottomInset: bottom, words: strings.files.words }), [scheme, colors, fontSize, bottom]);
}

/** One of the app's own pages. Only these have a connection to the app; see StrangerPage for other HTML. */
export function ViewerPage({ document, origin, onEvent, ref }: ViewerPageProps) {
  const web = useRef<WebView<object>>(null);
  const look = useLook();
  const first = useRef(look);
  const ready = useRef(false);
  const [restarts, setRestarts] = useState(0);
  const html = useMemo(() => {
    const nonce = Crypto.randomUUID();
    return pageHtml({ content: document, look: first.current, nonce, packed: document.kind === "pdf" ? pdfPage : documentPage, style });
  }, [document]);

  const run = (command: PageCommand) => web.current?.injectJavaScript(`window.ferryxCommand?.(${JSON.stringify(command)});true;`);
  useImperativeHandle(ref, () => ({ run }));
  useEffect(() => {
    if (ready.current && look !== first.current) run({ do: "look", look });
    first.current = look;
  }, [look]);

  const restart = () => {
    ready.current = false;
    setRestarts((count) => count + 1);
  };
  const base = origin ?? NO_ORIGIN;
  return (
    <WebView<object>
      key={restarts}
      ref={web}
      testID="viewer-page"
      source={{ html, baseUrl: base }}
      style={[styles.page, { backgroundColor: look.colors.screen }]}
      originWhitelist={["*"]}
      // The page never leaves: its links come as messages, and whatever else navigates is refused.
      onShouldStartLoadWithRequest={({ url }) => url === base || url === NO_ORIGIN || url === "about:srcdoc" || url.startsWith("data:text/html")}
      onMessage={({ nativeEvent }) => {
        const event = parsePageEvent(nativeEvent.data);
        if (!event) return;
        if (event.on === "ready") ready.current = true;
        onEvent(event);
      }}
      allowFileAccess={false}
      allowsFullscreenVideo
      allowsInlineMediaPlayback
      cacheEnabled={false}
      domStorageEnabled={false}
      setSupportMultipleWindows={false}
      setBuiltInZoomControls
      setDisplayZoomControls={false}
      textZoom={100}
      webviewDebuggingEnabled={__DEV__}
      // The system may end the process of a page to get memory back.
      onContentProcessDidTerminate={restart}
      onRenderProcessGone={restart}
    />
  );
}

const styles = StyleSheet.create({ page: { flex: 1 } });
