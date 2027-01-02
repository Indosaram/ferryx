import { forwardRef, useImperativeHandle } from "react";
import { View } from "react-native";
import type { WebViewProps } from "react-native-webview";

/** The web views on the screen, last opened last. Their native part does not exist in Jest. */
export const webViews: { props: WebViewProps; scripts: string[]; calls: string[] }[] = [];

export const WebView = forwardRef<unknown, WebViewProps>(function FakeWebView(props, ref) {
  const known = webViews.find((view) => view.props.testID === props.testID);
  const view = known ?? { props, scripts: [], calls: [] };
  view.props = props;
  if (!known) webViews.push(view);
  useImperativeHandle(ref, () => ({
    injectJavaScript: (script: string) => void view.scripts.push(script),
    requestFocus: () => void view.calls.push("requestFocus"),
    reload: () => void view.calls.push("reload"),
    goBack: () => void view.calls.push("goBack"),
  }));
  return <View testID={props.testID} />;
});
