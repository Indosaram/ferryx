// Rust finds Kotlin classes by name, which neither compiler checks. A release build must hold each of
// them under that name, with the static methods Rust calls; build-release.sh runs this on the APK
// and on the AAB.
const { readdirSync, readFileSync } = require("node:fs");
const { join } = require("node:path");

const RUST = join(__dirname, "../../../crates/ferryx-mobile-ffi/src");

/**
 * Classes of features this app does not have yet: nothing in it calls the Rust that looks them up.
 * They need libraries or manifest entries of their own. A new name in Rust is not listed here and
 * fails the build, and so does a listed class that the app holds.
 */
const NOT_SHIPPED = {
  "com.ferryx.mobile.BiometricSecretBridge": "biometric unlock",
  "com.ferryx.mobile.PushBridge": "push",
  "com.ferryx.mobile.MailAuthBridge": "mail sign-in",
  "com.ferryx.mobile.MailNoticeBridge": "mail notices",
  "com.ferryx.mobile.MailPeriodicWork": "mail in the background",
  "com.ferryx.mobile.auto.LiveVoiceForegroundService": "Android Auto",
};

/** Classes that only some builds hold: Rust reports their absence, and a build that holds one is checked. */
const OPTIONAL = {
  "com.ferryx.mobile.FcmTokenSource": "no google-services.json",
};

/** Stands for a call whose name or signature is not written out, so nothing can check it. */
const COMPOSED = "a composed name";

/** Our classes named in Rust sources, each with the static methods called on it, as "name(signature)". */
function namesIn(sources) {
  const found = new Map();
  for (const source of sources) {
    const code = source.replace(/^\s*\/\/.*$/gm, "");
    let methods = null;
    // A call belongs to the class named last before it.
    for (const [, name, method, signature] of code.matchAll(
      /"((?:[a-z]\w*[./])+[A-Z]\w*)"|call_static_method\((?:\s*&?\w+,\s*"(\w+)",\s*"([^"]+)")?/g,
    )) {
      if (name) {
        const className = name.replaceAll("/", ".");
        methods = null;
        if (!className.startsWith("com.ferryx.")) continue;
        methods = found.get(className) ?? new Set();
        found.set(className, methods);
      } else {
        methods?.add(method ? method + signature : COMPOSED);
      }
    }
  }
  return found;
}

function rustNames(directory = RUST) {
  const files = readdirSync(directory, { recursive: true }).filter((file) => file.endsWith(".rs"));
  return namesIn(files.map((file) => readFileSync(join(directory, file), "utf8")));
}

/** The classes a DEX file defines, each with its static methods. */
function dexClasses(dex) {
  const u32 = (at) => dex.readUInt32LE(at);
  let at = 0;
  const uleb = () => {
    for (let value = 0, shift = 0; ; shift += 7) {
      const byte = dex[at++];
      value |= (byte & 0x7f) << shift;
      if (byte < 0x80) return value;
    }
  };
  const text = (index) => {
    at = u32(u32(60) + index * 4);
    uleb();
    return dex.toString("utf8", at, dex.indexOf(0, at));
  };
  const type = (index) => text(u32(u32(68) + index * 4));
  const method = (index) => {
    const id = u32(92) + index * 8;
    const proto = u32(76) + dex.readUInt16LE(id + 2) * 12;
    const list = u32(proto + 8);
    const parameters = Array.from({ length: list ? u32(list) : 0 }, (_, n) => type(dex.readUInt16LE(list + 4 + n * 2)));
    return `${text(u32(id + 4))}(${parameters.join("")})${type(u32(proto + 4))}`;
  };
  const classes = new Map();
  for (let n = 0; n < u32(96); n++) {
    const definition = u32(100) + n * 32;
    const name = type(u32(definition)).slice(1, -1).replaceAll("/", ".");
    if (!name.startsWith("com.ferryx.")) continue;
    const methods = [];
    classes.set(name, methods);
    at = u32(definition + 24);
    if (!at) continue;
    const [staticFields, instanceFields, direct] = [uleb(), uleb(), uleb(), uleb()];
    for (let field = 0; field < staticFields + instanceFields; field++) uleb(), uleb();
    for (let left = direct, index = 0; left > 0; left--) {
      index += uleb();
      const flags = uleb();
      uleb();
      if (flags & 8) methods.push(index);
    }
    classes.set(name, methods.map(method));
  }
  return classes;
}

/** Every reason why Rust would not find what it looks for among `classes`. */
function problems(names, classes, notShipped = NOT_SHIPPED) {
  const wrong = [];
  for (const [name, methods] of names) {
    const held = classes.get(name);
    if (notShipped[name]) {
      if (held) wrong.push(`${name} is in the app but still listed as not shipped`);
    } else if (!held && OPTIONAL[name]) continue;
    else if (!held) wrong.push(`no class ${name}`);
    else for (const method of methods) {
      if (method === COMPOSED) wrong.push(`Rust calls ${name} by a composed name; write the name and the signature out`);
      else if (!held.includes(method)) wrong.push(`no static method ${name}.${method}`);
    }
  }
  for (const name of Object.keys(notShipped)) if (!names.has(name)) wrong.push(`${name} is listed as not shipped, but Rust does not look for it`);
  return wrong;
}

async function checkApp(file) {
  const { zipEntries } = await import("../../scripts/release/inspect.mjs");
  const classes = new Map();
  for (const [name, content] of zipEntries(readFileSync(file))) {
    if (/^(?:base\/dex\/)?classes\d*\.dex$/.test(name)) for (const [found, methods] of dexClasses(content)) classes.set(found, methods);
  }
  const names = rustNames();
  const wrong = problems(names, classes);
  if (wrong.length > 0) throw new Error(`ferryx-core: Rust cannot find its Kotlin side in ${file}:\n  ${wrong.join("\n  ")}`);
  for (const [name, methods] of names) {
    if (OPTIONAL[name] && !classes.has(name)) console.log(`left out: ${name} (${OPTIONAL[name]})`);
    else console.log(NOT_SHIPPED[name] ? `not shipped: ${name} (${NOT_SHIPPED[name]})` : `found: ${name}, ${methods.size} methods`);
  }
}

module.exports = { namesIn, rustNames, dexClasses, problems, checkApp };

if (require.main === module) {
  const [file] = process.argv.slice(2);
  if (!file) throw new Error("usage: jniChecks.js <app.apk | app.aab>");
  checkApp(file).catch((error) => {
    console.error(error.message);
    process.exit(1);
  });
}
