// Writes the QA presence script the `vault-scripted-presence` build reads.
//
// The script is the only way a positive-path approval is granted without a human. It lives inside
// the run root, is 0600, names the run id, and is consumed one outcome per owner operation, so a
// scenario that needs three approvals says so here instead of reusing one.
//
// Nothing here launches a process; it writes and reads a JSON file.

import { mkdirSync, writeFileSync, readFileSync } from 'node:fs';
import path from 'node:path';
import { PRESENCE_SCRIPT_FILE } from './isolation.mjs';

/** The marker `vault/qa_presence.rs` requires; a mismatch is refused by the broker. */
export const FORMAT = 'ferryx-vault-qa-presence/v1';

/** Every outcome the Rust side understands. Anything else must fail there, not be silently mapped. */
export const OUTCOMES = Object.freeze(['approve', 'deny', 'timeout', 'unavailable']);

export function assertOutcome(value) {
  if (!OUTCOMES.includes(value)) {
    throw new Error(`unknown presence outcome ${JSON.stringify(value)}; expected ${OUTCOMES.join('|')}`);
  }
  return value;
}

/**
 * Writes `<run root>/qa-presence.json` with `outcomes` in order.
 *
 * Fails when the path would land inside the vault home: a script the broker reads and the broker's
 * own data in one directory is one accidental `rm -rf` away from a run that cannot be reproduced.
 */
export function writePresenceScript({ layout, runId, outcomes }) {
  const file = path.join(layout.root, PRESENCE_SCRIPT_FILE);
  const vaultHome = path.resolve(layout.vaultHome);
  if (path.resolve(file).startsWith(`${vaultHome}${path.sep}`)) {
    throw new Error(`presence script ${file} would live inside the vault home ${vaultHome}`);
  }
  if (!/^\d{8}t\d{6}z$/.test(runId)) throw new Error(`bad run id ${runId}`);
  for (const outcome of outcomes) assertOutcome(outcome);
  mkdirSync(path.dirname(file), { recursive: true });
  const body = { format: FORMAT, runId, outcomes };
  writeFileSync(file, `${JSON.stringify(body, null, 2)}\n`, { mode: 0o600 });
  return file;
}

/** Reads back the remaining outcomes, so a receipt can say what the script had left. */
export function readPresenceScript(file) {
  const parsed = JSON.parse(readFileSync(file, 'utf8'));
  if (parsed.format !== FORMAT) throw new Error(`presence script format ${parsed.format} != ${FORMAT}`);
  return { runId: parsed.runId, outcomes: parsed.outcomes ?? [] };
}

/** Appends outcomes (an operator adding steps mid-run); existing ones keep their order. */
export function appendPresenceOutcomes({ layout, runId, outcomes }) {
  const file = path.join(layout.root, PRESENCE_SCRIPT_FILE);
  const current = readPresenceScript(file);
  if (current.runId !== runId) throw new Error(`presence script belongs to run ${current.runId}`);
  return writePresenceScript({ layout, runId, outcomes: [...current.outcomes, ...outcomes] });
}
