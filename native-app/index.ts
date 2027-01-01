import { registerRootComponent } from "expo";

import { App } from "./src/App";
import { startCore } from "./src/coreStart";
import { internalBuild } from "./src/internalBuild";

startCore();
// A build for checks on a simulator names its computer here, see src/features/testing/StageApp.tsx.
const stage = internalBuild() ? process.env.EXPO_PUBLIC_FERRYX_STAGE : undefined;
const { stageApp } = (stage ? require("./src/features/testing/StageApp") : {}) as Partial<typeof import("./src/features/testing/StageApp")>;
registerRootComponent(stage && stageApp ? stageApp(JSON.parse(stage)) : App);
