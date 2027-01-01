#!/usr/bin/env bun
// Fails when a finished app does not have the network rules of the published one.
//
//   bun scripts/release/network-check.mjs android <app.apk> <aapt2>
//   bun scripts/release/network-check.mjs ios <App.app>
//
// Exit 0 when they agree, 1 when not, 2 bad usage.
import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import path from "node:path";

const RULES = path.join(import.meta.dir, "../../../mobile/android-templates/network_security_config.xml");

const element = name => ({ name, attributes: {}, text: "", children: [] });

/** The root element of an XML source. */
export function parseSource(source) {
  const open = [element("")];
  for (const [, comment, end, name, attributes, empty, text] of source.matchAll(/(<!--[\s\S]*?-->|<\?[\s\S]*?\?>)|<(\/?)([\w-]+)([^>]*?)(\/?)>|([^<]+)/g)) {
    if (comment) continue;
    if (text) open.at(-1).text += text.trim();
    else if (end) open.pop();
    else {
      const next = element(name);
      for (const [, key, value] of attributes.matchAll(/([\w:-]+)="([^"]*)"/g)) next.attributes[key] = value;
      open.at(-1).children.push(next);
      if (!empty) open.push(next);
    }
  }
  return open[0].children[0];
}

/** The root element in the output of `aapt2 dump xmltree`, whose indentation is the nesting. */
export function parseDump(dump) {
  const open = [{ depth: -1, node: element("") }];
  for (const line of dump.split("\n")) {
    const found = /^(\s*)E: ([\w.-]+)/.exec(line);
    if (found) {
      const depth = found[1].length;
      while (open.at(-1).depth >= depth) open.pop();
      const node = element(found[2]);
      open.at(-1).node.children.push(node);
      open.push({ depth, node });
      continue;
    }
    const attribute = /^\s*A: (?:[^=]*:)?([\w-]+)(?:\(0x[0-9a-f]+\))?=(?:"([^"]*)"|(\S+))/.exec(line);
    if (attribute) open.at(-1).node.attributes[attribute[1]] = attribute[2] ?? attribute[3];
    const text = /^\s*T: '(.*)'/.exec(line);
    if (text) open.at(-1).node.text += text[1].trim();
  }
  return open[0].node.children[0];
}

/** The file of the rules inside an APK, whose name R8 shortens. Takes two outputs of aapt2. */
export function rulesFile(manifest, resources) {
  const application = parseDump(manifest).children.find(({ name }) => name === "application");
  const id = application?.attributes.networkSecurityConfig?.replace(/^@/, "");
  if (!id) throw new Error("the app names no network security configuration");
  const entry = resources.split(/^\s*resource (?=0x)/m).find(text => text.startsWith(`${id} `)) ?? "";
  const files = [...entry.matchAll(/\(file\) (\S+)/g)].map(match => match[1]);
  if (files.length !== 1) throw new Error(`the network security configuration ${id} has ${files.length} files`);
  return files[0];
}

export function checkAndroid(dump, source) {
  if (JSON.stringify(parseDump(dump)) !== JSON.stringify(parseSource(source))) {
    throw new Error("the network security configuration is not the one of the published app");
  }
}

/** `ats` is NSAppTransportSecurity of the Info.plist. An exception that is false is none. */
export function checkIos(ats) {
  const exceptions = Object.entries(ats ?? {}).filter(([, value]) => value !== false);
  if (JSON.stringify(exceptions) !== '[["NSAllowsLocalNetworking",true]]') {
    throw new Error(`the exceptions to App Transport Security are ${JSON.stringify(exceptions)}, not the local network alone`);
  }
}

if (import.meta.main) {
  const [platform, app, aapt2] = process.argv.slice(2);
  const run = (program, ...args) => execFileSync(program, args, { encoding: "utf8", maxBuffer: 1 << 28 });
  try {
    if (platform === "android" && app && aapt2) {
      const tree = file => run(aapt2, "dump", "xmltree", "--file", file, app);
      const file = rulesFile(tree("AndroidManifest.xml"), run(aapt2, "dump", "resources", app));
      checkAndroid(tree(file), readFileSync(RULES, "utf8"));
      console.log(`network-check: ${app} has the network rules of the published app, in ${file}`);
    } else if (platform === "ios" && app) {
      const info = JSON.parse(run("plutil", "-convert", "json", "-o", "-", path.join(app, "Info.plist")));
      checkIos(info.NSAppTransportSecurity);
      console.log(`network-check: ${app} reaches the local network without TLS and nothing else`);
    } else {
      console.error("usage: network-check.mjs android <app.apk> <aapt2> | ios <App.app>");
      process.exit(2);
    }
  } catch (error) {
    console.error(`FAIL ${app}: ${error.message}`);
    process.exit(1);
  }
}
