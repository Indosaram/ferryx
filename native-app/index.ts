import { registerRootComponent } from "expo";
import Constants from "expo-constants";

import { App } from "./src/App";
import { startCore } from "./src/coreStart";

startCore();
const stage: string | undefined = Constants.expoConfig?.extra?.stage;
const { stageApp } = (stage ? require("./src/features/testing/StageApp") : {}) as Partial<typeof import("./src/features/testing/StageApp")>;
registerRootComponent(stage && stageApp ? stageApp(JSON.parse(stage)) : App);
