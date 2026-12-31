// Jest loads "type": "module" packages as native ES modules when node:vm has SyntheticModule. Node
// hides it behind a flag, Bun always has it, and an ES module that imports react-native evaluates
// every lazy export of it, which fails outside an app. Without it Jest uses the Babel transform.
require("node:vm").SyntheticModule = undefined;
