// One rule for every test harness: nothing the machine sets for its own Ferryx reaches a test.
import { readFileSync } from "node:fs";

const inputs = readFileSync(new URL("./test-inputs.txt", import.meta.url), "utf8")
  .split("\n").map((line) => line.trim()).filter((line) => line && !line.startsWith("#"));

const isInput = (name) => inputs.some((input) =>
  input.endsWith("*") ? name.startsWith(input.slice(0, -1)) : name === input);

/** A copy of `env` without the FERRYX_* variables that are not documented test inputs. */
export function testEnv(env = process.env) {
  return Object.fromEntries(Object.entries(env)
    .filter(([name]) => !name.toUpperCase().startsWith("FERRYX_") || isInput(name.toUpperCase())));
}
