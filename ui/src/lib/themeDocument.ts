import { parseT3ThemeFile, type ThemeAppearance, type ThemeColorOverrides, type ThemeCollection } from "./themePalettes";

/** Canonical pinned T3 ThemeFile v1; authored role maps never contain Ferryx tokens. */
export type T3ThemeDocument = {
  version: 1;
  id: string;
  name: string;
  appearance: ThemeAppearance;
  colors: ThemeColorOverrides;
  variants?: Partial<Record<ThemeAppearance, ThemeColorOverrides>>;
  css?: string;
  collection?: ThemeCollection;
  author?: string;
  description?: string;
  seed?: { canvas: string; accent: string };
};

/** Wave 1-3 compatibility: variants remain token maps; variantRoles retains T3 roles. */
export type T3ThemeBridgeDocument = ThemeDocumentV1 & {
  appearance: ThemeAppearance;
  colors: ThemeColorOverrides;
};

export type ThemeDocumentV1 = {
  appearance?: ThemeAppearance;
  colors?: ThemeColorOverrides;
  author?: string;
  description?: string;
  version: 1;
  id: string;
  name: string;
  base: "dark" | "light";
  tokens: Record<string, string>;
  css?: string;
  /** Optional opposite-appearance token overrides so one theme can support both light and dark. */
  variants?: Partial<Record<"dark" | "light", Record<string, string>>>;
  /** Optional 61-role T3 Code color map for lossless editing and export. */
  roles?: Partial<Record<string, string>>;
  variantRoles?: Partial<Record<"dark" | "light", Partial<Record<string, string>>>>;
  /** Optional seed colors used by the OKLCH palette generator. */
  seed?: { canvas: string; accent: string };
  /** Optional extension/collection provenance (e.g. OpenVSX or curated group). */
  collection?: { id: string; label: string };
  /** "app" applies CSS app-wide via T3-style remote-fetch sanitizer; default ("chat") uses chat-only scoping. */
  cssScope?: "chat" | "app";
};

export type ThemeValidationError = { path: string; message: string };
export type ThemeDocumentResult =
  | { ok: true; doc: ThemeDocumentV1 }
  | { ok: false; errors: ThemeValidationError[] };
export type ThemeColor = [red: number, green: number, blue: number, alpha: number];

/** Only colour declarations in index.css's two palette roots. RGB companions are derived, never authored. */
export const THEME_TOKEN_ALLOWLIST: ReadonlySet<string> = new Set([
  "--surface-hairline", "--surface-highlight",
  "--background", "--foreground", "--card", "--panel", "--card-foreground", "--popover", "--popover-foreground",
  "--primary", "--primary-foreground", "--secondary", "--secondary-foreground", "--muted", "--muted-foreground",
  "--accent", "--surface-hover", "--accent-foreground", "--destructive", "--destructive-foreground",
  "--border", "--input", "--ring",
  "--sidebar", "--sidebar-foreground", "--sidebar-primary", "--sidebar-primary-foreground",
  "--sidebar-accent", "--sidebar-accent-foreground", "--sidebar-border", "--sidebar-ring",
  "--worktree-sidebar", "--worktree-sidebar-foreground", "--worktree-sidebar-accent",
  "--worktree-sidebar-accent-foreground", "--worktree-sidebar-border", "--worktree-sidebar-ring",
  "--terminal", "--terminal-divider",
  ...["working", "warning", "success", "idle"].flatMap((status) =>
    ["", "-solid", "-container", "-border", "-on-container"].map((suffix) => `--status-${status}${suffix}`)),
  ...["screen", "surface", "surface-raised", "surface-hover", "user-bubble", "foreground",
    "foreground-secondary", "foreground-tertiary", "border", "primary", "primary-foreground", "link", "code",
    "danger", "row-hover", "composer-panel", "composer-surface", "composer-border", "header", "header-border"]
    .map((token) => `--chat-${token}`),
]);

const NUMBER = /^[+-]?(?:\d+\.?\d*|\.\d+)(?:e[+-]?\d+)?$/i;
const clamp = (value: number, max = 1) => Math.min(max, Math.max(0, value));

