export type Scheme = "light" | "dark";

/** A t3code ThemeFile v1 as ui/src/lib/themeDocument.ts stores it. */
export type ThemeDocument = Readonly<{
  version: 1;
  id: string;
  name: string;
  appearance: Scheme;
  colors: Readonly<Record<string, string>>;
  variants?: Readonly<Partial<Record<Scheme, Readonly<Record<string, string>>>>>;
  /** Kept for export only: native views have no CSS. */
  css?: string;
  syntax?: Readonly<Partial<Record<Scheme, unknown>>>;
  author?: string;
  description?: string;
}>;

export type ImportResult =
  | { ok: true; doc: ThemeDocument; format: "t3code" | "vscode" | "ferryx" }
  | { ok: false; errors: { path: string; message: string }[] };

type Rgb = Readonly<{ r: number; g: number; b: number }>;

export const THEME_COLOR_ROLES: readonly string[];
export function contrastRatio(first: Rgb, second: Rgb): number;
export function resolveDocumentRoles(doc: ThemeDocument, appearance?: Scheme): Readonly<Record<string, string>>;
/** Maps theme roles to the CSS custom properties of ui/src/index.css. */
export function themeColorsToFerryxTokens(colors: Readonly<Record<string, string>>): Record<string, string>;
/** sRGB channels from 0 to 255 and an alpha from 0 to 1; null when the text is not a color. */
export function parseThemeColor(value: string): [number, number, number, number] | null;
/** Reads the text of a t3code, VS Code or older Ferryx theme file. */
export function parseAnyThemeImport(source: string, fallbackName?: string): ImportResult;
