import { registerRootComponent } from "expo";

import { App } from "./src/App";
import { startCore } from "./src/coreStart";

startCore();
registerRootComponent(App);
