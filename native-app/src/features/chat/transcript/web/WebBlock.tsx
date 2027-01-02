import * as Crypto from "expo-crypto";
import { useEffect, useMemo, useRef, useState } from "react";
import { AppState, PixelRatio, StyleSheet } from "react-native";
import { WebView } from "react-native-webview";

import { strings } from "../../../../strings";
import { type as typeScale, useTheme } from "../../../../ui";
import { pageHtml } from "../../../files/pageHtml";
import type { PageDocument } from "../../../files/protocol";
import { parsedJson } from "../requests";

/** Tells how tall the drawing is, now and whenever that changes. */
const MEASURE = `(()=>{const root=document.getElementById("root");let last=0;const tell=()=>{const height=Math.ceil(root.getBoundingClientRect().height);if(height>0&&height!==last){last=height;window.ReactNativeWebView.postMessage(JSON.stringify({on:"height",height}))}};new ResizeObserver(tell).observe(root);tell()})();true;`;
const FLAT = "html,body{background:transparent}#root{min-height:0;padding:0}.prose{max-width:none;padding:0;margin:0}";
const HERE = "about:blank";
const TALLEST = 20_000;

/** So often a page whose process ended begins again. A drawing that takes too much memory would do so for ever. */
const RESTARTS = 3;
const KEPT = 500;
/** Heights that were measured, so that a drawing that comes back takes its room at once. */
const heights = new Map<string, number>();
function keepHeight(key: string, height: number): void {
  heights.set(key, height);
  if (heights.size > KEPT) heights.delete(heights.keys().next().value!);
}

export type WebBlockProps = {
  testID: string;
  content: PageDocument;
  /** The app's own page that draws the content, as page/build.ts packed it. */
  page: string;
  style?: string;
  /** How tall it is likely to be, before it was ever drawn. */
  guess: number;
  /** Fills its parent and can be zoomed. */
  large?: boolean;
  onLink?: (href: string) => void;
  onFailed?: () => void;
};

/**
 * A drawing that native text cannot do, in a page of its own: it has no network, no storage and no way
 * to open anything, and only the app's own script runs in it.
 */
export function WebBlock({ testID, content, page, style = "", guess, large = false, onLink, onFailed }: WebBlockProps) {
  const { scheme, colors } = useTheme();
  const fontSize = typeScale.body.fontSize * PixelRatio.getFontScale();
  const key = JSON.stringify([content, fontSize]);
  const [height, setHeight] = useState(heights.get(key) ?? guess);
  const [restarts, setRestarts] = useState(0);
  const pendingRestart = useRef(false);
  useEffect(() => {
    const subscription = AppState.addEventListener("change", (next) => {
      if (next === "active" && pendingRestart.current) {
        pendingRestart.current = false;
        setRestarts((count) => count + 1);
      }
    });
    return () => subscription.remove();
  }, []);
  const html = useMemo(
    () => pageHtml({
      content: (JSON.parse(key) as [PageDocument])[0],
      look: { scheme, colors, fontSize, bottomInset: 0, words: strings.files.words },
      nonce: Crypto.randomUUID(),
      packed: page,
      style: style + FLAT,
    }),
    [key, scheme, colors, fontSize, page, style],
  );
  const hear = (raw: string) => {
    const event = parsedJson(raw) as { on?: unknown; height?: unknown; href?: unknown } | null;
    if (!event) return;
    if (event.on === "height" && typeof event.height === "number" && event.height > 0 && !large) {
      const next = Math.min(event.height, TALLEST);
      keepHeight(key, next);
      setHeight(next);
    } else if (event.on === "link" && typeof event.href === "string") onLink?.(event.href);
    else if (event.on === "failed") onFailed?.();
  };
  // The system may end the process of a page to get memory back.
  const restart = () => {
    if (restarts >= RESTARTS) {
      onFailed?.();
      return;
    }
    if (AppState.currentState === "background") {
      pendingRestart.current = true;
      return;
    }
    setRestarts((count) => count + 1);
  };
  return (
    <WebView<object>
      key={`${restarts}/${scheme}`}
      testID={testID}
      source={{ html, baseUrl: HERE }}
      style={[styles.page, large ? styles.large : { height }]}
      containerStyle={large ? undefined : { height, flexGrow: 0 }}
      originWhitelist={["*"]}
      onShouldStartLoadWithRequest={({ url }) => url === HERE}
      injectedJavaScript={MEASURE}
      onMessage={({ nativeEvent }) => hear(nativeEvent.data)}
      scrollEnabled={large}
      setBuiltInZoomControls={large}
      setDisplayZoomControls={false}
      allowFileAccess={false}
      cacheEnabled={false}
      domStorageEnabled={false}
      setSupportMultipleWindows={false}
      textZoom={100}
      webviewDebuggingEnabled={__DEV__}
      onContentProcessDidTerminate={restart}
      onRenderProcessGone={restart}
    />
  );
}

const styles = StyleSheet.create({ page: { backgroundColor: "transparent" }, large: { flex: 1 } });
