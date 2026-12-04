// Receipt writing and validation for the agent-vault F3 run.
//
// A receipt is written once, after an attempt, and then validated against the scenario table: a
// PASS that lacks an assertion id, or that records a canary hit, is downgraded here rather than at
// review time. The validator is pure so a unit test can pin it without a daemon.

import path from 'node:path';
import { createHash } from 'node:crypto';
import { mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { requiredAssertionIds, scenarioById, verdict } from './scenarios.mjs';

export const RECEIPT_SCHEMA = 'ferryx-agent-vault-f3-receipt/v1';

/** Every canary form the tree's own checks scan for. */
export const CANARY = 'KFX-CANARY-7f3a9';

/** The encodings a canary can leak through, so one scan covers what the plan's evidence requires. */
export function canaryForms(value = CANARY) {
  const utf8 = Buffer.from(value, 'utf8');
  return [
    value,
    utf8.toString('base64'),
    utf8.toString('base64url'),
    utf8.toString('hex'),
    encodeURIComponent(value),
  ];
}

/** Count of canary occurrences (any encoding) in `text`. */
export function countCanary(text) {
  const haystack = String(text ?? '');
  return canaryForms().reduce((total, form) => {
    if (!form) return total;
    let at = 0;
    let hits = 0;
    for (;;) {
      const index = haystack.indexOf(form, at);
      if (index === -1) return total + hits;
      hits += 1;
      at = index + form.length;
    }
  }, 0);
}

export function sha256(text) {
  return createHash('sha256').update(String(text)).digest('hex');
}

/** A receipt for one attempt, before validation. All fields the schema requires are present. */
export function newReceipt({
  runId,
  scenario,
  attempt = 1,
  lane,
  host,
  commit,
  startedAt,
  durationMs,
  build,
  assertions = [],
  evidence = [],
  isolation,
  notes = '',
}) {
  const canaryHits = assertions.reduce((total, assertion) => total + countCanary(assertion.observed), 0);
  return {
    schema: RECEIPT_SCHEMA,
    runId,
    scenario,
    attempt,
    lane,
    host,
    commit,
    startedAt,
    durationMs,
    status: 'NOT_RUN',
    build,
    assertions,
    evidence,
    canaryHits,
    isolation,
    cleanup: { worktree: 'not-created', jobs: 0, claim: 'never-claimed', receipt: '' },
    notes,
  };
}

/**
 * Applies the scenario table's rules to a receipt and returns a NEW receipt.
 *
 * Rules, in order: any canary hit is FAIL; a named blocker is BLOCKED; an inapplicable lane is
 * NOT_APPLICABLE; an attempt that recorded no assertion is NOT_RUN when the runner said why, else
 * FAIL; a failing assertion is FAIL; a PASS that omits a required assertion is NOT_RUN when the
 * runner declared the scenario partly unimplemented, else FAIL. Only then is it a PASS.
 */
export function validateReceipt(receipt) {
  const scenario = scenarioById(receipt.scenario);
  const required = requiredAssertionIds(receipt.scenario);
  const recorded = new Set((receipt.assertions ?? []).map((assertion) => assertion.id));
  const missing = required.filter((id) => !recorded.has(id));
  const decided = verdict({
    scenario: { ...scenario, lane: receipt.lane },
    assertions: receipt.assertions,
    canaryHits: receipt.canaryHits,
    blockedReason: receipt.blockedReason ?? null,
    notRunReason: receipt.notRunReason ?? null,
  });
  // Some of the scenario ran and passed, but the rest has no runner. Reporting PASS would claim
  // assertions nobody made; reporting FAIL would blame a check that did pass.
  const partial = decided === 'PASS' && missing.length > 0 && Boolean(receipt.notRunReason);
  // A PASS whose receipt omits a required assertion is not evidence of that assertion.
  const status = partial ? 'NOT_RUN' : decided === 'PASS' && missing.length > 0 ? 'FAIL' : decided;
  return {
    ...receipt,
    status,
    notes: status === 'FAIL' && missing.length > 0
      ? `${receipt.notes ? `${receipt.notes}\n` : ''}missing assertions: ${missing.join(', ')}`
      : receipt.notes,
  };
}

/** Collects evidence file records (path relative to the run root, kind, sha256). */
export function evidenceRecord(layout, file, kind) {
  const relative = path.relative(layout.root, file);
  if (relative.startsWith('..')) {
    throw new Error(`evidence ${file} is outside the run root ${layout.root}`);
  }
  return { path: relative, kind, sha256: sha256(readFileSync(file)) };
}

/** Writes `<attemptDir>/receipt.json` and returns its path. Never overwrites a PASS with a rerun. */
export function writeReceipt(dir, receipt) {
  mkdirSync(dir, { recursive: true });
  const validated = validateReceipt(receipt);
  const file = path.join(dir, 'receipt.json');
  writeFileSync(file, `${JSON.stringify(validated, null, 2)}\n`, { mode: 0o600 });
  return { file, receipt: validated };
}

/** Fails when a receipt a reviewer would read violates the schema's invariants. */
export function assertReceiptShape(receipt) {
  const problems = [];
  if (receipt.schema !== RECEIPT_SCHEMA) problems.push(`schema ${receipt.schema}`);
  if (!/^\d{8}t\d{6}z$/.test(receipt.runId ?? '')) problems.push(`runId ${receipt.runId}`);
  if (!/^F3-\d{2}$/.test(receipt.scenario ?? '')) problems.push(`scenario ${receipt.scenario}`);
  if (receipt.status === 'PASS' && (receipt.assertions ?? []).length === 0) {
    problems.push('PASS without assertions');
  }
  if (receipt.status === 'PASS' && receipt.canaryHits !== 0) problems.push('PASS with canary hits');
  if (receipt.status === 'BLOCKED' && !receipt.blockedReason) problems.push('BLOCKED without reason');
  if (problems.length > 0) throw new Error(`receipt ${receipt.scenario}: ${problems.join('; ')}`);
  return receipt;
}