function numeric(value: string, percentScale: number): number | null {
  const percentage = value.endsWith("%");
  const text = percentage ? value.slice(0, -1) : value;
  if (!NUMBER.test(text)) return null;
  const result = Number(text) * (percentage ? percentScale / 100 : 1);
  return Number.isFinite(result) ? result : null;
}

function hue(value: string): number | null {
  const match = /^(.*?)(deg|grad|rad|turn)?$/.exec(value);
  if (!match || !NUMBER.test(match[1])) return null;
  const degrees = Number(match[1]) * ({ deg: 1, grad: .9, rad: 180 / Math.PI, turn: 360 }[match[2] ?? "deg"] ?? 1);
  return Number.isFinite(degrees) ? ((degrees % 360) + 360) % 360 : null;
}

// CSS Color 4 conversion uses D50 Lab adapted to D65, then linear sRGB.
const NAMED_COLORS: Record<string, number[]> = {
	aliceblue: [240, 248, 255],
	antiquewhite: [250, 235, 215],
	aqua: [0, 255, 255],
	aquamarine: [127, 255, 212],
	azure: [240, 255, 255],
	beige: [245, 245, 220],
	bisque: [255, 228, 196],
	black: [0, 0, 0],
	blanchedalmond: [255, 235, 205],
	blue: [0, 0, 255],
	blueviolet: [138, 43, 226],
	brown: [165, 42, 42],
	burlywood: [222, 184, 135],
	cadetblue: [95, 158, 160],
	chartreuse: [127, 255, 0],
	chocolate: [210, 105, 30],
	coral: [255, 127, 80],
	cornflowerblue: [100, 149, 237],
	cornsilk: [255, 248, 220],
	crimson: [220, 20, 60],
	cyan: [0, 255, 255],
	darkblue: [0, 0, 139],
	darkcyan: [0, 139, 139],
	darkgoldenrod: [184, 134, 11],
	darkgray: [169, 169, 169],
	darkgreen: [0, 100, 0],
	darkgrey: [169, 169, 169],
	darkkhaki: [189, 183, 107],
	darkmagenta: [139, 0, 139],
	darkolivegreen: [85, 107, 47],
	darkorange: [255, 140, 0],
	darkorchid: [153, 50, 204],
	darkred: [139, 0, 0],
	darksalmon: [233, 150, 122],
	darkseagreen: [143, 188, 143],
	darkslateblue: [72, 61, 139],
	darkslategray: [47, 79, 79],
	darkslategrey: [47, 79, 79],
	darkturquoise: [0, 206, 209],
	darkviolet: [148, 0, 211],
	deeppink: [255, 20, 147],
	deepskyblue: [0, 191, 255],
	dimgray: [105, 105, 105],
	dimgrey: [105, 105, 105],
	dodgerblue: [30, 144, 255],
	firebrick: [178, 34, 34],
	floralwhite: [255, 250, 240],
	forestgreen: [34, 139, 34],
	fuchsia: [255, 0, 255],
	gainsboro: [220, 220, 220],
	ghostwhite: [248, 248, 255],
	gold: [255, 215, 0],
	goldenrod: [218, 165, 32],
	gray: [128, 128, 128],
	green: [0, 128, 0],
	greenyellow: [173, 255, 47],
	grey: [128, 128, 128],
	honeydew: [240, 255, 240],
	hotpink: [255, 105, 180],
	indianred: [205, 92, 92],
	indigo: [75, 0, 130],
	ivory: [255, 255, 240],
	khaki: [240, 230, 140],
	lavender: [230, 230, 250],
	lavenderblush: [255, 240, 245],
	lawngreen: [124, 252, 0],
	lemonchiffon: [255, 250, 205],
	lightblue: [173, 216, 230],
	lightcoral: [240, 128, 128],
	lightcyan: [224, 255, 255],
	lightgoldenrodyellow: [250, 250, 210],
	lightgray: [211, 211, 211],
	lightgreen: [144, 238, 144],
	lightgrey: [211, 211, 211],
	lightpink: [255, 182, 193],
	lightsalmon: [255, 160, 122],
	lightseagreen: [32, 178, 170],
	lightskyblue: [135, 206, 250],
	lightslategray: [119, 136, 153],
	lightslategrey: [119, 136, 153],
	lightsteelblue: [176, 196, 222],
	lightyellow: [255, 255, 224],
	lime: [0, 255, 0],
	limegreen: [50, 205, 50],
	linen: [250, 240, 230],
	magenta: [255, 0, 255],
	maroon: [128, 0, 0],
	mediumaquamarine: [102, 205, 170],
	mediumblue: [0, 0, 205],
	mediumorchid: [186, 85, 211],
	mediumpurple: [147, 112, 219],
	mediumseagreen: [60, 179, 113],
	mediumslateblue: [123, 104, 238],
	mediumspringgreen: [0, 250, 154],
	mediumturquoise: [72, 209, 204],
	mediumvioletred: [199, 21, 133],
	midnightblue: [25, 25, 112],
	mintcream: [245, 255, 250],
	mistyrose: [255, 228, 225],
	moccasin: [255, 228, 181],
	navajowhite: [255, 222, 173],
	navy: [0, 0, 128],
	oldlace: [253, 245, 230],
	olive: [128, 128, 0],
	olivedrab: [107, 142, 35],
	orange: [255, 165, 0],
	orangered: [255, 69, 0],
	orchid: [218, 112, 214],
	palegoldenrod: [238, 232, 170],
	palegreen: [152, 251, 152],
	paleturquoise: [175, 238, 238],
	palevioletred: [219, 112, 147],
	papayawhip: [255, 239, 213],
	peachpuff: [255, 218, 185],
	peru: [205, 133, 63],
	pink: [255, 192, 203],
	plum: [221, 160, 221],
	powderblue: [176, 224, 230],
	purple: [128, 0, 128],
	rebeccapurple: [102, 51, 153],
	red: [255, 0, 0],
	rosybrown: [188, 143, 143],
	royalblue: [65, 105, 225],
	saddlebrown: [139, 69, 19],
	salmon: [250, 128, 114],
	sandybrown: [244, 164, 96],
	seagreen: [46, 139, 87],
	seashell: [255, 245, 238],
	sienna: [160, 82, 45],
	silver: [192, 192, 192],
	skyblue: [135, 206, 235],
	slateblue: [106, 90, 205],
	slategray: [112, 128, 144],
	slategrey: [112, 128, 144],
	snow: [255, 250, 250],
	springgreen: [0, 255, 127],
	steelblue: [70, 130, 180],
	tan: [210, 180, 140],
	teal: [0, 128, 128],
	thistle: [216, 191, 216],
	tomato: [255, 99, 71],
	turquoise: [64, 224, 208],
	violet: [238, 130, 238],
	wheat: [245, 222, 179],
	white: [255, 255, 255],
	whitesmoke: [245, 245, 245],
	yellow: [255, 255, 0],
	yellowgreen: [154, 205, 50],
};
const decode = (c: number) => Math.abs(c) <= .04045 ? c / 12.92 : Math.sign(c) * ((Math.abs(c) + .055) / 1.055) ** 2.4;
const encode = (c: number) => Math.abs(c) <= .0031308 ? c * 12.92 : Math.sign(c) * (1.055 * Math.abs(c) ** (1 / 2.4) - .055);
const matrix = (m: number[][], v: number[]) => m.map(row => row.reduce((sum, c, i) => sum + c * v[i], 0));

