import { parseT3ThemeFile, type ThemeColorRole } from "./themePalettes";
import type { ThemeDocumentV1 } from "./themeDocument";
import { mapLimit } from "./mapLimit";
import { saveThemeBackgroundFromUrl, type ThemeBackgroundFetch } from "./themeBackgroundStore";

/**
 * Client for the t3code community theme store (t3themes.com, sourced from
 * SunkenInTime/t3-themes). Themes are plain t3code v1 JSON, so the only work here is
 * discovery and download: `parseT3ThemeFile` already owns format compatibility.
 *
 * Discovery tracks the live `main` branch, while validation enforces the pinned
 * T3Code ThemeFile v1 contract (`parseT3ThemeFile`): a theme whose `css` exceeds
 * 100_000 JS UTF-16 code units, or that carries an unknown role / invalid color,
 * is skipped rather than repaired.
 */
const STORE_DATES_URL = "https://t3themes.com/theme-dates.json";
const STORE_RAW_BASE = "https://raw.githubusercontent.com/SunkenInTime/t3-themes/main/themes";
const STORE_TREE_URL = "https://api.github.com/repos/SunkenInTime/t3-themes/git/trees/main?recursive=1";
const MAX_PARALLEL = 8;
const FETCH_TIMEOUT_MS = 10_000;

/** Roles that make a recognisable preview swatch, most distinctive first. */
const SWATCH_ROLES: ReadonlyArray<ThemeColorRole> = [
  "canvas",
  "surface",
  "accent",
  "messageAction",
  "text",
];

export type T3StoreErrorCode = "network" | "http" | "empty";

export type T3StoreError = {
  code: T3StoreErrorCode;
  message: string;
};

export type T3StoreTheme = {
  /** Canonical, validated T3Code theme id from the file contents (`doc.id`). */
  id: string;
  /** Store file key (`<id>` in `<id>.json`) this theme was downloaded from. */
  sourcePath: string;
  name: string;
  author: string | null;
  description: string | null;
  base: "light" | "dark";
  addedAt: number;
  swatches: string[];
  backgroundUrl?: string;
  backgroundFileName?: string;
  doc: ThemeDocumentV1;
};

export type T3StoreCatalogResult =
  | { ok: true; themes: T3StoreTheme[]; skipped: number }
  | { ok: false; error: T3StoreError };

type FetchResponse = {
  ok: boolean;
  status: number;
  json: () => Promise<unknown>;
};

export type T3StoreFetch = (url: string, init?: { signal?: AbortSignal }) => Promise<FetchResponse>;

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function httpError(status: number): T3StoreError {
  return { code: "http", message: `Theme store responded with HTTP ${status}.` };
}

function networkError(cause: unknown): T3StoreError {
  const detail = cause instanceof Error ? cause.message : String(cause);
  return { code: "network", message: `Could not reach the t3code theme store: ${detail}` };
}

async function getJson(fetchImpl: T3StoreFetch, url: string): Promise<unknown> {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), FETCH_TIMEOUT_MS);
  try {
    const response = await fetchImpl(url, { signal: controller.signal });
    if (!response.ok) throw httpError(response.status);
    return await response.json();
  } finally {
    clearTimeout(timer);
  }
}

/** `"<id>.json"` keys with numeric timestamps, in whatever order the index lists them. */
function readDates(raw: unknown): Array<{ id: string; addedAt: number }> | null {
  if (!isRecord(raw)) return null;
  const rows: Array<{ id: string; addedAt: number }> = [];
  for (const [key, value] of Object.entries(raw)) {
    if (!key.endsWith(".json") || typeof value !== "number" || !Number.isFinite(value)) continue;
    rows.push({ id: key.slice(0, -".json".length), addedAt: value });
  }
  return rows;
}

function readTree(raw: unknown): {
  entries: Array<{ id: string; addedAt: number }>;
  backgrounds: Map<string, string>;
} | null {
  if (!isRecord(raw) || !Array.isArray(raw.tree)) return null;
  const entries: Array<{ id: string; addedAt: number }> = [];
  const backgrounds = new Map<string, string>();
  for (const entry of raw.tree) {
    if (!isRecord(entry) || typeof entry.path !== "string") continue;
    const jsonMatch = /^themes\/(.+)\.json$/.exec(entry.path);
    if (jsonMatch) {
      entries.push({ id: jsonMatch[1], addedAt: 0 });
      continue;
    }
    const bgMatch = /^themes\/((.+)\.(?:webp|png|jpe?g))$/i.exec(entry.path);
    if (bgMatch && !backgrounds.has(bgMatch[2])) {
      backgrounds.set(bgMatch[2], bgMatch[1]);
    }
  }
  return { entries, backgrounds };
}

/** Authored colors first (they keep the author's notation), canonical roles as fallback. */
function swatchesFor(raw: unknown, doc: ThemeDocumentV1): string[] {
  const colors = isRecord(raw) && isRecord(raw.colors) ? raw.colors : {};
  const swatches: string[] = [];
  for (const role of SWATCH_ROLES) {
    const value = colors[role];
    if (typeof value === "string" && value.trim()) swatches.push(value.trim());
  }
  if (swatches.length === 0) {
    for (const role of SWATCH_ROLES) {
      const value = doc.colors?.[role];
      if (typeof value === "string" && value.trim()) swatches.push(value.trim());
    }
  }
  return swatches;
}

