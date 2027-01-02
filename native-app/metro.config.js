const path = require("node:path");
const { getDefaultConfig } = require("expo/metro-config");
const { writeSymbolFont } = require("./scripts/symbol-font.cjs");

writeSymbolFont();

const config = getDefaultConfig(__dirname);
// src/ui/theme/engine.js uses the theme code of the desktop app, src/features/worktrees/shared.js its
// worktree list, src/features/mail/accounts its list of mail providers, src/features/terminal/shared.js
// the terminal code of the previous app, the file, browser and chat features the protocols and models
// of ui/src/remote, src/connection/wire the shared protocol code, and the mail reader the mail code. Files out there find packages here.
config.watchFolders = [...config.watchFolders, path.join(__dirname, "../ui/src"), path.join(__dirname, "../packages/remote-core/src"), path.join(__dirname, "../packages/mail-html/src"), path.join(__dirname, "../packages/mail-editor/src")];
// Only the mail check of src/navigation/RootStack.tsx reads the hostile mail of the unit tests.
if (process.env.EXPO_PUBLIC_FERRYX_MAIL_CHECK) config.watchFolders.push(path.join(__dirname, "../packages/mail-html/test"));
config.resolver.nodeModulesPaths = [path.join(__dirname, "node_modules")];
// A hook out there must use the React of this app, also where ui/node_modules has its own.
config.resolver.resolveRequest = (context, name, platform) =>
  // The markdown parser brings KaTeX along for HTML, which the app does not make: its pages draw the formulas.
  // It also brings the way back from a tree to markdown, which nothing here takes.
  // The chat model of the web app names that app's own ways to a computer, and is given this app's connection instead.
  name === "katex" || name === "mdast-util-to-markdown" || (/\/(remoteClient|relayE2E)$/.test(name) && context.originModulePath.includes("/ui/src/remote/"))
    ? { type: "empty" }
    : context.resolveRequest(name === "react" || name.startsWith("react/") ? { ...context, originModulePath: __filename } : context, name, platform);

module.exports = config;
