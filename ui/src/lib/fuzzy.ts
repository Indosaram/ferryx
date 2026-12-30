/**
 * Zero-dependency fuzzy matcher for the command palette.
 *
 * A query matches when its non-whitespace characters appear in order in the target
 * (case-insensitive). The best alignment is chosen by dynamic programming so a match that
 * lands on word starts, camelCase humps and consecutive runs beats a scattered one.
 */

/** Half-open `[start, end)` span of matched characters in the target string. */
export type FuzzyRange = [number, number];
export type FuzzyMatch = { score: number; ranges: FuzzyRange[] };
export type FuzzyResult<T> = FuzzyMatch & { item: T; index: number };

export type CompiledFuzzyQuery = {
  /** Lowercased query with whitespace removed. */
  readonly normalized: string;
  /** True when every code unit in `normalized` is ASCII (< 128). */
  readonly isAscii: boolean;
  /** Code units of `normalized` for zero-alloc inner loops. */
  readonly codes: Uint16Array;
};

const SCORE_MATCH = 1;
const BONUS_PREFIX = 8;
const BONUS_BOUNDARY = 6;
const BONUS_CAMEL = 5;
const BONUS_CONSECUTIVE = 5;
const PENALTY_GAP = 0.15;
const PENALTY_LEADING = 0.1;
const MAX_LEADING_PENALTY = 1;
const PENALTY_LENGTH = 0.01;
/** An alias hit counts, but a comparable hit on the primary text wins. */
const ALIAS_FACTOR = 0.8;

const SEPARATOR_CODES = new Uint8Array(128);
for (const sep of [" ", "\t", "-", "_", "/", "\\", ".", ":", ",", "@", "#", "(", ")", "[", "]", "'", '"']) {
  SEPARATOR_CODES[sep.charCodeAt(0)] = 1;
}

function isUpperCode(code: number, target: string, index: number): boolean {
  if (code < 128) return code >= 65 && code <= 90;
  const char = target[index]!;
  return char !== char.toLowerCase() && char === char.toUpperCase();
}

function isLowerCode(code: number, target: string, index: number): boolean {
  if (code < 128) return code >= 97 && code <= 122;
  const char = target[index]!;
  return char !== char.toUpperCase() && char === char.toLowerCase();
}

function isDigitCode(code: number): boolean {
  return code >= 48 && code <= 57;
}

function positionBonus(target: string, index: number): number {
  if (index === 0) return BONUS_PREFIX;
  const prevCode = target.charCodeAt(index - 1);
  if (prevCode < 128 && SEPARATOR_CODES[prevCode] === 1) return BONUS_BOUNDARY;
  const currCode = target.charCodeAt(index);
  const prevIsDigit = isDigitCode(prevCode);
  if ((isLowerCode(prevCode, target, index - 1) || prevIsDigit) && isUpperCode(currCode, target, index)) {
    return BONUS_CAMEL;
  }
  if (isDigitCode(currCode) && !prevIsDigit) return BONUS_CAMEL;
  return 0;
}

const EMPTY_CODES = new Uint16Array(0);
const EMPTY_COMPILED_QUERY: CompiledFuzzyQuery = {
  normalized: "",
  isAscii: true,
  codes: EMPTY_CODES,
};

/** Pre-compiles a fuzzy query once so matching across thousands of items avoids per-item allocations. */
export function compileFuzzyQuery(query: string): CompiledFuzzyQuery {
  if (!query) return EMPTY_COMPILED_QUERY;
  let normalized = "";
  let isAscii = true;
  for (let i = 0; i < query.length; i += 1) {
    const code = query.charCodeAt(i);
    // Fast-path ASCII whitespace skip: space, \t, \n, \v, \f, \r
    if (code === 32 || (code >= 9 && code <= 13)) continue;
    if (code < 128) {
      normalized += code >= 65 && code <= 90 ? String.fromCharCode(code + 32) : query[i]!;
    } else {
      const ch = query[i]!;
      if (ch.trim() === "") continue;
      const lowered = ch.toLowerCase();
      normalized += lowered;
      for (let k = 0; k < lowered.length; k += 1) {
        if (lowered.charCodeAt(k) >= 128) isAscii = false;
      }
    }
  }
  if (normalized.length === 0) return EMPTY_COMPILED_QUERY;
  const codes = new Uint16Array(normalized.length);
  for (let i = 0; i < normalized.length; i += 1) {
    codes[i] = normalized.charCodeAt(i);
  }
  return { normalized, isAscii, codes };
}