async function loadOne(
  fetchImpl: T3StoreFetch,
  entry: { id: string; addedAt: number },
  backgrounds: ReadonlyMap<string, string>,
): Promise<T3StoreTheme | null> {
  let raw: unknown;
  try {
    raw = await getJson(fetchImpl, `${STORE_RAW_BASE}/${entry.id}.json`);
  } catch {
    return null;
  }
  const parsed = parseT3ThemeFile(raw);
  if (!parsed.ok) return null;
  const doc = parsed.doc;
  const backgroundFileName = backgrounds.get(entry.id) ?? backgrounds.get(doc.id);
  const backgroundUrl = backgroundFileName ? `${STORE_RAW_BASE}/${backgroundFileName}` : undefined;
  return {
    // The validated document id wins: it is the id every consumer stores, and the file
    // key stays available as provenance instead of silently shadowing it.
    id: doc.id,
    sourcePath: entry.id,
    name: doc.name,
    author: doc.author ?? null,
    description: doc.description ?? null,
    base: doc.appearance,
    addedAt: entry.addedAt,
    swatches: swatchesFor(raw, doc),
    ...(backgroundUrl ? { backgroundUrl, backgroundFileName } : {}),
    doc,
  };
}

export async function installT3StoreThemeBackground(
  theme: Pick<T3StoreTheme, "id" | "backgroundUrl" | "backgroundFileName">,
  options?: { fetchImpl?: ThemeBackgroundFetch },
): Promise<{ ok: true; installed: boolean } | { ok: false; message: string }> {
  if (!theme.backgroundUrl) return { ok: true, installed: false };
  const result = await saveThemeBackgroundFromUrl(theme.id, theme.backgroundUrl, {
    fileName: theme.backgroundFileName,
    fetchImpl: options?.fetchImpl,
  });
  return result.ok ? { ok: true, installed: true } : result;
}

let catalogCache: { themes: T3StoreTheme[]; skipped: number } | null = null;
let catalogInflight: Promise<T3StoreCatalogResult> | null = null;
let cacheEpoch = 0;

/** Test hook: the catalog is cached for the process lifetime. */
export function resetT3StoreCache() {
  cacheEpoch += 1;
  catalogCache = null;
  catalogInflight = null;
}

export async function loadT3StoreCatalog(options?: { fetchImpl?: T3StoreFetch }): Promise<T3StoreCatalogResult> {
  if (catalogCache) return { ok: true, ...catalogCache };
  if (catalogInflight) return catalogInflight;
  const epoch = cacheEpoch;
  const currentInflight = (async (): Promise<T3StoreCatalogResult> => {
    const fetchImpl = options?.fetchImpl ?? (fetch as unknown as T3StoreFetch);
    let entries: Array<{ id: string; addedAt: number }> | null = null;
    let datesError: T3StoreError | null = null;
    let backgrounds = new Map<string, string>();
    const [datesOutcome, treeOutcome] = await Promise.allSettled([
      getJson(fetchImpl, STORE_DATES_URL),
      getJson(fetchImpl, STORE_TREE_URL),
    ]);
    if (datesOutcome.status === "fulfilled") {
      entries = readDates(datesOutcome.value);
    } else {
      const error = datesOutcome.reason;
      datesError = error && typeof error === "object" && "code" in error ? (error as T3StoreError) : networkError(error);
    }
    if (treeOutcome.status === "fulfilled") {
      const parsedTree = readTree(treeOutcome.value);
      if (parsedTree) {
        backgrounds = parsedTree.backgrounds;
        if (!entries || entries.length === 0) entries = parsedTree.entries;
      }
    }
    if (!entries || entries.length === 0) {
      return { ok: false, error: datesError ?? { code: "empty", message: "The t3code theme store listed no themes." } };
    }

    const seen = new Set<string>();
    const unique = entries.filter((entry) => {
      if (seen.has(entry.id)) return false;
      seen.add(entry.id);
      return true;
    });
    const loaded = await mapLimit(unique, MAX_PARALLEL, (entry) => loadOne(fetchImpl, entry, backgrounds));
    // Two store files may declare the same document id; the first one in store order wins
    // so the catalog never holds duplicate ids.
    const themes: T3StoreTheme[] = [];
    const canonicalIds = new Set<string>();
    for (const theme of loaded) {
      if (!theme || canonicalIds.has(theme.id)) continue;
      canonicalIds.add(theme.id);
      themes.push(theme);
    }
    const skipped = unique.length - themes.length;
    if (themes.length === 0) {
      return { ok: false, error: { code: "empty", message: "No t3code store theme could be imported." } };
    }
    themes.sort((a, b) => b.addedAt - a.addedAt || a.name.localeCompare(b.name));
    if (epoch === cacheEpoch) catalogCache = { themes, skipped };
    return { ok: true, themes, skipped };
  })();
  catalogInflight = currentInflight;
  try {
    return await currentInflight;
  } finally {
    if (catalogInflight === currentInflight) catalogInflight = null;
  }
}

export function filterT3StoreThemes(
  themes: ReadonlyArray<T3StoreTheme>,
  query: string,
  appearance: "all" | "light" | "dark" = "all",
): T3StoreTheme[] {
  const needle = query.trim().toLowerCase();
  return themes.filter((theme) => {
    if (appearance !== "all") {
      const supportsAppearance = theme.base === appearance || Boolean(theme.doc.variants?.[appearance]);
      if (!supportsAppearance) return false;
    }
    if (!needle) return true;
    return [theme.name, theme.author ?? "", theme.description ?? "", theme.id, theme.sourcePath]
      .some((field) => field.toLowerCase().includes(needle));
  });
}

export type T3StoreThemeStatus = "active" | "installed" | "available";

/** Gallery badge state for one store theme against the current appearance settings. */
export function getT3StoreThemeStatus(
  themeId: string,
  settings: { activeCustomThemeId: string | null; customThemes: ReadonlyArray<{ id: string }> },
): T3StoreThemeStatus {
  if (settings.activeCustomThemeId === themeId) return "active";
  if (settings.customThemes.some((theme) => theme.id === themeId)) return "installed";
  return "available";
}