/** Unclipped sRGB channels preserve wide-gamut color for canonical OKLCH conversion. */
export function parseThemeColorUnclipped(raw: string): ThemeColor | null {
  const value = raw.trim().toLowerCase();
  if (value === "transparent") return [0, 0, 0, 0];
  if (Object.prototype.hasOwnProperty.call(NAMED_COLORS, value)) return [...NAMED_COLORS[value], 1] as ThemeColor;
  if (/^#(?:[\da-f]{3,4}|[\da-f]{6}|[\da-f]{8})$/.test(value)) {
    let hex = value.slice(1);
    if (hex.length <= 4) hex = [...hex].map(c => c + c).join("");
    return [parseInt(hex.slice(0, 2), 16), parseInt(hex.slice(2, 4), 16), parseInt(hex.slice(4, 6), 16), hex.length === 8 ? parseInt(hex.slice(6), 16) / 255 : 1];
  }
  const match = /^(rgb|rgba|hsl|hsla|hwb|lab|lch|oklab|oklch|color)\(([^()]*)\)$/.exec(value);
  if (!match) return null;
  const [, kind, body] = match;
  let channels: string[];
  let alphaText: string | undefined;
  if (body.includes(",")) {
    if (!["rgb", "rgba", "hsl", "hsla"].includes(kind) || body.includes("/")) return null;
    const parts = body.split(",").map(p => p.trim());
    if ((parts.length !== 3 && parts.length !== 4) || parts.includes("none")) return null;
    channels = parts.slice(0, 3); alphaText = parts[3];
    if (kind.startsWith("rgb") && channels.some(c => c.endsWith("%")) && !channels.every(c => c.endsWith("%"))) return null;
  } else {
    const parts = body.split("/");
    if (parts.length > 2) return null;
    channels = parts[0].trim().split(/\s+/); alphaText = parts[1]?.trim();
    if (alphaText === "") return null;
  }
  const space = kind === "color" ? channels.shift() : undefined;
  if (channels.length !== 3) return null;
  const alpha = alphaText === undefined ? 1 : alphaText === "none" ? 0 : numeric(alphaText, 1);
  if (alpha === null) return null;
  channels = channels.map(c => c === "none" ? "0" : c);
  let rgb: number[];
  if (kind.startsWith("rgb")) {
    const v = channels.map(c => numeric(c, 255));
    if (v.some(c => c === null)) return null;
    rgb = (v as number[]).map(c => clamp(c, 255));
  } else if (kind.startsWith("hsl") || kind === "hwb") {
    const h = hue(channels[0]);
    if (h === null || !channels.slice(1).every(c => c.endsWith("%") || c === "0")) return null;
    const v = channels.slice(1).map(c => numeric(c, 1));
    if (v.some(c => c === null)) return null;
    const [x, y] = (v as number[]).map(c => clamp(c));
    const pure = [0, 8, 4].map(offset => { const k = (offset + h / 30) % 12; return .5 - .5 * Math.max(-1, Math.min(k - 3, 9 - k, 1)); });
    rgb = kind === "hwb" ? pure.map(c => 255 * (x + y >= 1 ? x / (x + y) : c * (1 - x - y) + x))
      : pure.map(c => 255 * (y + (2 * c - 1) * x * Math.min(y, 1 - y)));
  } else if (kind === "color") {
    if (space !== "srgb" && space !== "display-p3") return null;
    const v = channels.map(c => numeric(c, 1));
    if (v.some(c => c === null)) return null;
    rgb = space === "srgb" ? (v as number[]).map(c => c * 255)
      : matrix([[1.2249401763, -.2249401763, 0], [-.0420569547, 1.0420569547, 0], [-.0196375546, -.0786360456, 1.0982736002]], (v as number[]).map(decode)).map(c => encode(c) * 255);
  } else {
    const ok = kind.startsWith("ok");
    const polar = kind.endsWith("lch");
    const L = numeric(channels[0], ok ? 1 : 100);
    const c1 = numeric(channels[1], ok ? .4 : polar ? 150 : 125);
    const c2 = polar ? hue(channels[2]) : numeric(channels[2], ok ? .4 : 125);
    if (L === null || c1 === null || c2 === null) return null;
    const a = polar ? Math.max(0, c1) * Math.cos(c2 * Math.PI / 180) : c1;
    const b = polar ? Math.max(0, c1) * Math.sin(c2 * Math.PI / 180) : c2;
    let linear: number[];
    if (ok) {
      const l = clamp(L);
      linear = matrix([[4.0767416621, -3.3077115913, .2309699292], [-1.2684380046, 2.6097574011, -.3413193965], [-.0041960863, -.7034186147, 1.707614701]], [(l + .3963377774*a + .2158037573*b)**3, (l - .1055613458*a - .0638541728*b)**3, (l - .0894841775*a - 1.291485548*b)**3]);
    } else {
      const fy = (clamp(L, 100) + 16) / 116;
      const f = (t: number) => t > 6/29 ? t**3 : 3*(6/29)**2*(t - 4/29);
      const xyz50 = [f(fy + a/500)*.9642956764, f(fy), f(fy - b/200)*.8251046025];
      const xyz65 = matrix([[.9554734215, -.0230984549, .0632592432], [-.0283697093, 1.0099953981, .0210414412], [.0123140149, -.0205076493, 1.3303659262]], xyz50);
      linear = matrix([[3.2409699419, -1.5373831776, -.4986107603], [-.9692436363, 1.8759675015, .0415550574], [.0556300797, -.2039769589, 1.0569715142]], xyz65);
    }
    rgb = linear.map(c => encode(c) * 255);
  }
  if (!rgb.every(Number.isFinite)) return null;
  return [...rgb, clamp(alpha)] as ThemeColor;
}

