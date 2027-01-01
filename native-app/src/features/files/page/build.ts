// Turns the viewer pages into the strings the app carries. `bun install` runs it, so a checkout never
// holds a page that is older than its source: bun src/features/files/page/build.ts
import { readdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";

const here = import.meta.dir;
const app = path.resolve(here, "../../../..");

/** Korean, Japanese and Chinese text whose character map is named in the file, not embedded in it. */
const MAPS = /^(Adobe-(Korea1|Japan1|GB1|CNS1)-UCS2|Uni(KS|JIS|GB|CNS)-(UCS2|UTF16|UTF8)-[HV]|KSC(ms-UHC|-EUC)(-HW)?-[HV]|(90ms-RKSJ|EUC|GBK-EUC|GBK2K|ETen-B5)-[HV]|H|V)\.bcmap$/;
const DECODERS = ["openjpeg.wasm", "jbig2.wasm", "qcms_bg.wasm"];

const root = path.join(app, "node_modules/pdfjs-dist");

function pdfFiles(): string {
  const files = [
    ...readdirSync(path.join(root, "cmaps")).filter((name) => MAPS.test(name)).map((name) => path.join("cmaps", name)),
    ...DECODERS.map((name) => path.join("wasm", name)),
  ];
  return JSON.stringify(Object.fromEntries(files.map((file) => [path.basename(file), readFileSync(path.join(root, file)).toString("base64")])));
}

/** The pages use code of ../ui, whose packages have to come from this app. */
const fromThisApp: Bun.BunPlugin = {
  name: "packages-of-this-app",
  setup(build) {
    build.onResolve({ filter: /^pdf-(files|worker)$/ }, ({ path: name }) => ({ path: name, namespace: "made" }));
    build.onLoad({ filter: /^pdf-files$/, namespace: "made" }, () => ({ contents: pdfFiles(), loader: "json" }));
    // The source of the worker, which the page starts from a blob.
    build.onLoad({ filter: /^pdf-worker$/, namespace: "made" }, () => ({ contents: readFileSync(path.join(root, "legacy/build/pdf.worker.min.mjs"), "utf8"), loader: "text" }));
    build.onResolve({ filter: /^[a-z@]/ }, ({ path: name, importer }) => (importer.includes("node_modules") ? undefined : { path: Bun.resolveSync(name, app) }));
    // ui styles its code through CSS imports; page.css styles the pages.
    build.onLoad({ filter: /\.css$/ }, () => ({ contents: "", loader: "js" }));
  },
};

export async function buildPage(entry: "document" | "pdf"): Promise<{ script: string; packed: string }> {
  const result = await Bun.build({
    entrypoints: [path.join(here, `${entry}.ts`)],
    target: "browser",
    format: "iife",
    minify: true,
    define: { "process.env.NODE_ENV": '"production"' },
    plugins: [fromThisApp],
  });
  const script = await result.outputs[0]?.text();
  if (!result.success || !script) throw new AggregateError(result.logs, `the ${entry} page did not build`);
  return { script, packed: Buffer.from(Bun.gzipSync(Buffer.from(script), { level: 9 })).toString("base64") };
}

if (import.meta.main) {
  const style = readFileSync(path.join(here, "page.css"), "utf8").replace(/\n+/g, "\n");
  for (const entry of ["document", "pdf"] as const) {
    const { packed } = await buildPage(entry);
    const file = path.join(here, `../generated/${entry}Page.js`);
    writeFileSync(file, `// Made by page/build.ts.\nexport const packed = "${packed}";\n`);
    console.log(`${entry} page: ${packed.length} bytes`);
  }
  writeFileSync(path.join(here, "../generated/style.js"), `// Made by page/build.ts.\nexport const style = ${JSON.stringify(style)};\n`);
}
