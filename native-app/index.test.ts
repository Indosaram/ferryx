const mockLoaded = jest.fn();
const mockFailure = jest.fn<string | null, []>();
jest.mock("expo", () => ({ registerRootComponent: () => {} }));
jest.mock("./src/App", () => ({ App: () => null }));
jest.mock("./modules/ferryx-core/src/initFailure", () => ({ rustInitFailure: () => mockFailure() }));
jest.mock("./modules/ferryx-core/src", () => {
  mockLoaded();
  return {};
});

test.each([
  [null, 1],
  ["UnsatisfiedLinkError: Rust could not start; see logcat", 0],
])("the app loads the core, with its reload hook, only when Rust started (%s)", (failure, loads) => {
  mockLoaded.mockClear();
  mockFailure.mockReturnValue(failure);
  jest.isolateModules(() => {
    require("./index");
  });
  expect(mockLoaded).toHaveBeenCalledTimes(loads);
});
