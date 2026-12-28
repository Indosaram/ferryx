// Redaction, canary scanning, raw account-SQLite zero-plaintext inspection, and JSON verdict
// schema validation for the browser-vault-everywhere QA harness.
//
// Security invariant: ZERO secrets, cookies, page text, item titles, or raw URLs may ever appear
// in `result.json` or stdout/stderr logs. Every assertion observation passes through `redactValue`
// before recording, and the final verdict runs a full canary sweep across the serialized report.

import { createHash } from 'node:crypto';
import { copyFileSync, existsSync, mkdtempSync, readFileSync, rmSync, statSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { Database } from 'bun:sqlite';

export const VERDICT_SCHEMA = 'ferryx-browser-vault-everywhere-verdict/v1';

export const ALL_IS_IDS = Object.freeze([
  'IS-1',
  'IS-2',
  'IS-3',
  'IS-4',
  'IS-5',
  'IS-6',
  'IS-7',
  'IS-8',
  'IS-9',
  'IS-10',
  'IS-11',
  'IS-12',
  'IS-13',
  'IS-14',
  'IS-15',
]);

export const HAPPY_IS_IDS = Object.freeze([
  'IS-1',
  'IS-2',
  'IS-3',
  'IS-4',
  'IS-5',
  'IS-6',
  'IS-7',
  'IS-8',
  'IS-9',
  'IS-10',
  'IS-11',
  'IS-12',
  'IS-13',
  'IS-14',
]);

export const DEGRADED_IS_IDS = Object.freeze(['IS-15']);

export const IS15_SUBCHECKS = Object.freeze([
  'old-app-new-daemon',
  'new-app-old-daemon',
  'signed-out',
  'account-service-down',
  'two-different-accounts',
  'removing-machine-resumable-rotation',
]);

export const CHECK_STATUSES = Object.freeze(['PASS', 'FAIL', 'SKIPPED_NO_ENGINE']);

const SENSITIVE_KEY_PATTERN =
  /^(secret|secrets|token|tokens|password|passwords|cookie|cookies|set-cookie|authorization|credential|credentials|recoverysecret|recovery_secret|sessiontoken|session_token|localstorage|local_storage|pagetext|page_text|rawurl|raw_url|url|title|itemtitle|item_title|body|plaintext)$/i;

const INLINE_SECRET_PATTERNS = [
  // Ferryx recovery secrets
  /\bFXS1-[A-Z0-9-]{8,}\b/g,
  // Common bearer / JWT / cookie assignments
  /\bBearer\s+[A-Za-z0-9._~+/-]{8,}=*/gi,
  /\b(?:Set-Cookie|Cookie)\s*:\s*[^\r\n;]+/gi,
  /\bfx_(?:session|other_session|bound_session)=[^\s;,"']+/gi,
  // Raw http(s) URLs (redact host/path/query so raw URLs never leak in verdicts or logs)
  /\bhttps?:\/\/[^\s"'<>)\]}]+/gi,
];

/**
 * Generates every encoded form of a sensitive needle so raw, base64, base64url, hex, and
 * percent-encoded leaks are all detected.
 */
export function needleEncodings(value) {
  const str = String(value ?? '');
  if (!str) return [];
  const buf = Buffer.from(str, 'utf8');
  const pctUpper = encodeURIComponent(str);
  const pctLower = pctUpper.replace(/%[0-9A-F]{2}/g, (match) => match.toLowerCase());
  return [...new Set([
    str,
    buf.toString('base64'),
    buf.toString('base64url'),
    buf.toString('hex'),
    buf.toString('hex').toUpperCase(),
    pctUpper,
    pctLower,
  ])].filter(Boolean);
}

/** Counts occurrences of every sensitive needle (in any encoding) inside `text`. */
export function countSensitiveMatches(text, needles) {
  const haystack = String(text ?? '');
  if (!haystack || !Array.isArray(needles) || needles.length === 0) return 0;
  let total = 0;
  for (const needle of needles) {
    for (const form of needleEncodings(needle)) {
      let at = 0;
      for (;;) {
        const idx = haystack.indexOf(form, at);
        if (idx === -1) break;
        total += 1;
        at = idx + form.length;
      }
    }
  }
  return total;
}

/** Stable short SHA-256 fingerprint for referring to redacted test values without printing them. */
export function shortHash(value) {
  return createHash('sha256').update(String(value ?? '')).digest('hex').slice(0, 12);
}

/** Redacts sensitive inline patterns and explicit dynamic needles from a string. */
export function redactText(text, dynamicNeedles = []) {
  let out = String(text ?? '');
  for (const needle of dynamicNeedles) {
    for (const form of needleEncodings(needle)) {
      if (form && out.includes(form)) {
        out = out.split(form).join('[REDACTED]');
      }
    }
  }
  for (const pattern of INLINE_SECRET_PATTERNS) {
    out = out.replace(pattern, '[REDACTED]');
  }
  return out;
}

/** Recursively redacts sensitive keys, inline URLs/cookies/tokens, and dynamic canary needles. */
export function redactValue(value, dynamicNeedles = []) {
  if (value === null || value === undefined) return value;
  if (typeof value === 'string') return redactText(value, dynamicNeedles);
  if (typeof value === 'number' || typeof value === 'boolean') return value;
  if (Array.isArray(value)) return value.map((item) => redactValue(item, dynamicNeedles));
  if (typeof value === 'object') {
    const out = {};
    for (const [key, child] of Object.entries(value)) {
      if (SENSITIVE_KEY_PATTERN.test(key)) {
        out[key] = '[REDACTED]';
      } else {
        out[key] = redactValue(child, dynamicNeedles);
      }
    }
    return out;
  }
  return '[REDACTED]';
}

/**
 * Inspects `<accountDataDir>/account-store.sqlite3` (and its WAL/SHM sidecars if present) using
 * `bun:sqlite` in read-only mode AND a raw-byte latin1 scan.
 *
 * Returns strictly non-sensitive counts and boolean indicators (NEVER returning the searched
 * plaintext values or raw database rows).
 */
export function auditAccountSqliteZeroPlaintext(dbPath, forbiddenNeedles) {
  if (!existsSync(dbPath)) {
    return {
      ok: false,
      dbExists: false,
      syncRecordCount: 0,
      collections: [],
      matchedNeedlesCount: 0,
      sqlMatchCount: 0,
      rawFileMatchCount: 0,
      error: 'account SQLite store not found',
    };
  }

  const needles = [...new Set((forbiddenNeedles ?? []).filter((n) => typeof n === 'string' && n.length > 0))];
  let syncRecordCount = 0;
  const collections = new Set();
  let sqlMatchCount = 0;

  // Copy the SQLite file (plus any -wal/-shm sidecars) into a private temp snapshot before
  // opening so live WAL locks on macOS/Linux/Windows never trigger SQLITE_CANTOPEN in readonly mode.
  const snapshotDir = mkdtempSync(path.join(tmpdir(), 'bve-sqlite-audit-'));
  const snapshotDbPath = path.join(snapshotDir, 'account-store.sqlite3');
  try {
    copyFileSync(dbPath, snapshotDbPath);
    for (const suffix of ['-wal', '-shm']) {
      if (existsSync(`${dbPath}${suffix}`)) {
        try {
          copyFileSync(`${dbPath}${suffix}`, `${snapshotDbPath}${suffix}`);
        } catch (err) {
          // SQLite may checkpoint and unlink -wal/-shm between existsSync and copyFileSync.
          if (err?.code !== 'ENOENT') throw err;
        }
      }
    }
    const db = new Database(snapshotDbPath, { readwrite: true });
    try {
      const tables = db
        .query("SELECT name FROM sqlite_master WHERE type = 'table'")
        .all()
        .map((row) => String(row.name));

      if (tables.includes('sync_records')) {
        const rows = db
          .query('SELECT collection, record_id, version, seq, ciphertext FROM sync_records')
          .all();
        syncRecordCount = rows.length;
        for (const row of rows) {
          collections.add(String(row.collection));
          const idText = String(row.record_id ?? '');
          const cipherBuf =
            row.ciphertext instanceof Uint8Array
              ? Buffer.from(row.ciphertext)
              : Buffer.from(String(row.ciphertext ?? ''), 'latin1');
          const cipherLatin1 = cipherBuf.toString('latin1');
          const cipherUtf8 = cipherBuf.toString('utf8');
          sqlMatchCount += countSensitiveMatches(idText, needles);
          sqlMatchCount += countSensitiveMatches(cipherLatin1, needles);
          sqlMatchCount += countSensitiveMatches(cipherUtf8, needles);
        }
      }

      // Also scan every other table in the account DB so no metadata table accidentally stores
      // tab titles, URLs, vault item IDs, item titles, or secrets.
      for (const table of tables) {
        if (table === 'sync_records' || !/^[A-Za-z0-9_]+$/.test(table)) continue;
        const rows = db.query(`SELECT * FROM "${table}"`).all();
        for (const row of rows) {
          for (const cell of Object.values(row)) {
            if (cell === null || cell === undefined) continue;
            const cellText =
              cell instanceof Uint8Array
                ? Buffer.from(cell).toString('latin1')
                : String(cell);
            sqlMatchCount += countSensitiveMatches(cellText, needles);
          }
        }
      }
    } finally {
      db.close();
    }
  } finally {
    rmSync(snapshotDir, { recursive: true, force: true });
  }

  // Raw byte scan of the SQLite database file + any WAL/SHM files.
  let rawFileMatchCount = 0;
  for (const candidate of [dbPath, `${dbPath}-wal`, `${dbPath}-shm`]) {
    if (!existsSync(candidate)) continue;
    try {
      const info = statSync(candidate);
      if (!info.isFile()) continue;
      const rawLatin1 = readFileSync(candidate).toString('latin1');
      rawFileMatchCount += countSensitiveMatches(rawLatin1, needles);
    } catch {
      // File may have been checkpointed away concurrently.
    }
  }

  const totalMatches = sqlMatchCount + rawFileMatchCount;
  return {
    ok: totalMatches === 0,
    dbExists: true,
    syncRecordCount,
    collections: [...collections].sort(),
    needlesCheckedCount: needles.length,
    sqlMatchCount,
    rawFileMatchCount,
    plaintextLeakDetected: totalMatches > 0,
  };
}

/**
 * Builds a single normalized IS check result entry with all sensitive fields redacted.
 */
export function buildCheckResult({
  id,
  title,
  status,
  durationMs,
  assertions = [],
  subchecks = null,
  screenshots = [],
  failureReason = null,
  metrics = {},
  dynamicNeedles = [],
}) {
  const normalizedStatus = CHECK_STATUSES.includes(status) ? status : 'FAIL';
  const cleanAssertions = assertions.map((entry) => ({
    id: String(entry.id),
    ok: entry.ok === true,
    observed: redactText(entry.observed ?? '', dynamicNeedles),
  }));
  const cleanSubchecks = subchecks
    ? Object.fromEntries(
      Object.entries(subchecks).map(([key, sub]) => [
        key,
        {
          status: CHECK_STATUSES.includes(sub.status) ? sub.status : 'FAIL',
          durationMs: Number.isFinite(sub.durationMs) ? Math.max(0, Math.round(sub.durationMs)) : 0,
          failureReason: sub.failureReason ? redactText(sub.failureReason, dynamicNeedles) : null,
          assertions: (sub.assertions ?? []).map((a) => ({
            id: String(a.id),
            ok: a.ok === true,
            observed: redactText(a.observed ?? '', dynamicNeedles),
          })),
        },
      ]),
    )
    : undefined;

  const entry = {
    id,
    title: String(title ?? id),
    status: normalizedStatus,
    durationMs: Number.isFinite(durationMs) ? Math.max(0, Math.round(durationMs)) : 0,
    failureReason: failureReason ? redactText(failureReason, dynamicNeedles) : null,
    assertions: cleanAssertions,
    metrics: redactValue(metrics, dynamicNeedles),
    screenshots: screenshots.map((file) => String(file)),
  };
  if (cleanSubchecks) {
    entry.subchecks = cleanSubchecks;
  }
  return entry;
}

/**
 * Assembles the final structured verdict report and validates zero canary leakage.
 *
 * Overall status is `PASS` iff:
 * - at least one check ran,
 * - EVERY selected IS row has `status === 'PASS'`,
 * - if `IS-15` is selected, EVERY subcheck in `IS15_SUBCHECKS` has `status === 'PASS'`,
 * - `leakScan.leakCount === 0` across the entire serialized JSON verdict.
 */
export function buildVerdictReport({
  runId,
  startedAt,
  finishedAt = new Date().toISOString(),
  durationMs,
  selectedScenarios,
  engineMode,
  host,
  binaries,
  checks,
  dynamicNeedles = [],
}) {
  const checksById = {};
  for (const check of checks) {
    checksById[check.id] = check;
  }

  const counts = {
    total: checks.length,
    pass: checks.filter((c) => c.status === 'PASS').length,
    fail: checks.filter((c) => c.status === 'FAIL').length,
    skippedNoEngine: checks.filter((c) => c.status === 'SKIPPED_NO_ENGINE').length,
  };

  let allPassed = checks.length > 0 && checks.every((c) => c.status === 'PASS');
  if (checksById['IS-15']) {
    const subs = checksById['IS-15'].subchecks ?? {};
    for (const subId of IS15_SUBCHECKS) {
      if (subs[subId]?.status !== 'PASS') {
        allPassed = false;
      }
    }
  }

  const report = {
    schema: VERDICT_SCHEMA,
    runId,
    startedAt,
    finishedAt,
    durationMs: Number.isFinite(durationMs) ? Math.max(0, Math.round(durationMs)) : 0,
    overall: allPassed ? 'PASS' : 'FAIL',
    selectedScenarios: [...selectedScenarios],
    engineMode,
    host: redactValue(host, dynamicNeedles),
    binaries: redactValue(binaries, dynamicNeedles),
    summary: counts,
    checks: checksById,
    leakScan: {
      needlesCheckedCount: dynamicNeedles.length,
      leakCount: 0,
      clean: true,
    },
  };

  // Final leakage gate: scan the serialized JSON report for any dynamic needle OR raw secret pattern.
  const serialized = JSON.stringify(report);
  const needleLeaks = countSensitiveMatches(serialized, dynamicNeedles);
  let patternLeaks = 0;
  for (const pattern of INLINE_SECRET_PATTERNS) {
    pattern.lastIndex = 0;
    const matches = serialized.match(pattern);
    if (matches) patternLeaks += matches.length;
  }
  const totalLeaks = needleLeaks + patternLeaks;
  report.leakScan = {
    needlesCheckedCount: dynamicNeedles.length,
    needleLeaks,
    patternLeaks,
    leakCount: totalLeaks,
    clean: totalLeaks === 0,
  };
  if (totalLeaks > 0) {
    report.overall = 'FAIL';
  }
  return report;
}

/** Pure validator verifying a verdict report satisfies the schema contract. */
export function validateVerdictReport(report) {
  const errors = [];
  if (!report || typeof report !== 'object') return ['report must be an object'];
  if (report.schema !== VERDICT_SCHEMA) errors.push(`unexpected schema ${report.schema}`);
  if (!['PASS', 'FAIL'].includes(report.overall)) errors.push(`invalid overall ${report.overall}`);
  if (!report.checks || typeof report.checks !== 'object') errors.push('missing checks map');
  if (!report.leakScan || typeof report.leakScan.leakCount !== 'number') {
    errors.push('missing leakScan');
  }
  if (report.overall === 'PASS') {
    if (report.leakScan?.leakCount !== 0) errors.push('PASS report cannot have leakCount > 0');
    const entries = Object.values(report.checks ?? {});
    if (entries.length === 0) errors.push('PASS report must include at least one check');
    for (const check of entries) {
      if (check.status !== 'PASS') errors.push(`PASS report contains ${check.id}=${check.status}`);
      if (!Array.isArray(check.assertions) || check.assertions.length === 0) {
        errors.push(`PASS check ${check.id} has no assertions`);
      }
      if (check.assertions.some((a) => a.ok !== true)) {
        errors.push(`PASS check ${check.id} has a failing assertion`);
      }
    }
    if (report.checks?.['IS-15']) {
      for (const subId of IS15_SUBCHECKS) {
        if (report.checks['IS-15'].subchecks?.[subId]?.status !== 'PASS') {
          errors.push(`PASS IS-15 missing PASS subcheck ${subId}`);
        }
      }
    }
  }
  return errors;
}
