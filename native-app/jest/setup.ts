jest.mock("react-native-keyboard-controller", () => jest.requireActual("react-native-keyboard-controller/jest"));
jest.mock("expo-network", () => ({
  addNetworkStateListener: () => ({ remove() {} }),
  getNetworkStateAsync: async () => ({ type: "WIFI", isConnected: true }),
}));
// A screen with a web view loads with the whole navigator, and Jest has no native part for it.
jest.mock("react-native-webview", () => jest.requireActual("../src/features/testing/webview"));
jest.mock("react-native-worklets", () => jest.requireActual("react-native-worklets/src/mock"));
// The provider draws nothing until the native side reports the window's insets, so give it some. The
// library itself stays real: a screen that reads the insets with no provider above it fails here too.
jest.mock("react-native-safe-area-context", () => ({
  ...jest.requireActual("react-native-safe-area-context"),
  initialWindowMetrics: { frame: { x: 0, y: 0, width: 390, height: 844 }, insets: { top: 47, bottom: 34, left: 0, right: 0 } },
}));
