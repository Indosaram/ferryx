const path = require("node:path");
const { getDefaultConfig } = require("expo/metro-config");
const { writeSymbolFont } = require("./scripts/symbol-font.cjs");

writeSymbolFont();

const config = getDefaultConfig(__dirname);
// src/ui/theme/engine.js uses the theme code of the desktop app, src/connection/wire the shared
// protocol code, src/features the file and browser protocols of ui/src/remote. Files out there find packages here.
config.watchFolders = [...config.watchFolders, path.join(__dirname, "../ui/src/lib"), path.join(__dirname, "../ui/src/remote"), path.join(__dirname, "../ui/src/mail/app/i18n"), path.join(__dirname, "../packages/remote-core/src")];
config.resolver.nodeModulesPaths = [path.join(__dirname, "node_modules")];
// A hook out there must use the React of this app, also where ui/node_modules has its own.
config.resolver.resolveRequest = (context, name, platform) =>
  context.resolveRequest(name === "react" || name.startsWith("react/") ? { ...context, originModulePath: __filename } : context, name, platform);

module.exports = config;
