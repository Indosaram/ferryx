import { strings } from "../../strings";

const say = strings.browser;

/** What the computer, or this phone before sending, would not do. */
export type Refusal = Readonly<{ code: string; message: string; remedy: string | null }>;

const COPY: Readonly<Record<string, string>> = {
  LETTERBOX_MARGIN: say.outsidePage,
  BROWSER_INVALID_REFERENCE: say.elementGone,
  PAYLOAD_TOO_LARGE: say.tooMuch,
  KEY_NOT_ALLOWED: say.keyRefused,
  UNSUPPORTED: say.unsupportedInput,
  BROWSER_FORBIDDEN: say.viewOnly,
  BROWSER_URL_SCHEME_DENIED: say.webOnly,
  BROWSER_INVALID_REQUEST: say.badAddress,
  BROWSER_UNAVAILABLE: say.updateComputer,
  INPUT_TOO_OLD: say.updateForInput,
};

export const refusal = (code: string): Refusal => ({ code, message: COPY[code] ?? say.commandFailed, remedy: null });

const field = (value: unknown, name: string): string | null => {
  const found: unknown = typeof value === "object" && value !== null ? Reflect.get(value, name) : null;
  return typeof found === "string" && found !== "" ? found : null;
};
const detailsOf = (error: unknown): unknown => (typeof error === "object" && error !== null ? Reflect.get(error, "details") : null);

export const codeOf = (error: unknown): string | null => field(detailsOf(error), "code") ?? field(error, "code");

/** The raw error goes to the log; the person sees the sentence, the remedy the computer names, and the code. */
export function refusalOf(error: unknown): Refusal {
  const code = codeOf(error);
  console.warn("the browser refused", error);
  return { ...refusal(code ?? "COMMAND_FAILED"), remedy: field(detailsOf(error), "remediation") };
}

/** `super` and the like would reach the browser window of the computer instead of the page. */
const APP_KEYS = new Set(["tabclose", "newtab", "appquit", "commandpalette", "settings", "sidebartoggle", "super", "meta", "alt+f4", "cmd+q", "cmd+w", "cmd+t", "ctrl+w", "ctrl+t"]);
export const keyAllowed = (key: string): boolean => !APP_KEYS.has(key.trim().toLowerCase().replace(/\s+/g, ""));

const MAX_TEXT_BYTES = 16 * 1024;
export const textFits = (text: string): boolean => new TextEncoder().encode(text).length <= MAX_TEXT_BYTES;
