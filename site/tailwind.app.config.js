import path from "node:path";
import { fileURLToPath } from "node:url";
import app from "../ui/tailwind.config.js";

const root = path.dirname(fileURLToPath(import.meta.url));

/** The desktop app's own Tailwind theme, for the demo page that runs the app's components. */
export default { ...app, content: [path.join(root, "../ui/src/**/*.{ts,tsx}"), path.join(root, "src/demo/**/*.{ts,tsx}")] };
