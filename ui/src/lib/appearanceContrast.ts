import { parseThemeColor } from "./themeDocument";

/** Text tokens and the surface each one is read on. */
const TEXT_TOKENS: ReadonlyArray<readonly [token: string, surface: string]> = [
  ["--foreground", "--background"],
  ["--muted-foreground", "--background"],
  ["--card-foreground", "--card"],
  ["--popover-foreground", "--popover"],
  ["--sidebar-foreground", "--sidebar"],
  ["--worktree-sidebar-foreground", "--worktree-sidebar"],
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

  for (const [token, surfaceToken] of TEXT_TOKENS) {
    const color = read(token);
    const surface = read(surfaceToken);
    if (!color || !surface) continue;
    write(token, color.slice(0, 3).map((channel, index) => {
      const faded = channel * kept + surface[index] * (1 - kept);
      return faded + (target - faded) * boost;
    }), color[3]);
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
