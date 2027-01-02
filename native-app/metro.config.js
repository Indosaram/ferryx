const path = require("node:path");
const { getDefaultConfig } = require("expo/metro-config");

const config = getDefaultConfig(__dirname);
// src/features/mail/accounts uses the list of mail providers of the desktop app.
// src/ui/theme/engine.js uses the theme code of the desktop app, src/connection/wire the shared
// protocol code, and the mail reader the rules for addresses, attachments and buttons. Files out there find packages here.
config.watchFolders = [...config.watchFolders, path.join(__dirname, "../ui/src/lib"), path.join(__dirname, "../ui/src/mail/app/utils"), path.join(__dirname, "../ui/src/mail/common/mail"), path.join(__dirname, "../packages/remote-core/src"), path.join(__dirname, "../packages/mail-html")];
config.resolver.nodeModulesPaths = [path.join(__dirname, "node_modules")];

module.exports = config;
