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

const SEPARATORS = new Set([" ", "\t", "-", "_", "/", "\\", ".", ":", ",", "@", "#", "(", ")", "[", "]", "'", '"']);

function isUpper(char: string) {
  return char !== char.toLowerCase() && char === char.toUpperCase();
}

function isLower(char: string) {
  return char !== char.toUpperCase() && char === char.toLowerCase();
}

function isDigit(char: string) {
  return char >= "0" && char <= "9";
}

function positionBonus(target: string, index: number) {
  if (index === 0) return BONUS_PREFIX;
  const previous = target[index - 1];
  const current = target[index];
  if (SEPARATORS.has(previous)) return BONUS_BOUNDARY;
  if ((isLower(previous) || isDigit(previous)) && isUpper(current)) return BONUS_CAMEL;
  if (isDigit(current) && !isDigit(previous)) return BONUS_CAMEL;
  return 0;
}

function queryChars(query: string) {
  const chars: string[] = [];
  for (const char of query.split("")) {
    if (char.trim() !== "") chars.push(char.toLowerCase());
  }
  return chars;
}

function mergeIndices(indices: readonly number[]): FuzzyRange[] {
  const ranges: FuzzyRange[] = [];
  for (const index of indices) {
    const last = ranges[ranges.length - 1];
    if (last && last[1] === index) last[1] = index + 1;
    else ranges.push([index, index + 1]);
  }
  return ranges;
}

function matchTarget(query: readonly string[], target: string): FuzzyMatch | null {
  const n = query.length;
  const m = target.length;
  if (n === 0) return { score: 0, ranges: [] };
  if (n > m) return null;
  const lower = target.split("").map((char) => char.toLowerCase());

  let cursor = 0;
  for (const char of lower) if (cursor < n && char === query[cursor]) cursor += 1;
  if (cursor < n) return null;

  const unset = Number.NEGATIVE_INFINITY;
  const score = new Float64Array(n * m).fill(unset);
  const previous = new Int32Array(n * m).fill(-1);
  for (let j = 0; j < m; j += 1) {
    if (lower[j] !== query[0]) continue;
    score[j] = SCORE_MATCH + positionBonus(target, j) - Math.min(j * PENALTY_LEADING, MAX_LEADING_PENALTY);
  }
  for (let i = 1; i < n; i += 1) {
    const row = i * m;
    const above = (i - 1) * m;
    // Best `score[above + k] + PENALTY_GAP * k` over k <= j - 2, so the linear gap
    // penalty `PENALTY_GAP * (j - k - 1)` is applied in O(1) per cell.
    let bestGapped = unset;
    let bestGappedIndex = -1;
    for (let j = i; j < m; j += 1) {
      const k = j - 2;
      if (k >= 0 && score[above + k] !== unset) {
        const adjusted = score[above + k] + PENALTY_GAP * k;
        if (adjusted > bestGapped) {
          bestGapped = adjusted;
          bestGappedIndex = k;
        }
      }
      if (lower[j] !== query[i]) continue;
      const base = SCORE_MATCH + positionBonus(target, j);
      const consecutive = score[above + j - 1] !== unset ? score[above + j - 1] + base + BONUS_CONSECUTIVE : unset;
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
    if (score[last + j] !== unset && (end < 0 || score[last + j] > score[last + end])) end = j;
  }
  if (end < 0) return null;
  const indices: number[] = [];
  for (let i = n - 1, j = end; i >= 0; i -= 1) {
    indices.push(j);
    j = previous[i * m + j];
  }
  indices.reverse();
  return { score: score[last + end] - m * PENALTY_LENGTH, ranges: mergeIndices(indices) };
}

/**
 * Scores `query` against `target`, falling back to `aliases`. Ranges always index into
 * `target`; an alias-only hit returns empty ranges. Returns `null` when nothing matches
 * and `{ score: 0, ranges: [] }` for a blank query.
 */
export function fuzzyScore(query: string, target: string, aliases: readonly string[] = []): FuzzyMatch | null {
  const chars = queryChars(query);
  if (chars.length === 0) return { score: 0, ranges: [] };
  let best = matchTarget(chars, target);
  for (const alias of aliases) {
    const hit = matchTarget(chars, alias);
    if (hit && (!best || hit.score * ALIAS_FACTOR > best.score)) best = { score: hit.score * ALIAS_FACTOR, ranges: [] };
  }
  return best;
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
  const results: FuzzyResult<T>[] = [];
  items.forEach((item, index) => {
    const match = fuzzyScore(query, getText(item), getAliases?.(item));
    if (match) results.push({ item, index, score: match.score, ranges: match.ranges });
  });
  return results.sort((a, b) => b.score - a.score || a.index - b.index);
}
