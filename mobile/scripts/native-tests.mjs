// Compiles and runs the Swift or Kotlin template tests listed in mobile/native-test-files.txt,
// each together with the sources it tests: `bun mobile/scripts/native-tests.mjs swift|kotlin`.
import { execFileSync } from "node:child_process";
import { existsSync, mkdtempSync, readdirSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const EXTENSIONS = { swift: ".swift", kotlin: ".kt" };
const TEMPLATE_ROOTS = ["mobile/ios-templates", "mobile/android-templates"];

export function parseNativeTestList(text) {
  return text.split("\n").map(line => line.replace(/#.*$/, "").trim()).filter(Boolean).map(line => {
    const words = line.split(/\s+/);
    const split = words.indexOf("--");
    const [test, ...sources] = split < 0 ? words : words.slice(0, split);
    return { test, sources, args: split < 0 ? [] : words.slice(split + 1) };
  });
}

/** Repo-relative Swift and Kotlin files in a `tests` directory of the native templates. */
export function discoverNativeTests(repoRoot) {
  return TEMPLATE_ROOTS.flatMap(root => readdirSync(path.join(repoRoot, root), { recursive: true })
    .map(file => `${root}/${file.replaceAll("\\", "/")}`)
    .filter(file => /\/tests\/.*\.(swift|kt)$/.test(file))).sort();
}

export function checkListing(entries, discovered, exists) {
  const errors = [];
  for (const { test, sources } of entries) {
    if (!Object.values(EXTENSIONS).includes(path.extname(test))) errors.push(`not a Swift or Kotlin test: ${test}`);
    if (sources.length === 0) errors.push(`${test} lists no source under test`);
  }
  for (const file of entries.flatMap(entry => [...entry.sources, entry.test])) {
    if (!exists(file)) errors.push(`missing file: ${file}`);
  }
  const listed = new Set(entries.map(entry => entry.test));
  for (const file of discovered) {
    if (!listed.has(file)) errors.push(`native test not listed: ${file}`);
  }
  return errors;
}

export function compileCommands({ test, sources, args }, outDir) {
  const binary = path.join(outDir, path.basename(test, path.extname(test)));
  return path.extname(test) === ".swift"
    ? [["swiftc", ...sources, test, "-o", binary], [binary, ...args]]
    : [["kotlinc", ...sources, test, "-include-runtime", "-d", `${binary}.jar`], ["java", "-jar", `${binary}.jar`, ...args]];
}

function main(language) {
  const extension = EXTENSIONS[language];
  if (!extension) throw new Error("usage: native-tests.mjs swift|kotlin");
  const repo = fileURLToPath(new URL("../..", import.meta.url));
  const entries = parseNativeTestList(readFileSync(path.join(repo, "mobile/native-test-files.txt"), "utf8"));
  const errors = checkListing(entries, discoverNativeTests(repo), file => existsSync(path.join(repo, file)));
  if (errors.length > 0) throw new Error(errors.join("\n"));
  const selected = entries.filter(entry => path.extname(entry.test) === extension);
  if (selected.length === 0) throw new Error(`no ${language} test is listed`);
  const outDir = mkdtempSync(path.join(tmpdir(), "ferryx-native-tests-"));
  try {
    for (const entry of selected) {
      console.log(`== ${entry.test} ==`);
      // A compile or test failure throws, so the run cannot finish with a listed test unrun.
      for (const [program, ...args] of compileCommands(entry, outDir)) {
        execFileSync(program, args, { cwd: repo, stdio: "inherit" });
      }
    }
  } finally {
    rmSync(outDir, { recursive: true, force: true });
  }
  console.log(`ran ${selected.length} ${language} native tests`);
}

if (process.argv[1] === fileURLToPath(import.meta.url)) main(process.argv[2]);
