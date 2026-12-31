import {
  contrastRatio,
  parseThemeColor,
  resolveDocumentRoles,
  themeColorsToFerryxTokens,
  type Scheme,
  type ThemeDocument,
} from "./engine";

/** Each color and the phone token of ui/src/index.css it equals; theme.test.tsx compares them. */
export const COLOR_TOKENS = {
  screen: "--chat-screen",
  surface: "--chat-surface",
  raised: "--chat-surface-raised",
  userBubble: "--chat-user-bubble",
  text: "--chat-foreground",
  textSecondary: "--chat-foreground-secondary",
  textTertiary: "--chat-foreground-tertiary",
  border: "--chat-border",
  inputBorder: "--chat-composer-border",
  primary: "--chat-primary",
  onPrimary: "--chat-primary-foreground",
  link: "--chat-link",
  code: "--chat-code",
  danger: "--chat-danger",
  working: "--status-working",
  warning: "--status-warning",
  success: "--status-success",
} as const;

type TokenColors = Record<keyof typeof COLOR_TOKENS, string>;

export type Palette = Readonly<
  TokenColors & {
    /** Fill of a neutral control and of a pressed row. */
    control: string;
    onDanger: string;
    /** Android touch feedback. */
    ripple: string;
  }
>;
export type ColorName = keyof Palette;

const DARK: TokenColors = {
  screen: "#0a0a0a",
  surface: "#111111",
  raised: "#1a1b1b",
  userBubble: "#262727",
  text: "#f5f5f5",
  textSecondary: "#a1a1a1",
  textTertiary: "#858585",
  border: "#363636",
  inputBorder: "#5e5e5e",
  primary: "#346bf1",
  onPrimary: "#ffffff",
  link: "#4a7cf5",
  code: "#4bb8f0",
  danger: "#ff6467",
  working: "#60a5fa",
  warning: "#fbbf24",
  success: "#86efac",
};

const LIGHT: TokenColors = {
  screen: "#ffffff",
  surface: "#f4f4f5",
  raised: "#e4e4e7",
  userBubble: "#e4e4e7",
  text: "#0a0a0a",
  textSecondary: "#52525b",
  textTertiary: "#63636d",
  border: "#bdbdc3",
  inputBorder: "#85858e",
  primary: "#1d4ed8",
  onPrimary: "#ffffff",
  link: "#1d4ed8",
  code: "#0369a1",
  danger: "#c5221f",
  working: "#1e40af",
  warning: "#92400e",
  success: "#166534",
};

type Rgba = [number, number, number, number];

function channels(color: string): Rgba {
  const parsed = parseThemeColor(color);
  if (!parsed) throw new Error(`Not a color: ${color}`);
  return parsed;
}

/** React Native draws hex with alpha on both platforms, but not oklch() or color(). */
function hex([red, green, blue, alpha]: Rgba): string {
  const pair = (value: number) => Math.round(value).toString(16).padStart(2, "0");
  return `#${pair(red)}${pair(green)}${pair(blue)}${alpha < 1 ? pair(alpha * 255) : ""}`;
}

function over([red, green, blue, alpha]: Rgba, base: Rgba): Rgba {
  const mix = (top: number, bottom: number) => top * alpha + bottom * (1 - alpha);
  return [mix(red, base[0]), mix(green, base[1]), mix(blue, base[2]), 1];
}

const withAlpha = ([red, green, blue]: Rgba, alpha: number): Rgba => [red, green, blue, alpha];
const rgb = ([r, g, b]: Rgba) => ({ r, g, b });

/** WCAG contrast of a color drawn on an opaque background. */
export function contrast(foreground: string, background: string): number {
  const base = channels(background);
  return contrastRatio(rgb(over(channels(foreground), base)), rgb(base));
}

function complete(colors: TokenColors): Palette {
  const text = channels(colors.text);
  return {
    ...colors,
    control: hex(over(withAlpha(channels(colors.border), 0.45), channels(colors.raised))),
    onDanger: contrast("#ffffff", colors.danger) >= contrast("#0a0a0a", colors.danger) ? "#ffffff" : "#0a0a0a",
    ripple: hex(withAlpha(text, 0.12)),
  };
}

export const DEFAULT_PALETTES: Readonly<Record<Scheme, Palette>> = { dark: complete(DARK), light: complete(LIGHT) };

/** A theme without a variant for `wanted` is shown in the only appearance it has. */
export function themeScheme(document: ThemeDocument, wanted: Scheme): Scheme {
  return wanted === document.appearance || document.variants?.[wanted] ? wanted : document.appearance;
}

export function themePalette(document: ThemeDocument, scheme: Scheme): Palette {
  const tokens = themeColorsToFerryxTokens(resolveDocumentRoles(document, scheme));
  const read = (name: keyof TokenColors): Rgba => {
    const value = tokens[COLOR_TOKENS[name]];
    if (value === undefined) throw new Error(`The theme engine gave no ${COLOR_TOKENS[name]}`);
    return channels(value);
  };
  // Nothing lies behind a screen, a sheet or a menu, so their colors have to be opaque.
  const screen = over(read("screen"), scheme === "dark" ? [0, 0, 0, 1] : [255, 255, 255, 1]);
  const colors = Object.fromEntries(
    (Object.keys(COLOR_TOKENS) as (keyof TokenColors)[]).map(name => [name, hex(read(name))]),
  ) as TokenColors;
  return complete({
    ...colors,
    screen: hex(screen),
    surface: hex(over(read("surface"), screen)),
    raised: hex(over(read("raised"), screen)),
  });
}
