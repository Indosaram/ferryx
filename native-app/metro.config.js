const path = require("node:path");
const { getDefaultConfig } = require("expo/metro-config");

const config = getDefaultConfig(__dirname);
// src/ui/theme/engine.js and src/features/terminal/shared.js use code of the previous app,
// src/connection/wire the shared protocol code. Files out there find packages here.
config.watchFolders = [...config.watchFolders, path.join(__dirname, "../ui/src/lib"), path.join(__dirname, "../ui/src/components"), path.join(__dirname, "../packages/remote-core/src")];
config.resolver.nodeModulesPaths = [path.join(__dirname, "node_modules")];

module.exports = config;
