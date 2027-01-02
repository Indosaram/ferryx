import { useRef } from "react";
import { Alert, Linking, Platform, StyleSheet } from "react-native";
import { WebView } from "react-native-webview";

import { strings } from "../../strings";
import { linkTarget } from "./links";
import { strangerHtml } from "./pageHtml";

/**
 * An HTML file of a project. It may run its scripts, but in a frame without an origin, in a web view
 * without `onMessage`, which is the only thing that would give a page a way to speak to the app.
 */
export function StrangerPage({ html }: { html: string }) {
  const asking = useRef(false);
  /** A script can navigate by itself, so the person is asked first, and once at a time. */
  const ask = (url: string) => {
    const target = linkTarget("", url);
    if (target.kind !== "web" || asking.current) return;
    asking.current = true;
    const end = () => void (asking.current = false);
    const say = strings.files;
    Alert.alert(say.openLink(new URL(target.url).host), say.openLinkBody, [
      { text: say.cancel, style: "cancel", onPress: end },
      { text: say.open, onPress: () => void Linking.openURL(target.url).finally(end) },
    ], { onDismiss: end });
  };
  return (
    <WebView<object>
      testID="stranger-page"
      source={{ html: strangerHtml(html), baseUrl: "about:blank" }}
      style={styles.page}
      originWhitelist={["*"]}
      onShouldStartLoadWithRequest={({ url }) => {
        if (url === "about:blank" || url === "about:srcdoc" || url.startsWith("data:text/html")) return true;
        ask(url);
        return false;
      }}
      allowFileAccess={false}
      cacheEnabled={false}
      domStorageEnabled={false}
      geolocationEnabled={false}
      // On Android this empties the cookies of the whole app, and with them the sign-ins of a dev preview.
      // The page has no origin there, no storage and no cookies of its own, so it keeps nothing anyway.
      incognito={Platform.OS === "ios"}
      javaScriptCanOpenWindowsAutomatically={false}
      setSupportMultipleWindows={false}
      sharedCookiesEnabled={false}
      thirdPartyCookiesEnabled={false}
      webviewDebuggingEnabled={__DEV__}
    />
  );
}

const styles = StyleSheet.create({ page: { flex: 1, backgroundColor: "#ffffff" } });
