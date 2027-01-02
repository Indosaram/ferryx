jest.mock("react-native-keyboard-controller", () => jest.requireActual("react-native-keyboard-controller/jest"));
jest.mock("expo-network", () => ({
  addNetworkStateListener: () => ({ remove() {} }),
  getNetworkStateAsync: async () => ({ type: "WIFI", isConnected: true }),
}));
jest.mock("react-native-worklets", () => jest.requireActual("react-native-worklets/src/mock"));
// The mail engine and its system sheets are native. An engine that never answers leaves mail at "checking".
jest.mock("../modules/ferryx-mail-background", () => ({ mailFiles: {} }));
jest.mock("../src/features/mail/data/native", () => ({
  phoneMailNative: () => ({ handOff: {}, launch: () => new Promise(() => {}), refusal: () => null, links: () => () => {} }),
}));
// The provider draws nothing until the native side reports the window's insets, so give it some. The
// library itself stays real: a screen that reads the insets with no provider above it fails here too.
jest.mock("react-native-safe-area-context", () => ({
  ...jest.requireActual("react-native-safe-area-context"),
  initialWindowMetrics: { frame: { x: 0, y: 0, width: 390, height: 844 }, insets: { top: 47, bottom: 34, left: 0, right: 0 } },
}));
