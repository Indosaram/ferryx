// The pages that draw files run in a web view, so their tests get a document, and nothing of React Native.
module.exports = {
  testEnvironment: "jsdom",
  // The packages of the pages are ES modules.
  transformIgnorePatterns: [],
  transform: {
    "\\.(js|mjs|cjs|tsx?)$": [
      require.resolve("babel-jest"),
      { babelrc: false, configFile: false, presets: [require.resolve("babel-preset-expo")] },
    ],
  },
  moduleNameMapper: { "\\.css$": "<rootDir>/emptyStyle.js" },
  modulePaths: ["<rootDir>/../../../../node_modules"],
};
