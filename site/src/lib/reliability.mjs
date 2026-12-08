// Build-time loader for the reliability page (src/content/docs/docs/reliability.mdx). The data dir
// is filled at release time by `bun scripts/release-local.mjs reliability-data` (or `publish`), see
// scripts/lib/release-reliability.mjs. A missing or malformed manifest fails the build with a
// RELIABILITY_DATA_* message instead of rendering an empty page.
import { existsSync, readFileSync } from 'node:fs';
import path from 'node:path';

export const RELIABILITY_SITE_SCHEMA = 'ferryx-reliability-site/v1';
/** Overrides the data dir, e.g. to build the page from fixture data. */
export const RELIABILITY_DATA_ENV = 'FERRYX_RELIABILITY_DATA_DIR';
export const RELIABILITY_VIRTUAL_ID = 'virtual:ferryx-reliability';

export class ReliabilityDataError extends Error {
  constructor(code, message) {
    super(`${code}: ${message}`);
    this.name = 'ReliabilityDataError';
    this.code = code;
  }
}

const DATE_KINDS = ['measured', 'published'];
const nonEmpty = (v) => typeof v === 'string' && v.length > 0;
const isDate = (v) => nonEmpty(v) && !Number.isNaN(Date.parse(v));

function readJson(dir, file) {
  const p = path.join(dir, file);
  if (!existsSync(p)) throw new ReliabilityDataError('RELIABILITY_DATA_MISSING', `${p} does not exist (named by release.json)`);
  try {
    return JSON.parse(readFileSync(p, 'utf8'));
  } catch (error) {
    throw new ReliabilityDataError('RELIABILITY_DATA_INVALID', `${p} is not JSON (${error.message})`);
  }
}

function entry(manifest, key) {
  const e = manifest[key];
  if (e === null) return null;
  if (typeof e !== 'object' || !nonEmpty(e.file) || !nonEmpty(e.version) || !nonEmpty(e.commit) || !isDate(e.date)) {
    throw new ReliabilityDataError('RELIABILITY_DATA_INVALID', `release.json ${key} must be null or { file, version, commit, date }`);
  }
  // dateKind says whether `date` is when the result was measured or only when it was published.
  if (e.dateKind !== undefined && !DATE_KINDS.includes(e.dateKind)) {
    throw new ReliabilityDataError('RELIABILITY_DATA_INVALID', `release.json ${key}.dateKind must be one of ${DATE_KINDS.join(', ')}`);
  }
  if (e.tag !== undefined && e.tag !== null && !nonEmpty(e.tag)) {
    throw new ReliabilityDataError('RELIABILITY_DATA_INVALID', `release.json ${key}.tag must be null or a tag name`);
  }
  return e;
}

/** Reads and checks the data dir; every result carries a version and a date or the build fails. */
export function loadReliabilityData(dir) {
  const manifestPath = path.join(dir, 'release.json');
  if (!existsSync(manifestPath)) {
    throw new ReliabilityDataError(
      'RELIABILITY_DATA_MISSING',
      `${manifestPath} does not exist. Run \`bun scripts/release-local.mjs reliability-data --run <release run dir>\`, or set ${RELIABILITY_DATA_ENV} to a fixture dir.`,
    );
  }
  const manifest = readJson(dir, 'release.json');
  if (manifest.schema !== RELIABILITY_SITE_SCHEMA) {
    throw new ReliabilityDataError('RELIABILITY_DATA_INVALID', `release.json schema must be ${RELIABILITY_SITE_SCHEMA}`);
  }
  const r = manifest.release;
  if (!r || !nonEmpty(r.version) || !nonEmpty(r.tag) || !nonEmpty(r.commit) || !isDate(r.date)) {
    throw new ReliabilityDataError('RELIABILITY_DATA_INVALID', 'release.json release needs version, tag, commit and an ISO date');
  }
  const out = { release: r, survival: null, footprint: null, throughput: null };

  const s = entry(manifest, 'survival');
  if (s) {
    const data = readJson(dir, s.file);
    if (!Array.isArray(data.scenarios) || typeof data.rows !== 'object' || typeof data.platforms !== 'object') {
      throw new ReliabilityDataError('RELIABILITY_DATA_INVALID', `${s.file} needs scenarios, rows and platforms`);
    }
    out.survival = { ...s, data };
  }
  const f = entry(manifest, 'footprint');
  if (f) {
    const data = readJson(dir, f.file);
    if (!Array.isArray(data.samples) || !data.samples.length || !nonEmpty(data.platform)) {
      throw new ReliabilityDataError('RELIABILITY_DATA_INVALID', `${f.file} needs platform and a non-empty samples array`);
    }
    out.footprint = { ...f, data };
  }
  const t = entry(manifest, 'throughput');
  if (t) {
    const data = readJson(dir, t.file);
    if (!data.pty || !Array.isArray(data.cli) || !data.executables?.daemon?.label || data.version !== t.version || data.date !== t.date) {
      throw new ReliabilityDataError('RELIABILITY_DATA_INVALID', `${t.file} needs pty, cli, executables labels, and the version and date release.json names`);
    }
    out.throughput = { ...t, data };
  }
  return out;
}

/** Vite plugin serving the loaded data as `virtual:ferryx-reliability`; loads at build start. */
export function reliabilityDataPlugin(defaultDir) {
  const resolved = `\0${RELIABILITY_VIRTUAL_ID}`;
  return {
    name: 'ferryx-reliability-data',
    resolveId(id) {
      return id === RELIABILITY_VIRTUAL_ID ? resolved : null;
    },
    load(id) {
      if (id !== resolved) return null;
      const dir = process.env[RELIABILITY_DATA_ENV] ? path.resolve(process.env[RELIABILITY_DATA_ENV]) : defaultDir;
      return `export default ${JSON.stringify(loadReliabilityData(dir))};`;
    },
  };
}

// ---- formatting shared by the page ----

export function mib(bytes) {
  return Number.isFinite(bytes) && bytes >= 0 ? `${(bytes / (1024 * 1024)).toFixed(1)} MiB` : '-';
}

export function fixed(v, digits = 1) {
  return Number.isFinite(v) ? v.toFixed(digits) : '-';
}

/** "measured 2026-12-08" or "published 2026-12-03": an entry without dateKind was measured. */
export function dateStamp(entry) {
  return `${entry.dateKind === 'published' ? 'published' : 'measured'} ${day(entry.date)}`;
}

/** "2026-12-08" from an ISO timestamp. */
export function day(iso) {
  return String(iso).slice(0, 10);
}

export function shortCommit(commit) {
  return /^[0-9a-f]{7,40}$/.test(commit) ? commit.slice(0, 12) : commit;
}

export function survivalCell(cell) {
  if (cell === null || cell === undefined) return 'n/a';
  const s = cell.sessions;
  return s && Number.isInteger(s.before) && Number.isInteger(s.kept) ? `${cell.status} (${s.kept}/${s.before})` : cell.status;
}
