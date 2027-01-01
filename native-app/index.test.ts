const mockLoaded = jest.fn();
const mockFailure = jest.fn<string | null, []>();
const mockRegister = jest.fn();
jest.mock("expo", () => ({ registerRootComponent: (app: unknown) => mockRegister(app) }));
jest.mock("./src/App", () => ({ App: () => null }));
jest.mock("./modules/ferryx-core/src/initFailure", () => ({ rustInitFailure: () => mockFailure() }));
jest.mock("./modules/ferryx-core/src", () => {
  mockLoaded();
  return {};
});

const initFailure = "UnsatisfiedLinkError: Rust could not start; see logcat";

test.each([
  ["Rust started", null, () => ({}), 1, null],
  ["Rust did not start", initFailure, () => ({}), 0, initFailure],
  [
    "the bindings do not load",
    null,
    (): never => {
      throw new TypeError("no such file /data/app/secret-path/lib.so");
    },
    1,
    "TypeError: Rust could not start",
  ],
])("the app is registered and knows why connections cannot work: %s", (_name, failure, load, loads, reason) => {
  mockLoaded.mockReset();
  mockLoaded.mockImplementation(load);
  mockRegister.mockClear();
  mockFailure.mockReturnValue(failure);
  const logged = jest.spyOn(console, "error").mockImplementation(() => {});
  jest.isolateModules(() => {
    require("./index");
    expect(require("./src/coreStart").coreFailure).toBe(reason);
  });
  expect(mockRegister).toHaveBeenCalledTimes(1);
  expect(mockLoaded).toHaveBeenCalledTimes(loads);
  logged.mockRestore();
});