function mergeIndices(indices: readonly number[]): FuzzyRange[] {
  const ranges: FuzzyRange[] = [];
  for (let i = 0; i < indices.length; i += 1) {
    const index = indices[i]!;
    const last = ranges[ranges.length - 1];
    if (last && last[1] === index) last[1] = index + 1;
    else ranges.push([index, index + 1]);
  }
  return ranges;
}

/**
 * Matches a pre-compiled query against a single target string.
 * Runs a zero-allocation subsequence pre-check before allocating DP buffers.
 */
export function matchCompiledTarget(compiled: CompiledFuzzyQuery, target: string): FuzzyMatch | null {
  const n = compiled.codes.length;
  const m = target.length;
  if (n === 0) return { score: 0, ranges: [] };
  if (n > m) return null;

  const qCodes = compiled.codes;
  let lowerCodes: Uint16Array | null = null;
  let lowerTarget: string | null = null;

  if (compiled.isAscii) {
    // Zero-alloc ASCII subsequence check (rejects 95%+ of non-matches without any allocation).
    let cursor = 0;
    let wanted = qCodes[0]!;
    for (let j = 0; j < m; j += 1) {
      let c = target.charCodeAt(j);
      if (c >= 65 && c <= 90) c += 32;
      if (c === wanted) {
        cursor += 1;
        if (cursor === n) break;
        wanted = qCodes[cursor]!;
      }
    }
    if (cursor < n) return null;
  } else {
    const lowered = target.toLowerCase();
    if (lowered.length === m) {
      lowerTarget = lowered;
      let cursor = 0;
      let wanted = qCodes[0]!;
      for (let j = 0; j < m; j += 1) {
        if (lowerTarget.charCodeAt(j) === wanted) {
          cursor += 1;
          if (cursor === n) break;
          wanted = qCodes[cursor]!;
        }
      }
      if (cursor < n) return null;
    } else {
      // Rare Unicode case where toLowerCase() changes string length (e.g. Turkish İ):
      // keep 1-to-1 code-unit alignment with `target`.
      lowerCodes = new Uint16Array(m);
      let cursor = 0;
      let wanted = qCodes[0]!;
      for (let j = 0; j < m; j += 1) {
        const c = target[j]!.toLowerCase().charCodeAt(0);
        lowerCodes[j] = c;
        if (c === wanted) {
          cursor += 1;
          if (cursor < n) wanted = qCodes[cursor]!;
        }
      }
      if (cursor < n) return null;
    }
  }

  const unset = Number.NEGATIVE_INFINITY;
  const score = new Float64Array(n * m).fill(unset);
  const previous = new Int32Array(n * m).fill(-1);

  const charAtLower = (j: number): number => {
    if (lowerTarget !== null) return lowerTarget.charCodeAt(j);
    if (lowerCodes !== null) return lowerCodes[j]!;
    const c = target.charCodeAt(j);
    return c >= 65 && c <= 90 ? c + 32 : c;
  };

  const q0 = qCodes[0]!;
  for (let j = 0; j < m; j += 1) {
    if (charAtLower(j) !== q0) continue;
    score[j] = SCORE_MATCH + positionBonus(target, j) - Math.min(j * PENALTY_LEADING, MAX_LEADING_PENALTY);
  }

  for (let i = 1; i < n; i += 1) {
    const row = i * m;
    const above = (i - 1) * m;
    const qi = qCodes[i]!;
    // Best `score[above + k] + PENALTY_GAP * k` over k <= j - 2, so the linear gap
    // penalty `PENALTY_GAP * (j - k - 1)` is applied in O(1) per cell.
    let bestGapped = unset;
    let bestGappedIndex = -1;
    for (let j = i; j < m; j += 1) {
      const k = j - 2;
      if (k >= 0 && score[above + k]! !== unset) {
        const adjusted = score[above + k]! + PENALTY_GAP * k;
        if (adjusted > bestGapped) {
          bestGapped = adjusted;
          bestGappedIndex = k;
        }
      }
      if (charAtLower(j) !== qi) continue;
      const base = SCORE_MATCH + positionBonus(target, j);
      const consecutive = score[above + j - 1]! !== unset ? score[above + j - 1]! + base + BONUS_CONSECUTIVE : unset;
      const gapped = bestGapped !== unset ? bestGapped - PENALTY_GAP * (j - 1) + base : unset;
      if (consecutive === unset && gapped === unset) continue;
      if (consecutive >= gapped) {
        score[row + j] = consecutive;
        previous[row + j] = j - 1;
      } else {
        score[row + j] = gapped;
        previous[row + j] = bestGappedIndex;
      }
    }
  }

  const last = (n - 1) * m;
  let end = -1;
  for (let j = n - 1; j < m; j += 1) {
    if (score[last + j]! !== unset && (end < 0 || score[last + j]! > score[last + end]!)) end = j;
  }
  if (end < 0) return null;
  const indices: number[] = new Array<number>(n);
  for (let i = n - 1, j = end; i >= 0; i -= 1) {
    indices[i] = j;
    j = previous[i * m + j]!;
  }
  return { score: score[last + end]! - m * PENALTY_LENGTH, ranges: mergeIndices(indices) };
}

