const { addRustContext, addStatusPackage } = require("./plugin.js") as Record<string, (source: string) => string>;

const APPLICATION = "class MainApplication {\n  override fun onCreate() {\n    super.onCreate()\n    loadReactNative(this)\n  }\n}\n";

test("Rust gets the context first in Application.onCreate, and only once", () => {
  const patched = addRustContext!(APPLICATION);
  expect(patched).toContain("super.onCreate()\n    com.ferryx.core.RustContext.initialize(this)\n    loadReactNative");
  expect(addRustContext!(patched)).toBe(patched);
});

test("an Application without onCreate stops the prebuild", () => {
  expect(() => addRustContext!("class MainApplication")).toThrow("super.onCreate");
});

test("the status package joins the list once, and a missing list stops the prebuild", () => {
  const patched = addStatusPackage!("PackageList(this).packages.apply {\n}");
  expect(patched).toContain("add(com.ferryx.core.FerryxStatusPackage())");
  expect(addStatusPackage!(patched)).toBe(patched);
  expect(() => addStatusPackage!("class MainApplication")).toThrow("package list");
});
