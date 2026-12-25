import { parseThemeColor, type ThemeColor } from "./themeDocument";
import { mixRgb, relativeLuminance, type ThemeRgbColor } from "./themePalettes";

/** Text tokens and the surface each one is read on. */
const TEXT_TOKENS: ReadonlyArray<readonly [token: string, surface: string]> = [
  ["--foreground", "--background"],
  ["--muted-foreground", "--background"],
  ["--card-foreground", "--card"],
  ["--popover-foreground", "--popover"],
  ["--secondary-foreground", "--secondary"],
  ["--accent-foreground", "--accent"],
  ["--sidebar-foreground", "--sidebar"],
  ["--sidebar-accent-foreground", "--sidebar-accent"],
  ["--worktree-sidebar-foreground", "--worktree-sidebar"],
  ["--worktree-sidebar-accent-foreground", "--worktree-sidebar-accent"],
  ["--chat-foreground", "--chat-screen"],
  ["--chat-foreground-secondary", "--chat-screen"],
  ["--chat-foreground-tertiary", "--chat-screen"],
];

const BORDER_TOKENS = [
  "--border",
  "--input",
  "--sidebar-border",
  "--worktree-sidebar-border",
  "--chat-border",
  "--chat-composer-border",
  "--chat-header-border",
];

/** The remote client re-declares part of the palette on its own root. */
const REMOTE_ROOT_CLASS = "remote-app-root";

const BLACK: ThemeRgbColor = { r: 0, g: 0, b: 0 };
const WHITE: ThemeRgbColor = { r: 255, g: 255, b: 255 };

/**
 * Text colour at a contrast setting: towards its surface below 100%, and above it towards the end
 * of the scale the text already leans to, so light text on a dark row stays light in a light theme.
 */
export function contrastTextColor(text: ThemeRgbColor, surface: ThemeRgbColor, contrast: number): ThemeRgbColor {
  if (contrast <= 100) return mixRgb(surface, text, contrast / 100);
  const target = relativeLuminance(text) >= relativeLuminance(surface) ? WHITE : BLACK;
  return mixRgb(text, target, (contrast - 100) / 100);
}

function flatten([r, g, b, alpha]: ThemeColor, backdrop: ThemeRgbColor): ThemeRgbColor {
  return mixRgb(backdrop, { r, g, b }, alpha);
}

function contrastDeclarations(scope: Element, contrast: number, target: 0 | 255): string {
  const computed = getComputedStyle(scope);
  const read = (token: string) => parseThemeColor(computed.getPropertyValue(token));
  const kept = Math.min(contrast, 100) / 100;
  const boost = Math.max(contrast - 100, 0) / 100;
  const declarations: string[] = [];
  const write = (token: string, channels: number[], alpha: number) => {
    const rgb = channels.map(Math.round).join(" ");
    const roundedAlpha = Number(alpha.toFixed(4));
    declarations.push(
      `${token}: rgb(${rgb} / ${roundedAlpha}) !important;`,
      `${token}-rgb: ${rgb} !important;`,
      `${token}-alpha: ${roundedAlpha} !important;`,
    );
  };

  const page = target === 0 ? WHITE : BLACK;
  const background = read("--background");
  const canvas = background ? flatten(background, page) : page;
  for (const [token, surfaceToken] of TEXT_TOKENS) {
    const color = read(token);
    const surface = read(surfaceToken);
    if (!color || !surface) continue;
    const [r, g, b, alpha] = color;
    const text = contrastTextColor({ r, g, b }, flatten(surface, canvas), contrast);
    write(token, [text.r, text.g, text.b], alpha);
  }

  // Hairlines are mostly transparent, so a stronger border gains opacity as well as colour.
  const borderBoost = boost / 4;
  for (const token of BORDER_TOKENS) {
    const color = read(token);
    if (!color) continue;
    const own = color[3] * kept * (1 - borderBoost);
    const alpha = own + borderBoost;
    write(token, color.slice(0, 3).map((channel) => (
      alpha > 0 ? (channel * own + target * borderBoost) / alpha : channel
    )), alpha);
  }
  return declarations.join(" ");
}

/**
 * Applies the contrast setting to the text and border tokens every surface reads. Below 100% they
 * fade towards their surface; above it they move towards black or white. Call after the theme is on
 * the root: the values come from its computed palette.
 */
export function applyAppearanceContrast(root: HTMLElement, contrast: number, isLight: boolean): void {
  const doc = root.ownerDocument;
  doc.querySelector("style[data-appearance-contrast]")?.remove();
  if (contrast === 100) return;
  const target = isLight ? 0 : 255;
  const probe = doc.createElement("div");
  probe.className = REMOTE_ROOT_CLASS;
  probe.hidden = true;
  (doc.body ?? root).appendChild(probe);
  const rootDeclarations = contrastDeclarations(root, contrast, target);
  const remoteDeclarations = contrastDeclarations(probe, contrast, target);
  probe.remove();
  const style = doc.createElement("style");
  style.dataset.appearanceContrast = String(contrast);
  // A theme writes its tokens inline on the root, which only an important declaration overrides.
  style.textContent = `:root { ${rootDeclarations} }\n.${REMOTE_ROOT_CLASS} { ${remoteDeclarations} }`;
  (doc.head ?? root).appendChild(style);
}