export function parseThemeColor(raw: string): ThemeColor | null {
  const color = parseThemeColorUnclipped(raw);
  return color ? [Math.round(clamp(color[0], 255)), Math.round(clamp(color[1], 255)), Math.round(clamp(color[2], 255)), color[3]] : null;
}

/** Validates untrusted JSON values atomically: no throwing or dropping invalid fields. CSS scoping belongs to the applier. */
export function parseThemeDocument(raw: unknown): ThemeDocumentResult {
  if (raw && typeof raw === "object" && "appearance" in raw) {
    // Curated bridges may use reserved ids; only user-published parsing forbids them.
    const source = raw as Record<string, unknown>;
    const canonical = "tokens" in source ? { ...source, variants: source.variantRoles } : source;
    const result = parseT3ThemeFile(canonical, { allowReservedId: true });
    return result.ok ? { ok: true, doc: result.doc } : result;
  }
  return parseLegacyThemeDocument(raw);
}

export function parseLegacyThemeDocument(raw: unknown): ThemeDocumentResult {
  const errors: ThemeValidationError[] = [];
  const error = (path: string, message: string) => { errors.push({ path, message }); };
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) {
    return { ok: false, errors: [{ path: "$", message: "Expected a theme document object." }] };
  }
  const source = raw as Record<string, unknown>;
  const knownFields = new Set([
    "version", "id", "name", "base", "tokens", "css",
    "variants", "roles", "variantRoles", "seed", "collection", "cssScope",
  ]);
  for (const key of Object.keys(source)) {
    if (!knownFields.has(key)) error(key, "Unknown theme document field.");
  }
  if (source.version !== 1) error("version", "Expected theme document version 1.");
  if (typeof source.id !== "string" || !/^[a-z0-9][a-z0-9-]{1,63}$/.test(source.id)) error("id", "Use 2-64 lowercase letters, digits or hyphens, starting with a letter or digit.");
  if (typeof source.name !== "string" || source.name.trim().length < 2 || source.name.length > 64) error("name", "Expected a nonblank name of at most 64 characters.");
  if (source.base !== "dark" && source.base !== "light") error("base", "Expected dark or light.");
  const tokens: Record<string, string> = {};
  if (!source.tokens || typeof source.tokens !== "object" || Array.isArray(source.tokens)) error("tokens", "Expected a colour token object.");
  else {
    const entries = Object.entries(source.tokens);
    if (entries.length > 200) error("tokens", "At most 200 token entries are allowed.");
    for (const [key, value] of entries) {
      if (!THEME_TOKEN_ALLOWLIST.has(key)) {
        error(`tokens.${key}`, key.endsWith("-rgb")
          ? "RGB companions are derived from their colour token and are not authorable."
          : "Only allowlisted colour tokens are authorable; radius, timing and numeric tokens are not allowed.");
      } else {
        const parsed = typeof value === "string" ? parseThemeColor(value) : null;
        if (!parsed) error(`tokens.${key}`, "Expected a hex, rgb()/rgba(), hsl()/hsla() or oklch() colour; references and other values are not allowed.");
        else { tokens[key] = value as string; }
      }
    }
  }
  const cssScope = source.cssScope === "app" || source.cssScope === "chat" ? source.cssScope : undefined;
  if (source.cssScope !== undefined && !cssScope) error("cssScope", 'Expected "chat" or "app".');
  const maxCssBytes = cssScope === "app" ? 100_000 : 32 * 1024;
  if (source.css !== undefined && (typeof source.css !== "string" || new TextEncoder().encode(source.css).length > maxCssBytes)) {
    error("css", cssScope === "app" ? "Expected CSS text of at most 100,000 bytes (UTF-8)." : "Expected CSS text of at most 32 KiB (UTF-8).");
  }
  let variants: Partial<Record<"dark" | "light", Record<string, string>>> | undefined;
  if (source.variants !== undefined) {
    if (!source.variants || typeof source.variants !== "object" || Array.isArray(source.variants)) {
      error("variants", "Expected a variants object.");
    } else {
      variants = {};
      for (const [mode, vTokens] of Object.entries(source.variants as Record<string, unknown>)) {
        if (mode !== "dark" && mode !== "light") {
          error(`variants.${mode}`, 'Expected "dark" or "light".');
          continue;
        }
        if (!vTokens || typeof vTokens !== "object" || Array.isArray(vTokens)) {
          error(`variants.${mode}`, "Expected a colour token object.");
          continue;
        }
        const validated: Record<string, string> = {};
        for (const [k, v] of Object.entries(vTokens as Record<string, unknown>)) {
          if (THEME_TOKEN_ALLOWLIST.has(k) && typeof v === "string" && parseThemeColor(v)) {
            validated[k] = v;
          }
        }
        variants[mode] = validated;
      }
    }
  }
  let roles: Partial<Record<string, string>> | undefined;
  if (source.roles !== undefined && source.roles && typeof source.roles === "object" && !Array.isArray(source.roles)) {
    roles = {};
    for (const [k, v] of Object.entries(source.roles as Record<string, unknown>)) {
      if (typeof v === "string" && parseThemeColor(v)) roles[k] = v;
    }
  }
  let variantRoles: Partial<Record<"dark" | "light", Partial<Record<string, string>>>> | undefined;
  if (source.variantRoles !== undefined && source.variantRoles && typeof source.variantRoles === "object" && !Array.isArray(source.variantRoles)) {
    variantRoles = {};
    for (const [mode, vRoles] of Object.entries(source.variantRoles as Record<string, unknown>)) {
      if ((mode === "dark" || mode === "light") && vRoles && typeof vRoles === "object" && !Array.isArray(vRoles)) {
        const cleaned: Partial<Record<string, string>> = {};
        for (const [k, v] of Object.entries(vRoles as Record<string, unknown>)) {
          if (typeof v === "string" && parseThemeColor(v)) cleaned[k] = v;
        }
        variantRoles[mode] = cleaned;
      }
    }
  }
  let seed: { canvas: string; accent: string } | undefined;
  if (source.seed !== undefined && source.seed && typeof source.seed === "object" && !Array.isArray(source.seed)) {
    const s = source.seed as Record<string, unknown>;
    if (typeof s.canvas === "string" && typeof s.accent === "string" && parseThemeColor(s.canvas) && parseThemeColor(s.accent)) {
      seed = { canvas: s.canvas, accent: s.accent };
    }
  }
  let collection: { id: string; label: string } | undefined;
  if (source.collection !== undefined && source.collection && typeof source.collection === "object" && !Array.isArray(source.collection)) {
    const c = source.collection as Record<string, unknown>;
    if (typeof c.id === "string" && typeof c.label === "string") {
      collection = { id: c.id, label: c.label };
    }
  }

  if (errors.length) return { ok: false, errors };
  return { ok: true, doc: {
    version: 1, id: source.id as string, name: source.name as string, base: source.base as "dark" | "light", tokens,
    ...(source.css === undefined ? {} : { css: source.css as string }),
    ...(variants ? { variants } : {}),
    ...(roles ? { roles } : {}),
    ...(variantRoles ? { variantRoles } : {}),
    ...(seed ? { seed } : {}),
    ...(collection ? { collection } : {}),
    ...(cssScope ? { cssScope } : {}),
  } };
}
