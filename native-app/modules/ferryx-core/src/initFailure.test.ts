import { NativeModules } from "react-native";

import { rustInitFailure } from "./initFailure";

test("JavaScript reads why Rust did not start", () => {
  expect(rustInitFailure()).toBeNull();
  NativeModules.FerryxStatus = { initFailure: "UnsatisfiedLinkError: no library" };
  expect(rustInitFailure()).toBe("UnsatisfiedLinkError: no library");
  delete NativeModules.FerryxStatus;
});