export function fuzzyScoreCompiled(
  compiled: CompiledFuzzyQuery,
  target: string,
  aliases?: readonly string[],
): FuzzyMatch | null {
  if (compiled.codes.length === 0) return { score: 0, ranges: [] };
  let best = matchCompiledTarget(compiled, target);
  if (aliases) {
    for (let i = 0; i < aliases.length; i += 1) {
      const hit = matchCompiledTarget(compiled, aliases[i]!);
      if (hit && (!best || hit.score * ALIAS_FACTOR > best.score)) {
        best = { score: hit.score * ALIAS_FACTOR, ranges: [] };
      }
    }
  }
  return best;
}

/**
 * Scores `query` against `target`, falling back to `aliases`. Ranges always index into
 * `target`; an alias-only hit returns empty ranges. Returns `null` when nothing matches
 * and `{ score: 0, ranges: [] }` for a blank query.
 */
export function fuzzyScore(query: string, target: string, aliases: readonly string[] = []): FuzzyMatch | null {
  return fuzzyScoreCompiled(compileFuzzyQuery(query), target, aliases);
}

/**
 * Filters and ranks `items` by fuzzy score, highest first. Equal scores keep their input
 * order. A blank query returns every item in input order with empty ranges.
 */
export function filterFuzzy<T>(
  items: readonly T[],
  query: string,
  getText: (item: T) => string,
  getAliases?: (item: T) => readonly string[],
): FuzzyResult<T>[] {
  const compiled = compileFuzzyQuery(query);
  const results: FuzzyResult<T>[] = [];
  if (compiled.codes.length === 0) {
    for (let index = 0; index < items.length; index += 1) {
      results.push({ item: items[index]!, index, score: 0, ranges: [] });
    }
    return results;
  }
  for (let index = 0; index < items.length; index += 1) {
    const item = items[index]!;
    const match = fuzzyScoreCompiled(compiled, getText(item), getAliases?.(item));
    if (match) results.push({ item, index, score: match.score, ranges: match.ranges });
  }
  return results.sort((a, b) => b.score - a.score || a.index - b.index);
}
