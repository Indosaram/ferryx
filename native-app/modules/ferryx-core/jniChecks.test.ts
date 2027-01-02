type Names = Map<string, Set<string>>;
const { namesIn, rustNames, dexClasses, problems } = require("./jniChecks.js") as {
  namesIn(sources: string[]): Names;
  rustNames(): Names;
  dexClasses(dex: Buffer): Map<string, string[]>;
  problems(names: Names, classes: Map<string, string[]>, notShipped?: Record<string, string>): string[];
};

/**
 * classes.dex that d8 made of: package com.ferryx.mobile; public class Kept { static int n;
 * public static String one(String a, byte[] b); static void two(); public void three(); }
 */
const KEPT = [
  "ZGV4CjAzOABeft/rB1lrlkfaKzyhaMaKzBAZeZRG6v5oAwAAcAAAAHhWNBIAAAAAAAAAAMgCAAAOAAAAcAAAAAYAAACoAAAAAgAAAMAAAAABAAAA2AAAAAUAAADgAAAAAQAAAAgBAABA",
  "AgAAKAEAAJQBAACcAQAAnwEAAKoBAACvAQAAyQEAAN0BAADxAQAA9AEAAPgBAAD7AQAAAAIAAAcCAAAMAgAAAQAAAAQAAAAFAAAABgAAAAcAAAAIAAAAAwAAAAMAAACMAQAABwAAAAQA",
  "AAAAAAAAAQAAAAkAAAABAAEAAAAAAAEAAAAKAAAAAQABAAsAAAABAAEADAAAAAIAAQAAAAAAAQAAAAEAAAACAAAAAAAAAAIAAAAAAAAArQIAAAAAAAACAAIAAAAAAAAAAAABAAAAEQAA",
  "AAEAAQABAAAAhgEAAAQAAABwEAQAAAAOAAEAAQAAAAAAAAAAAAEAAAAOAAAAAQAAAAAAAACGAQAABwAAAGAAAADYAAABZwAAAA4AAgAOAAAAAgAAAAMABQAGPGluaXQ+AAFJAAlLZXB0",
  "LmphdmEAA0xMTAAYTGNvbS9mZXJyeXgvbW9iaWxlL0tlcHQ7ABJMamF2YS9sYW5nL09iamVjdDsAEkxqYXZhL2xhbmcvU3RyaW5nOwABVgACW0IAAW4AA29uZQAFdGhyZWUAA3R3bwCe",
  "AX5+RDh7ImJhY2tlbmQiOiJkZXgiLCJjb21waWxhdGlvbi1tb2RlIjoicmVsZWFzZSIsImhhcy1jaGVja3N1bXMiOmZhbHNlLCJtaW4tYXBpIjoyNiwic2hhLTEiOiIwODRhODkxMjZh",
  "ZTA1OTZjNTk5MTQzZGY1N2E2NTQ2NDZhZjI4MzEzIiwidmVyc2lvbiI6IjkuMi40LWRldiJ9AAEAAwEACACBgAS8AgEJqAICCOgCAgHUAgAAAA0AAAAAAAAAAQAAAAAAAAABAAAADgAA",
  "AHAAAAACAAAABgAAAKgAAAADAAAAAgAAAMAAAAAEAAAAAQAAANgAAAAFAAAABQAAAOAAAAAGAAAAAQAAAAgBAAABIAAABAAAACgBAAADIAAAAQAAAIYBAAABEAAAAQAAAIwBAAACIAAA",
  "DgAAAJQBAAAAIAAAAQAAAK0CAAAAEAAAAQAAAMgCAAA=",
].join("");

const classes = dexClasses(Buffer.from(KEPT, "base64"));
const call = (method: string, signature: string) => `env.call_static_method(\n  class, "${method}",\n  "${signature}", &[])`;
const source = (...calls: string[]) => `const BRIDGE: &str = "com.ferryx.mobile.Kept";\n${calls.join("\n")}`;

test("the Firebase token source may be missing, and is checked where it is", () => {
  const source = "com.ferryx.mobile.FcmTokenSource";
  const names = new Map([[source, new Set(["fetch(Landroid/content/Context;)Ljava/lang/String;"])]]);
  expect(problems(names, new Map(), {})).toEqual([]);
  expect(problems(names, new Map([[source, []]]), {})).toEqual([`no static method ${source}.fetch(Landroid/content/Context;)Ljava/lang/String;`]);
});

test("reads the classes of a DEX file with their static methods", () => {
  expect([...classes]).toEqual([["com.ferryx.mobile.Kept", ["one(Ljava/lang/String;[B)Ljava/lang/String;", "two()V"]]]);
});

test("finds a class and the methods Rust calls on it", () => {
  const names = namesIn([source(call("one", "(Ljava/lang/String;[B)Ljava/lang/String;"), call("two", "()V"))]);
  expect(problems(names, classes, {})).toEqual([]);
});

test.each([
  ["a renamed class", 'let class = "com/ferryx/mobile/Gone";', "no class com.ferryx.mobile.Gone"],
  ["a method with another signature", source(call("two", "()Z")), "no static method com.ferryx.mobile.Kept.two()Z"],
  ["a method that is not static", source(call("three", "()V")), "no static method com.ferryx.mobile.Kept.three()V"],
  ["a method nobody can check", source("env.call_static_method(class, method, signature, &[])"), "Rust calls com.ferryx.mobile.Kept by a composed name; write the name and the signature out"],
])("reports %s", (_, rust, problem) => {
  expect(problems(namesIn([rust]), classes, {})).toEqual([problem]);
});

test("a class listed as not shipped must be missing from the app and named in Rust", () => {
  const names = namesIn([source()]);
  const kept = { "com.ferryx.mobile.Kept": "a feature" };
  expect(problems(names, new Map(), kept)).toEqual([]);
  expect(problems(names, classes, kept)).toEqual(["com.ferryx.mobile.Kept is in the app but still listed as not shipped"]);
  expect(problems(new Map(), classes, kept)).toEqual(["com.ferryx.mobile.Kept is listed as not shipped, but Rust does not look for it"]);
});

test("every method that Rust calls is written out, so that a release build can check it", () => {
  for (const [name, methods] of rustNames()) expect([name, [...methods].filter((method) => !method.includes("("))]).toEqual([name, []]);
});

test("reads the names out of the Rust source, the store's key bridge among them", () => {
  const names = rustNames();
  const missing = problems(names, new Map());
  expect(missing).toContain("no class com.ferryx.mobile.MailKeystoreBridge");
  expect(names.get("com.ferryx.mobile.MailKeystoreBridge")!.size).toBeGreaterThan(1);
  expect(missing.every((problem) => problem.startsWith("no class "))).toBe(true);
});
