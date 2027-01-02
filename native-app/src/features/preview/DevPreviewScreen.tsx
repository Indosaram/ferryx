import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useEffect, useRef, useState } from "react";
import { Alert, Linking, StyleSheet, View } from "react-native";
import { WebView } from "react-native-webview";

import { ConnectionStrip } from "../../connection/ConnectionStrip";
import { strings } from "../../strings";
import { Button, ErrorNote, IconButton, Loading, Screen, space, Text, TextField, useTheme } from "../../ui";
import { linkTarget } from "../files/links";
import { useComputer } from "./computer";
import { DEFAULT_PORT, isPort, openSite, type PreviewCode, type PreviewCore, PreviewFailure, rustPreviews, type Site, type StartedSite } from "./previewSession";
import type { PreviewParams } from "./screens";

const say = strings.preview;

const COPY: Readonly<Record<PreviewCode, string>> = {
  VIEW_ONLY: say.viewOnly,
  TARGET_NOT_LOOPBACK: say.loopbackOnly,
  MACHINE_KEY_CHANGED: say.keyChanged,
  UNAUTHENTICATED: say.unknownPhone,
  UNREACHABLE: say.unreachable,
  TICKET_UNAVAILABLE: say.noTicket,
  NO_ROUTE: say.noRoute,
  BIND_FAILED: say.noLocalPort,
  FAILED: say.failed,
};

type State = { kind: "idle" } | { kind: "starting" } | { kind: "running"; site: StartedSite; port: number } | { kind: "failed"; code: PreviewCode };
export type DevPreviewProps = NativeStackScreenProps<PreviewParams, "DevPreview"> & { core?: () => PreviewCore };

/** Shows a dev server that runs on the computer. It stops when the screen closes. */
export function DevPreviewScreen({ route, navigation, core = rustPreviews }: DevPreviewProps) {
  const { computer: target, port: wanted = DEFAULT_PORT } = route.params;
  const computer = useComputer(target);
  const [port, setPort] = useState(String(wanted));
  const [state, setState] = useState<State>({ kind: "idle" });
  const site = useRef<Site | null>(null);
  useEffect(() => () => site.current?.stop(), []);

  const number = Number(port);
  const valid = isPort(number);
  const stop = () => {
    site.current?.stop();
    site.current = null;
    setState({ kind: "idle" });
  };
  const start = () => {
    if (!valid || !computer.live) return;
    site.current?.stop();
    const mine = openSite(computer, core(), number);
    site.current = mine;
    setState({ kind: "starting" });
    mine.started.then(
      (started) => site.current === mine && setState({ kind: "running", site: started, port: number }),
      (error: unknown) => {
        if (site.current !== mine) return;
        console.warn("the preview did not start", error);
        setState({ kind: "failed", code: error instanceof PreviewFailure ? error.code : "FAILED" });
      },
    );
  };

  const strip = <ConnectionStrip link={computer.link} target={target} onSignIn={navigation.popToTop} />;
  if (state.kind === "running") {
    return (
      <View testID="dev-preview" style={styles.screen}>
        {strip}
        <RunningSite key={state.site.siteId} site={state.site} port={state.port} onStop={stop} onRestart={start} />
      </View>
    );
  }
  return (
    <Screen testID="dev-preview">
      {strip}
      <View style={styles.form}>
        <Text color="textSecondary" style={styles.words}>
          {say.intro(target.name)}
        </Text>
        <TextField
          testID="preview-port"
          label={say.port}
          help={say.portHelp}
          error={port !== "" && !valid ? say.badPort : undefined}
          value={port}
          onChangeText={setPort}
          keyboardType="number-pad"
          disabled={state.kind === "starting"}
          returnKeyType="go"
          onSubmitEditing={start}
        />
        {state.kind === "failed" ? <ErrorNote message={COPY[state.code]} /> : null}
        {computer.live ? null : (
          <Text testID="preview-no-machine" variant="secondary" color="textSecondary" style={styles.words}>
            {say.waiting(target.name)}
          </Text>
        )}
        <View style={styles.words}>
          {state.kind === "starting" ? (
            <Button testID="preview-cancel" wide label={say.cancel} onPress={stop} />
          ) : (
            <Button testID="preview-start" wide kind="primary" label={say.start} disabled={!valid || !computer.live} onPress={start} />
          )}
        </View>
        {state.kind === "starting" ? <Loading inline label={say.starting(number)} /> : null}
      </View>
    </Screen>
  );
}

type RunningSiteProps = { site: StartedSite; port: number; onStop: () => void; onRestart: () => void };

function RunningSite({ site, port, onStop, onRestart }: RunningSiteProps) {
  const { colors } = useTheme();
  const web = useRef<WebView<object>>(null);
  const asking = useRef(false);
  const [lost, setLost] = useState(false);

  /** The site stays in the frame; whatever lies elsewhere opens in the browser if the person agrees. */
  const leave = (url: string) => {
    const target = linkTarget("", url);
    if (target.kind !== "web" || asking.current) return;
    asking.current = true;
    const end = () => void (asking.current = false);
    Alert.alert(strings.files.openLink(new URL(target.url).host), say.leaves, [
      { text: say.cancel, style: "cancel", onPress: end },
      { text: strings.files.open, onPress: () => void Linking.openURL(target.url).catch((error: unknown) => console.warn("no app opens this link", error)).finally(end) },
    ], { onDismiss: end });
  };
  return (
    <>
      <View style={[styles.bar, { borderColor: colors.border }]}>
        <Text testID="preview-address" variant="mono" color="textSecondary" style={styles.address}>
          {say.address(port)}
        </Text>
        <IconButton icon="back" label={say.back} onPress={() => web.current?.goBack()} />
        <IconButton icon="refresh" label={say.reload} onPress={() => web.current?.reload()} />
        <Button testID="preview-stop" kind="plain" label={say.stop} onPress={onStop} />
      </View>
      {lost ? (
        <View style={styles.form}>
          <ErrorNote message={say.lost} action={{ label: say.startAgain, onPress: onRestart }} />
        </View>
      ) : (
        <WebView<object>
          ref={web}
          testID="preview-frame"
          // No `onMessage`: the site gets no way to speak to the app.
          source={{ uri: site.url }}
          style={styles.screen}
          originWhitelist={["*"]}
          onShouldStartLoadWithRequest={({ url, isTopFrame }) => {
            if (url === site.origin || url.startsWith(`${site.origin}/`) || /^about:(blank|srcdoc)$/.test(url)) return true;
            if (isTopFrame !== false) leave(url);
            return false;
          }}
          onError={() => setLost(true)}
          onContentProcessDidTerminate={() => web.current?.reload()}
          onRenderProcessGone={() => setLost(true)}
          allowsBackForwardNavigationGestures={false}
          allowsInlineMediaPlayback
          allowFileAccess={false}
          geolocationEnabled={false}
          mixedContentMode="never"
          setSupportMultipleWindows={false}
          sharedCookiesEnabled={false}
          webviewDebuggingEnabled={__DEV__}
        />
      )}
    </>
  );
}

const styles = StyleSheet.create({
  screen: { flex: 1 },
  form: { gap: space.l, paddingVertical: space.l },
  words: { paddingHorizontal: space.l },
  bar: { flexDirection: "row", flexWrap: "wrap", alignItems: "center", paddingLeft: space.l, borderBottomWidth: StyleSheet.hairlineWidth },
  address: { flexGrow: 1 },
});
