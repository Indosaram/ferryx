// Shared runner for the spec mutation checks: each mutant breaks one rule of a model, and
// `run-tlc --spec` must reject it with the named property that guards that rule. A mutant that
// survives, or is caught by a different name, fails the check.

import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..", "..");

const readSpec = (name) => readFileSync(join(REPO_ROOT, "specs", name), "utf8");

function runTlcSpec(tlaPath) {
  const proc = Bun.spawnSync(["bun", join(REPO_ROOT, "scripts", "run-tlc.mjs"), "--spec", tlaPath], {
    cwd: REPO_ROOT,
    stdout: "pipe",
    stderr: "pipe",
  });
  return { exitCode: proc.exitCode, output: `${proc.stdout.toString()}\n${proc.stderr.toString()}` };
}

/**
 * `mutants` maps a name to [property, text to replace, replacement, options]. With
 * `alone`, the model checks only that property, so a temporal one is identified too.
 * `module` names the module whose constants and cfg the mutant runs under.
 * `equivalent` names the operator the mutant changes, for a mutant claimed to change nothing:
 * TLC must find the mutated and the original operator equal in every reachable state. The
 * operator must be read by properties only, so the mutant reaches the same states.
 */
export function checkMutants(source, mutants) {
  const spec = readSpec(`${source}.tla`);
  const failures = [];
  for (const [name, [property, from, to, { alone, module = source, also = [], equivalent } = {}]] of Object.entries(mutants)) {
    let mutated = spec;
    let missing = null;
    for (const [before, after] of [[from, to], ...also]) {
      const count = mutated.split(before).length - 1;
      if (count !== 1) missing = `the mutated text occurs ${count} times in ${source}.tla`;
      mutated = mutated.replace(before, () => after);
    }
    if (missing) {
      failures.push(`${name}: ${missing}`);
      continue;
    }
    let cfg = readSpec(`${module}.cfg`);
    if (alone) {
      const line = cfg.split("\n").find((row) => new RegExp(`^(INVARIANT|PROPERTY) ${property}$`).test(row));
      if (!line) {
        failures.push(`${name}: ${module}.cfg does not check ${property}`);
        continue;
      }
      cfg = `${cfg.split("\n").filter((row) => !/^(INVARIANT|PROPERTY) /.test(row)).join("\n")}\n${line}\n`;
    }
    if (equivalent) {
      const rule = spec.match(new RegExp(`^${equivalent}\\(([^)]*)\\) ==\\n(?:[ \\t]+.*\\n)+`, "m"));
      const call = mutated.match(new RegExp(`^(\\w+) == ${equivalent}\\((.*)\\)$`, "m"));
      if (!rule || !call) {
        failures.push(`${name}: cannot find ${equivalent} and its use`);
        continue;
      }
      mutated = mutated.replace(/^====.*$/m, () => [
        rule[0].replace(equivalent, `${equivalent}Rule`),
        `MutantAgrees == ${equivalent}(${call[2]}) = ${equivalent}Rule(${call[2]})`,
        "====",
      ].join("\n"));
      cfg = `${cfg.split("\n").filter((row) => !/^(INVARIANT|PROPERTY) /.test(row)).join("\n")}\nINVARIANT MutantAgrees\n`;
    }
    const dir = mkdtempSync(join(tmpdir(), `spec-mutant-${name}-`));
    try {
      writeFileSync(join(dir, `${source}.tla`), mutated);
      if (module !== source) writeFileSync(join(dir, `${module}.tla`), readSpec(`${module}.tla`));
      writeFileSync(join(dir, `${module}.cfg`), cfg);
      const { exitCode, output } = runTlcSpec(join(dir, `${module}.tla`));
      const named = output.match(/(?:Invariant|property) (\w+) is violated/)?.[1] ?? null;
      // A temporal violation is not named; with one property checked it can only be that one.
      const violated = named ?? (alone && exitCode === 13 ? property : null);
      const ok = equivalent ? exitCode === 0 : (exitCode === 12 || exitCode === 13) && violated === property;
      const verdict = equivalent ? (ok ? "equivalent" : "NOT EQUIVALENT") : ok ? "caught" : "NOT CAUGHT";
      console.log(`${name}: expected ${property ?? "no difference"}, TLC exit ${exitCode}, violated ${violated ?? "none"} -> ${verdict}`);
      if (!ok) failures.push(name);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  }

  if (failures.length > 0) {
    console.error(`${source} mutants without their expected verdict: ${failures.join(", ")}`);
    process.exit(1);
  }
  console.log(`All ${Object.keys(mutants).length} ${source} mutants have their expected verdict.`);
}
