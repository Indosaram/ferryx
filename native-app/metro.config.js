const path = require("node:path");
const { getDefaultConfig } = require("expo/metro-config");

const config = getDefaultConfig(__dirname);
// src/ui/theme/engine.js uses the theme code of the desktop app, src/features/worktrees/shared.js its
// worktree list, src/features/terminal/shared.js the terminal code of the previous app, and
// src/connection/wire the shared protocol code. Files out there find packages here.
config.watchFolders = [...config.watchFolders, path.join(__dirname, "../ui/src"), path.join(__dirname, "../packages/remote-core/src")];
config.resolver.nodeModulesPaths = [path.join(__dirname, "node_modules")];

module.exports = config;
