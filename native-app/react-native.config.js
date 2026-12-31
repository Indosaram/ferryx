const path = require("node:path");

// Local native modules that React Native autolinks; Expo modules under modules/ need no entry.
module.exports = {
  dependencies: {
    "ferryx-core": { root: path.join(__dirname, "modules/ferryx-core") },
  },
};
