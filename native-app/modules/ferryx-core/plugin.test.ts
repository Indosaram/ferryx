const { addRustContext } = require("./plugin.js") as { addRustContext(source: string): string };

const APPLICATION = "class MainApplication {\n  override fun onCreate() {\n    super.onCreate()\n    loadReactNative(this)\n  }\n}\n";

test("Rust gets the context first in Application.onCreate, and only once", () => {
  const patched = addRustContext(APPLICATION);
  expect(patched).toContain("super.onCreate()\n    com.ferryx.core.RustContext.initialize(this)\n    loadReactNative");
  expect(addRustContext(patched)).toBe(patched);
});

test("an Application without onCreate stops the prebuild", () => {
  expect(() => addRustContext("class MainApplication")).toThrow("super.onCreate");
});
