import { NativeModules } from "react-native";

import { rustInitFailure } from "./initFailure";

test("JavaScript reads why Rust did not start", () => {
  expect(rustInitFailure()).toBeNull();
  NativeModules.FerryxStatus = { initFailure: "UnsatisfiedLinkError: no library" };
  expect(rustInitFailure()).toBe("UnsatisfiedLinkError: no library");
  delete NativeModules.FerryxStatus;
});

jest.mock("./generated", () => {
  throw new Error("no library");
});

// Importing the module's index loads the library, so the reader must not go through it.
test("the reader loads when the library cannot", () => {
  expect(() => require(".")).toThrow("no library");
  jest.isolateModules(() => {
    expect(() => require("./initFailure")).not.toThrow();
  });
});
