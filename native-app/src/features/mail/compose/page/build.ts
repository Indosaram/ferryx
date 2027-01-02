// Turns the mail editor into the string the app carries. `bun install` runs it, as it does for the
// pages of features/files: bun src/features/mail/compose/page/build.ts
import { mkdirSync, writeFileSync } from "node:fs";
import path from "node:path";

const here = import.meta.dir;
const app = path.resolve(here, "../../../../..");

/** The packages of the repository have no node_modules of their own. */
const fromTheApp: Bun.BunPlugin = {
  name: "from-the-app",
  setup(build) {
    build.onResolve({ filter: /^(@tiptap\/|dompurify$)/ }, ({ path: name, importer }) => (importer.includes("/node_modules/") ? undefined : { path: Bun.resolveSync(name, app) }));
  },
};

const { outputs } = await Bun.build({ entrypoints: [path.join(here, "editor.ts")], target: "browser", format: "iife", minify: true, plugins: [fromTheApp] });
const packed = Buffer.from(Bun.gzipSync(await outputs[0]!.arrayBuffer(), { library: "libdeflate", level: 12 })).toString("base64");
mkdirSync(path.join(here, "../generated"), { recursive: true });
writeFileSync(path.join(here, "../generated/editorPage.js"), `// Made by page/build.ts.\nexport const packed = "${packed}";\n`);
console.log(`editor page: ${packed.length} bytes, ${path.relative(app, here)}`);
