// Turns the diagram page into the string the app carries. `bun install` runs it, as it does for the
// pages of features/files: bun src/features/chat/transcript/page/build.ts
import { mkdirSync, writeFileSync } from "node:fs";
import path from "node:path";

const here = import.meta.dir;
const app = path.resolve(here, "../../../../..");

/**
 * The kinds of diagram that agents write. Each of the others brings a layout engine or a parser of its
 * own; together they would take several times the room of these. One of them shows its source.
 */
const KINDS = /^(flowDiagram|sequenceDiagram|stateDiagram|stateDiagram-v2|classDiagram|classDiagram-v2|erDiagram|ganttDiagram|timeline-definition|dagre)-/;

const onlyTheseKinds: Bun.BunPlugin = {
  name: "only-these-kinds",
  setup(build) {
    // Mermaid and its parser load each kind, layout and grammar on its own. The filter names their files
    // alone: Bun 1.4.0 leaves out parts of a package that are needed when a plugin looks at all imports.
    build.onResolve({ filter: /\/chunks\/|-[A-Z0-9]{8}\.mjs$/ }, ({ path: name, kind, importer }) =>
      kind === "dynamic-import" && /node_modules\/(mermaid|@mermaid-js)\//.test(importer) && !KINDS.test(path.basename(name)) ? { path: name, namespace: "left-out" } : undefined,
    );
    // Formulas in a diagram and hand-drawn looks.
    build.onResolve({ filter: /^katex$/ }, ({ path: name }) => ({ path: name, namespace: "left-out" }));
    build.onLoad({ filter: /./, namespace: "left-out" }, () => ({ contents: "throw new Error('This kind of diagram is not part of the app')", loader: "js" }));
  },
};

const { outputs } = await Bun.build({ entrypoints: [path.join(here, "mermaid.ts")], target: "browser", format: "iife", minify: true, plugins: [onlyTheseKinds] });
const packed = Buffer.from(Bun.gzipSync(await outputs[0]!.arrayBuffer(), { library: "libdeflate", level: 12 })).toString("base64");
mkdirSync(path.join(here, "../generated"), { recursive: true });
writeFileSync(path.join(here, "../generated/mermaidPage.js"), `// Made by page/build.ts.\nexport const packed = "${packed}";\n`);
console.log(`mermaid page: ${packed.length} bytes, ${path.relative(app, here)}`);
