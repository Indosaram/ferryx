// Builds the offline page (packages/mail-html/src/offline.ts) into the app with every prebuild.
const { createHash } = require("node:crypto");
const { mkdirSync, writeFileSync } = require("node:fs");
const path = require("node:path");
const { withDangerousMod } = require("expo/config-plugins");

const SCRIPT = path.join(__dirname, "../../../packages/mail-html/src/offline.ts");
const PAGES = {
  android: path.join(__dirname, "android/src/main/assets/ferryx-mail/offline.html"),
  ios: path.join(__dirname, "ios/offline.html"),
};

/** A page that runs this one script and can load nothing. */
async function offlinePage() {
  const built = await Bun.build({
    entrypoints: [SCRIPT],
    target: "browser",
    format: "iife",
    minify: true,
    plugins: [
      {
        name: "packages of the app",
        // packages/mail-html has no node_modules of its own.
        setup: (build) => void build.onResolve({ filter: /^dompurify$/ }, () => ({ path: require.resolve("dompurify") })),
      },
    ],
  });
  if (!built.success) throw new AggregateError(built.logs, "ferryx-mail-webview: the offline page did not build");
  const script = (await built.outputs[0].text()).replace(/<\/(script)/gi, "<\\/$1");
  const hash = createHash("sha256").update(script).digest("base64");
  return `<!DOCTYPE html><html><head><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="default-src 'none'; script-src 'sha256-${hash}'"><script>${script}</script></head><body></body></html>\n`;
}

module.exports = (config) =>
  Object.entries(PAGES).reduce(
    (changed, [platform, file]) =>
      withDangerousMod(changed, [
        platform,
        async (mod) => {
          mkdirSync(path.dirname(file), { recursive: true });
          writeFileSync(file, await offlinePage());
          return mod;
        },
      ]),
    config,
  );
module.exports.offlinePage = offlinePage;
