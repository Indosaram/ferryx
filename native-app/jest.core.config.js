// Runs the tests of packages/remote-core, the same files ui runs under Vitest. It is a run of its
// own so that finding none of them fails it (Jest's default), whatever the app's own tests do.
const path = require("node:path");

module.exports = {
  rootDir: path.join(__dirname, ".."),
  roots: ["<rootDir>/packages/remote-core/test"],
  testMatch: ["**/*.test.ts"],
  testEnvironment: "node",
  transform: {
    "\\.tsx?$": [
      require.resolve("babel-jest"),
      { babelrc: false, configFile: false, presets: [require.resolve("babel-preset-expo")] },
    ],
  },
  modulePaths: [path.join(__dirname, "node_modules")],
};
