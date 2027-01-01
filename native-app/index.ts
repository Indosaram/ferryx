import { registerRootComponent } from "expo";

import { App } from "./src/App";
import { startCore } from "./src/coreStart";

startCore();
// A build for checks on a simulator names its computer here, see src/features/testing/StageApp.tsx. Every
// other build leaves the variable out, and the bundler then leaves the branch and its module out.
if (process.env.EXPO_PUBLIC_FERRYX_STAGE) {
  const { stageApp } = require("./src/features/testing/StageApp") as typeof import("./src/features/testing/StageApp");
  registerRootComponent(stageApp(JSON.parse(process.env.EXPO_PUBLIC_FERRYX_STAGE)));
} else {
  registerRootComponent(App);
}
