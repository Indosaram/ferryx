// Turns the viewer pages into the strings the app carries. `bun install` runs it, so a checkout never
// holds a page that is older than its source: bun src/features/files/page/build.ts
import { readdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";

const here = import.meta.dir;
const app = path.resolve(here, "../../../..");

/**
 * The character maps of the PDF standard for Korean, which a file may name without carrying them.
 * Those for Japanese and Chinese would take 45 kB and more of the app's size budget for files that
 * name a map instead of carrying their font. Of the two Unicode spellings only UTF-16 comes along.
 */
const MAPS = /^(Adobe-Korea1-UCS2|UniKS-UTF16-[HV]|KSC(-EUC|ms-UHC|ms-UHC-HW)-[HV]|KSCpc-EUC-H)\.bcmap$/;
/** For scans in black and white. JPEG 2000 would take another 70 kB of the budget. */
const DECODERS = ["jbig2.wasm"];

const root = path.join(app, "node_modules/pdfjs-dist");

/** Compressed on its own: text of base64 over raw bytes would hide from the compression around it what repeats. */
const packed = (bytes: Buffer<ArrayBuffer>) => Buffer.from(Bun.gzipSync(bytes, { library: "libdeflate", level: 12 })).toString("base64");

function pdfFiles(): string {
  const files = [
    ...readdirSync(path.join(root, "cmaps")).filter((name) => MAPS.test(name)).map((name) => path.join("cmaps", name)),
    ...DECODERS.map((name) => path.join("wasm", name)),
  ];
  return JSON.stringify(Object.fromEntries(files.map((file) => [path.basename(file), packed(readFileSync(path.join(root, file)))])));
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
    // pdf.js asks for its own address, which a script in a page does not have.
    define: { "process.env.NODE_ENV": '"production"', "import.meta.url": '""' },
    plugins: [fromThisApp],
  });
  const script = await result.outputs[0]?.text();
  if (!result.success || !script) throw new AggregateError(result.logs, `the ${entry} page did not build`);
  // Parses it as the page will; a page whose script does not parse stays blank.
  new Function(script);
  return { script, packed: packed(Buffer.from(script)) };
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
