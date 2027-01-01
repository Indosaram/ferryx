import { registerRootComponent } from "expo";

import { rustInitFailure } from "./modules/ferryx-core/src/initFailure";
import { App } from "./src/App";

// Loading the module installs its close-before-reload hook, so that no tunnel outlives the
// JavaScript. Not when Rust did not start: loading would throw before the app could say why.
if (!rustInitFailure()) require("./modules/ferryx-core/src");

registerRootComponent(App);
