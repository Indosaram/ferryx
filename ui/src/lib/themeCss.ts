import { THEME_COLOR_ROLES } from "./themePalettes";

const FETCHES_BY_STRING = /image-set\(|\bsrc\(/i;
// Only CSS whitespace may come first. \s also matches U+00A0, which makes the address relative.
const URL_NOT_LOCAL = /url\((?![ \t\n\f\r]*["']?(?:data:|#))/i;
// Read tokens left to right, as CSS does: a url( or /* inside a string loads nothing, and a quote
// in an unquoted url( or after a backslash is not a string. A quoted url() that is not data: or #id
// keeps `url(` for the check.
const ESCAPE = String.raw`\\(?:(?:[0-9a-fA-F]{6}|[0-9a-fA-F]{1,5}(?![0-9a-fA-F]))(?:\r\n|[\n\r\f])?|\r\n|[^0-9a-fA-F])`;
const STRING = String.raw`"(?:${ESCAPE}|[^"\\\n\r\f])*"|'(?:${ESCAPE}|[^'\\\n\r\f])*'`;
const URL_OR_STRING = String.raw`url\((?![ \t\n\f\r]*["'])([^)]*)|url\([ \t\n\f\r]*(${STRING})|${STRING}|${ESCAPE}`;
const CSS_TOKENS = new RegExp(String.raw`\/\*[\s\S]*?\*\/|${URL_OR_STRING}`, "gi");

/**
 * The code with its strings and comments removed, keeping `url(` where a quoted url() can load a
 * file. A declaration value keeps a comment that holds an escape. In a stylesheet an unquoted url()
 * is judged by its address too.
 */
function withoutStrings(code: string, stylesheet: boolean): string {
  return code.replace(CSS_TOKENS, (token, address?: string, urlString?: string) => {
    const url = stylesheet ? (address ?? urlString) : urlString;
    if (url !== undefined) {
      return /^[ \t\n\f\r]*["']?(?:data:|#)/i.test(url) ? "" : "url(";
    }
    if (token.startsWith("/*")) {
      if (stylesheet) return "";
      return token.includes("\\") ? token : " ";
    }
    return /^["']/.test(token) ? "" : token;
  });
}

function fetchesOutsideStrings(code: string): boolean {
  return FETCHES_BY_STRING.test(code) || URL_NOT_LOCAL.test(code);
}

/**
 * Whether one declaration value can load a remote file. Clients drop those declarations.
 * Values with var() can keep escapes that spell `var` or `url`. Refuse escapes that survive
 * removing plain strings and local quoted url() values.
 */
export function themeCssValueFetches(value: string): boolean {
  const code = withoutStrings(value, false);
  return code.includes("\\") || fetchesOutsideStrings(code);
}

const WHITESPACE = String.raw`[ \t\n\f\r]`;
const NAME_ESCAPE = String.raw`\\(?:[0-9a-fA-F]{1,6}(?:\r\n|${WHITESPACE})?|[^\n\r\f0-9a-fA-F])`;
const NAME = String.raw`(?:${NAME_ESCAPE}|[-\w\u0080-\uffff])+`;
const BLOCK_TOKENS = new RegExp(
  String.raw`\/\*[\s\S]*?(?:\*\/|$)|${STRING}|(${NAME})(\()?|[()[\]{};]`,
  "g",
);
// An unquoted url() is one token: quotes, comments and brackets inside it are part of the address.
const UNQUOTED_URL = new RegExp(String.raw`(?!${WHITESPACE}*["'])(?:${NAME_ESCAPE}|[^)])*\)?`, "y");
const NAME_ESCAPES = new RegExp(
  String.raw`\\(?:([0-9a-fA-F]{1,6})(?:\r\n|${WHITESPACE})?|([^]))`,
  "g",
);
const CLOSERS: Record<string, string> = { "(": ")", "[": "]", "{": "}" };

const isUrlFunction = (name: string) =>
  name
    .replace(NAME_ESCAPES, (_, hex?: string, char?: string) =>
      hex ? String.fromCodePoint(Math.min(Number.parseInt(hex, 16), 0x10ffff)) : (char ?? ""),
    )
    .toLowerCase() === "url";

/**
 * The CSS without the declarations that `drop` refuses, asked only for text that could load a
 * remote file. A browser hides a var() shorthand's text once a later declaration overrides one of
 * its longhands, so only the source has it. Brackets are tracked as the CSS parser does; an unsure
 * split is left out, so one candidate can hold several declarations or rules.
 */
export function themeCssWithoutDeclarations(
  css: string,
  drop: (candidate: string) => boolean,
): string {
  let kept = "";
  const open: string[] = [];
  let start = 0;
  const cut = (end: number) => {
    const text = css.slice(start, end);
    const candidate = text.includes("\\") || fetchesOutsideStrings(text);
    kept += (candidate && drop(text) ? "" : text) + css.slice(end, end + 1);
    start = end + 1;
  };
  BLOCK_TOKENS.lastIndex = 0;
  for (let match = BLOCK_TOKENS.exec(css); match; match = BLOCK_TOKENS.exec(css)) {
    const [token, name, paren] = match;
    if (name !== undefined) {
      if (!paren) continue;
      UNQUOTED_URL.lastIndex = BLOCK_TOKENS.lastIndex;
      const url = isUrlFunction(name) && UNQUOTED_URL.test(css);
      if (url) BLOCK_TOKENS.lastIndex = UNQUOTED_URL.lastIndex;
      else open.push(")");
    } else if (token in CLOSERS && (token !== "{" || open.length > 0)) {
      open.push(CLOSERS[token] ?? "");
    } else if (token === open.at(-1)) {
      open.pop();
    } else if (open.length === 0 && (token === ";" || token === "{" || token === "}")) {
      cut(match.index);
    }
  }
  cut(css.length);
  return kept;
}

/** A text check for early feedback. CSS escapes can dodge it; the client check is the guard. */
export function themeCssLoadsRemoteFiles(css: string): boolean {
  const code = withoutStrings(css, true);
  return /@import/i.test(code) || fetchesOutsideStrings(code);
}

export const THEME_CSS_HOOKS = [
  { selector: '[data-slot="sidebar"]', styles: "app sidebar" },
  { selector: '[data-slot="sidebar-inner"]', styles: "sidebar content" },
  { selector: "[data-thread-item]", styles: "sidebar thread row" },
  { selector: '[data-slot="project-monogram"]', styles: "project icon" },

  { selector: "[data-chat-header]", styles: "chat header" },
  { selector: '[data-workspace-area="conversation"]', styles: "chat area, behind the messages" },
  { selector: ".messages-timeline-scroll", styles: "messages scroll area" },
  { selector: "[data-timeline-row-kind]", styles: "timeline row" },

  { selector: '[data-message-role="user"]', styles: "user message row" },
  { selector: "[data-user-message-bubble]", styles: "user message bubble" },
  { selector: '[data-message-role="assistant"]', styles: "assistant message row" },
  { selector: ".chat-markdown", styles: "assistant markdown" },
  { selector: ".chat-markdown-codeblock", styles: "markdown code block" },

  { selector: "[data-chat-composer-form]", styles: "chat composer form" },
  { selector: '[data-slot="composer-host"]', styles: "composer surface" },
  { selector: ".composer-tiptap", styles: "composer editor" },
  { selector: "[data-settings-page-scroll]", styles: "settings scroll area" },

  { selector: '[data-slot="button"]', styles: "button" },
  { selector: '[data-slot="input"]', styles: "text input" },
  { selector: '[data-slot="switch"]', styles: "switch" },
  { selector: '[data-slot="select-trigger"]', styles: "select trigger" },
  { selector: '[data-slot="dialog-popup"]', styles: "dialog surface" },
  { selector: '[data-slot="popover-popup"]', styles: "popover surface" },
  { selector: '[data-slot="menu-popup"]', styles: "menu surface" },
] as const;

export const THEME_GUIDE = [
  "Themes restyle Ferryx on desktop and web/mobile.",
  "",
  "Colors: `canvas` and `accent` (hex) derive a full OKLCH palette. `colors` overrides single roles, and `variants.light` or `variants.dark` overrides the opposite appearance. Prefer color roles over CSS.",
  `Roles: ${THEME_COLOR_ROLES.join(", ")}.`,
  "",
  "CSS: `css` applies after the app's styles. Use `.dark` or `:root:not(.dark)` to target one appearance.",
  "It cannot load remote files: no @import, no image-set(), and url() only with data: or #id.",
  "For a background image, place a JPEG, PNG, or WebP file (up to 16 MB) at `<themesDir>/<themeId>.jpg` (or .png, .webp) beside `<themeId>.json`, then reference `var(--theme-background-image)` in CSS.",
  "If an app utility rule is more specific, add `!important`.",
  "",
  "Stable selectors:",
  ...THEME_CSS_HOOKS.map((hook) => `- ${hook.selector}: ${hook.styles}`),
  "",
  'Unsupported T3Code hooks: [data-slot="tooltip-popup"], [data-slot="scroll-area-scrollbar"], [data-slot="scroll-area-thumb"], [data-thread-details-card], and [data-thread-terminal-drawer] have no Ferryx primitive.',
  "Use ::-webkit-scrollbar and ::-webkit-scrollbar-thumb for native scrollbars instead.",
  "Theme CSS is disabled when constructable stylesheets are unavailable.",
  "To undo, select `t3-code` (stock theme), run `ferryx-cli theme set dark` or `ferryx-cli theme clear`, or press Cmd+Option+A / Ctrl+Alt+A.",
].join("\n");

type RuleParent = Pick<CSSStyleSheet, "cssRules" | "deleteRule">;

// @keyframes also has both members, but its deleteRule takes a keyframe selector.
const isRuleParent = (rule: CSSRule): rule is CSSRule & RuleParent =>
  "cssRules" in rule && "deleteRule" in rule && !(typeof CSSKeyframesRule !== "undefined" && rule instanceof CSSKeyframesRule);

// A shorthand holding var() leaves its longhands reading "" until substitution.
// item(), not indexing: Chromium's CSSPositionTryDescriptors returns undefined by index.
function pendingLonghands(style: CSSStyleDeclaration): string[] {
  return Array.from({ length: style.length }, (_, index) => style.item(index)).filter(
    (property) => !property.startsWith("--") && style.getPropertyValue(property) === "",
  );
}

/** Every declaration block the browser finds in `text`, parsed apart from the theme sheet. */
function parsedStyles(text: string): CSSStyleDeclaration[] {
  const styles: CSSStyleDeclaration[] = [];
  const collect = (rules: CSSRuleList) => {
    for (const rule of rules) {
      if ("style" in rule && rule.style instanceof CSSStyleDeclaration) styles.push(rule.style);
      if ("cssRules" in rule && rule.cssRules instanceof CSSRuleList) collect(rule.cssRules);
    }
  };
  const sheet = new CSSStyleSheet();
  sheet.replaceSync(text);
  collect(sheet.cssRules);
  return styles;
}

/**
 * Whether a shorthand that `style` leaves pending can fetch. cssText shows its text until a later
 * declaration overrides one of its longhands; `hiddenFetches` says what to make of one that then
 * does not come back from parsing cssText.
 */
function pendingShorthandFetches(style: CSSStyleDeclaration, hiddenFetches: boolean): boolean {
  const pending = pendingLonghands(style);
  if (pending.length === 0) return false;
  const text = style.cssText;
  if (themeCssValueFetches(text)) return true;
  if (!hiddenFetches) return false;
  const shown = new Set(parsedStyles(`x{${text}}`).flatMap(pendingLonghands));
  return pending.some((longhand) => !shown.has(longhand));
}

/**
 * The theme's source without the var() shorthands that can fetch, so that none is left for a later
 * declaration to hide. The browser parses each candidate alone, as rules and as a block, so
 * escapes resolve as they will.
 */
function withoutFetchingShorthands(css: string): string {
  return themeCssWithoutDeclarations(css, (candidate) =>
    [...parsedStyles(candidate), ...parsedStyles(`x{${candidate}}`)].some((style) =>
      pendingShorthandFetches(style, true),
    ),
  );
}

function stripDeclarations(rule: CSSRule): boolean {
  if (!("style" in rule) || !(rule.style instanceof CSSStyleDeclaration)) return false;
  for (let item = rule.style.length - 1; item >= 0; item--) {
    const property = rule.style.item(item);
    if (themeCssValueFetches(rule.style.getPropertyValue(property))) {
      rule.style.removeProperty(property);
    }
  }
  if (pendingShorthandFetches(rule.style, false)) {
    for (const longhand of pendingLonghands(rule.style)) rule.style.removeProperty(longhand);
  }
  return true;
}

/** Keeps only rule shapes it can check, so a new at-rule that fetches is dropped by default. */
function stripFetches(parent: RuleParent): void {
  for (let index = parent.cssRules.length - 1; index >= 0; index--) {
    const rule = parent.cssRules[index];
    if (!rule) continue;
    const hasStyle = stripDeclarations(rule);
    if (typeof CSSKeyframesRule !== "undefined" && rule instanceof CSSKeyframesRule) {
      for (const frame of rule.cssRules) stripDeclarations(frame);
    } else if (isRuleParent(rule)) {
      stripFetches(rule);
    } else if (typeof CSSPropertyRule !== "undefined" && rule instanceof CSSPropertyRule) {
      // A registered property's initial value is used wherever var() reads it.
      if (themeCssValueFetches(rule.initialValue ?? "")) parent.deleteRule(index);
    } else if (
      !hasStyle &&
      !(typeof CSSLayerStatementRule !== "undefined" && rule instanceof CSSLayerStatementRule) &&
      // Names a namespace without loading it. CSSOM refuses to delete one while style rules remain.
      !(typeof CSSNamespaceRule !== "undefined" && rule instanceof CSSNamespaceRule)
    ) {
      parent.deleteRule(index);
    }
  }
}

// Each document owns its sheet; previews in another document cannot reuse stale CSS.
const appliedSheets = new WeakMap<Document, { sheet: CSSStyleSheet; appliedCss: string }>();

export function supportsThemeCss(doc?: Document): boolean {
  const target = doc ?? (typeof document !== "undefined" ? document : undefined);
  return target !== undefined &&
    typeof CSSStyleSheet !== "undefined" &&
    "adoptedStyleSheets" in target &&
    typeof CSSStyleSheet.prototype.replaceSync === "function";
}

export function applyAppThemeCss(css: string | undefined, doc?: Document): void {
  const target = doc ?? (typeof document !== "undefined" ? document : undefined);
  if (!target) return;
  const next = css ?? "";
  if (!supportsThemeCss(target) || !next) {
    clearAppThemeCss(target);
    return;
  }
  const existing = appliedSheets.get(target);
  if (existing?.appliedCss === next) return;
  try {
    // Sanitize while detached: never adopt a partially sanitized sheet.
    const sheet = existing?.sheet ?? new CSSStyleSheet();
    appliedSheets.set(target, { sheet, appliedCss: "" });
    sheet.replaceSync(withoutFetchingShorthands(next));
    stripFetches(sheet);
    if (!existing) target.adoptedStyleSheets = [...target.adoptedStyleSheets, sheet];
    appliedSheets.set(target, { sheet, appliedCss: next });
  } catch {
    // Removing the sheet also resets the cache so identical CSS can retry.
    clearAppThemeCss(target);
  }
}

export function clearAppThemeCss(doc?: Document): void {
  const target = doc ?? (typeof document !== "undefined" ? document : undefined);
  if (!target) return;
  const existing = appliedSheets.get(target);
  if (!existing) return;
  if ("adoptedStyleSheets" in target) {
    target.adoptedStyleSheets = target.adoptedStyleSheets.filter((sheet) => sheet !== existing.sheet);
  }
  appliedSheets.delete(target);
}
