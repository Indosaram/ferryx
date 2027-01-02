// Jest prints the stack of a failed expectation, and in Bun's stack the message is missing.
const capture = Error.captureStackTrace;
Error.captureStackTrace = (target: Error, from) => {
  capture(target, from);
  if (target.message && !target.stack?.includes(target.message)) target.stack = `${target.name}: ${target.message}\n${target.stack ?? ""}`;
};

jest.mock("react-native-keyboard-controller", () => jest.requireActual("react-native-keyboard-controller/jest"));
jest.mock("expo-network", () => ({
  addNetworkStateListener: () => ({ remove() {} }),
  getNetworkStateAsync: async () => ({ type: "WIFI", isConnected: true }),
}));
// A screen with a web view loads with the whole navigator, and Jest has no native part for it.
jest.mock("react-native-webview", () => jest.requireActual("../src/features/testing/webview"));
jest.mock("../modules/ferryx-composer", () => jest.requireActual("../src/features/chat/composer/testing/phoneParts"));
jest.mock("../modules/ferryx-push", () => jest.requireActual("../src/features/alerts/testing/fakePush"));
jest.mock("react-native-worklets", () => jest.requireActual("react-native-worklets/src/mock"));
// The mail engine and its system sheets are native. An engine that never answers leaves mail at "checking".
jest.mock("../modules/ferryx-mail-background", () => ({ mailFiles: {} }));
jest.mock("../src/features/mail/data/native", () => ({
  phoneMailNative: () => ({ handOff: {}, launch: () => new Promise(() => {}), refusal: () => null, alerts: () => ({}), links: () => () => {} }),
}));
// The provider draws nothing until the native side reports the window's insets, so give it some. The
// library itself stays real: a screen that reads the insets with no provider above it fails here too.
jest.mock("react-native-safe-area-context", () => ({
  ...jest.requireActual("react-native-safe-area-context"),
  initialWindowMetrics: { frame: { x: 0, y: 0, width: 390, height: 844 }, insets: { top: 47, bottom: 34, left: 0, right: 0 } },
}));

// The system menu is native. Here it is a view that hears the name of an entry; an entry that is not
// there or cannot be chosen fails the test.
jest.mock("@expo/ui/community/menu", () => {
  const { createElement } = jest.requireActual("react");
  const { View } = jest.requireActual("react-native");
  return {
    MenuView: ({ actions, onPressAction, children }: { actions: { title: string; attributes?: { disabled?: boolean } }[]; onPressAction(event: object): void; children: unknown }) =>
      createElement(View, { onAccessibilityAction({ nativeEvent: { actionName } }: { nativeEvent: { actionName: string } }) {
        const entry = actions.find(({ title }) => title === actionName);
        if (!entry || entry.attributes?.disabled) throw new Error(`The menu does not offer "${actionName}", only ${actions.map(({ title }) => title).join(", ")}`);
        onPressAction({ nativeEvent: { event: actionName } });
      } }, children),
  };
});

jest.mock("../modules/ferryx-terminal", () => jest.requireActual("../modules/ferryx-terminal/testing"));

// Its native side answers nothing here.
jest.mock("expo-crypto", () => ({ ...jest.requireActual("expo-crypto"), randomUUID: jest.requireActual("node:crypto").randomUUID }));

// The stand-in of React Native is as wide as a tablet. Tests are about a phone unless they say otherwise.
jest.requireActual("react-native").Dimensions.set({ window: { width: 390, height: 844, scale: 3, fontScale: 1 } });

// Bun has these everywhere, and a phone has none of them: code shared with the web app that reaches for
// one while it loads closes the app at its start.
for (const name of ["addEventListener", "removeEventListener", "dispatchEvent", "BroadcastChannel"]) {
  Reflect.deleteProperty(globalThis, name);
  if (name in globalThis) Object.defineProperty(globalThis, name, { value: undefined, configurable: true, writable: true });
}
