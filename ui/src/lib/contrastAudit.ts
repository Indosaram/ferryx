export type ThemeMode = "charcoal" | "dark" | "light";
export type AccessibleForeground = "#0a0a0a" | "#fafafa";

const DARK_FG: AccessibleForeground = "#0a0a0a";
const LIGHT_FG: AccessibleForeground = "#fafafa";
const FALLBACK_RING_HEX = "#737373";

/**
 * Parses a 3-digit (#rgb) or 6-digit (#rrggbb) hex color into an [r, g, b]
 * tuple with integer channels in [0, 255]. Returns null for invalid input.
 */
export function parseHexRgb(hex: string): [number, number, number] | null {
  if (typeof hex !== "string") return null;
  const trimmed = hex.trim();
  if (!trimmed.startsWith("#")) return null;
  const body = trimmed.slice(1);
  if (/^[0-9a-fA-F]{3}$/.test(body)) {
    const r = Number.parseInt(body[0] + body[0], 16);
    const g = Number.parseInt(body[1] + body[1], 16);
    const b = Number.parseInt(body[2] + body[2], 16);
    return [r, g, b];
  }
  if (/^[0-9a-fA-F]{6}$/.test(body)) {
    const r = Number.parseInt(body.slice(0, 2), 16);
    const g = Number.parseInt(body.slice(2, 4), 16);
    const b = Number.parseInt(body.slice(4, 6), 16);
    return [r, g, b];
  }
  return null;
}

function srgbChannelToLinear(channel: number): number {
  const normalized = Math.min(255, Math.max(0, channel)) / 255;
  return normalized <= 0.04045
    ? normalized / 12.92
    : Math.pow((normalized + 0.055) / 1.055, 2.4);
}

function formatHexRgb(r: number, g: number, b: number): string {
  const toByte = (value: number) =>
    Math.round(Math.min(255, Math.max(0, value)))
      .toString(16)
      .padStart(2, "0");
  return `#${toByte(r)}${toByte(g)}${toByte(b)}`;
}

function mixRgb(
  base: [number, number, number],
  target: [number, number, number],
  amount: number,
): [number, number, number] {
  const t = Math.min(1, Math.max(0, amount));
  return [
    base[0] * (1 - t) + target[0] * t,
    base[1] * (1 - t) + target[1] * t,
    base[2] * (1 - t) + target[2] * t,
  ];
}

/**
 * Computes WCAG 2.1 relative luminance in [0, 1] for a hex color string.
 * Returns 0 when the input is not a valid #rgb or #rrggbb hex string.
 */
export function relativeLuminance(hex: string): number {
  const rgb = parseHexRgb(hex);
  if (!rgb) return 0;
  const r = srgbChannelToLinear(rgb[0]);
  const g = srgbChannelToLinear(rgb[1]);
  const b = srgbChannelToLinear(rgb[2]);
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
}

/**
 * Computes WCAG 2.1 contrast ratio in [1, 21] between two hex colors.
 */
export function contrastRatio(fgHex: string, bgHex: string): number {
  const l1 = relativeLuminance(fgHex);
  const l2 = relativeLuminance(bgHex);
  const lighter = Math.max(l1, l2);
  const darker = Math.min(l1, l2);
  return (lighter + 0.05) / (darker + 0.05);
}

/**
 * Selects whichever of "#0a0a0a" or "#fafafa" maximizes WCAG 2.1 contrast
 * against `bgHex`. Falls back safely to "#fafafa" for invalid hex input.
 */
export function pickAccessibleForeground(bgHex: string): AccessibleForeground {
  if (!parseHexRgb(bgHex)) return LIGHT_FG;
  const darkContrast = contrastRatio(DARK_FG, bgHex);
  const lightContrast = contrastRatio(LIGHT_FG, bgHex);
  return darkContrast >= lightContrast ? DARK_FG : LIGHT_FG;
}

const REPRESENTATIVE_BG: Record<ThemeMode, string> = {
  charcoal: "#23262d",
  dark: "#0a0a0a",
  light: "#f6f7f9",
};

const MIN_FOCUS_RING_CONTRAST = 3.0;
const INITIAL_RING_MIX = 0.35;
const RING_MIX_STEP = 0.05;

/**
 * Derives a visible focus-ring hex color from `accentHex` for the given theme.
 * Dark/charcoal themes lift low-contrast or very dark accents toward white;
 * light theme deepens low-contrast or very light accents toward black.
 * Steps the mix factor up from 0.35 to 1.0 until contrast against the theme's
 * representative background meets the WCAG 2.1 SC 1.4.11 3.0:1 floor.
 */
export function deriveAccentRingHex(accentHex: string, theme: ThemeMode): string {
  const rgb = parseHexRgb(accentHex);
  if (!rgb) return FALLBACK_RING_HEX;
  const bgHex = REPRESENTATIVE_BG[theme];
  const baseHex = formatHexRgb(rgb[0], rgb[1], rgb[2]);
  const lum = relativeLuminance(baseHex);
  const needsAdjustment =
    theme === "light"
      ? lum > 0.65 || contrastRatio(baseHex, bgHex) < MIN_FOCUS_RING_CONTRAST
      : lum < 0.15 || contrastRatio(baseHex, bgHex) < MIN_FOCUS_RING_CONTRAST;

  if (!needsAdjustment) return baseHex;

  const targetRgb: [number, number, number] = theme === "light" ? [10, 10, 10] : [250, 250, 250];
  for (let t = INITIAL_RING_MIX; t < 1.0; t += RING_MIX_STEP) {
    const [r, g, b] = mixRgb(rgb, targetRgb, t);
    const candidate = formatHexRgb(r, g, b);
    if (contrastRatio(candidate, bgHex) >= MIN_FOCUS_RING_CONTRAST) {
      return candidate;
    }
  }
  const [r, g, b] = mixRgb(rgb, targetRgb, 1.0);
  return formatHexRgb(r, g, b);
}
