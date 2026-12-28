/**
 * Credential redaction for anything a remote client shows or logs: socket URLs, WebSocket close
 * reasons and `Error.message` text. Socket tickets, pairing codes and bearer tokens travel in query
 * strings, fragments, userinfo and headers, so every one of those is removed before display.
 */

/** Query parameter names whose values are credentials, compared case-insensitively. */
const SECRET_QUERY_PARAMS = new Set([
  "token", "ticket", "pin", "code", "key", "access_token", "password", "secret",
  "id_token", "refresh_token", "client_secret", "api_key", "apikey", "sig", "signature",
  "x-amz-signature", "x-amz-security-token",
]);

const REDACTED = "[redacted]";

/** ASCII/C1 controls and Unicode line/bidi separators that could reshape displayed text. */
const UNSAFE_CHARS = /[\u0000-\u001f\u007f-\u009f\u2028\u2029\u202a-\u202e\u2066-\u2069]/g;

const AUTHORIZATION_HEADER = /\bauthorization\s*[:=]\s*(?:(?:bearer|basic|token)\s+)?[^\s,;"']+/gi;
const BEARER_TOKEN = /\bbearer\s+[A-Za-z0-9._~+/=-]+/gi;
const ABSOLUTE_URL = /\b[a-z][a-z0-9+.-]*:\/\/[^\s"'<>]+/gi;
/** A path-like token (`/api/...?...#...`) at the start of the text or after a separator. */
const RELATIVE_PATH = /(^|[\s"'(=])(\/[^\s"'<>]*[?#][^\s"'<>]*)/g;
const SECRET_PARAM = /([?&;]|\b)(token|ticket|pin|code|key|access_token|password|secret)=([^&#\s"']*)/gi;
/** A standalone six-digit run: never inside a longer number (20261210), a word, a path or after a colon. */
const SIX_DIGIT_PIN = /(?<![\w:./#-])\d{6}(?![\w:./-])/g;

const TRAILING_PUNCTUATION = /[).,;:!?\]]+$/;

function stripSecretParams(text: string): string {
  return text.replace(SECRET_PARAM, (_match, separator: string, name: string) => `${separator}${name}=${REDACTED}`);
}

function redactRelative(path: string): string {
  return stripSecretParams(path.split("#")[0]);
}

/**
 * A URL with its fragment, userinfo and credential query parameters removed. Other parameters
 * (`render=grid`, `cols=80`) stay, since they explain a failure without granting access.
 */
export function redactUrl(url: string): string {
  let parsed: URL;
  try {
    parsed = new URL(url);
  } catch {
    return redactRelative(url).replace(/\/\/[^/@\s]*@/, "//");
  }
  parsed.username = "";
  parsed.password = "";
  parsed.hash = "";
  for (const name of [...parsed.searchParams.keys()]) {
    if (SECRET_QUERY_PARAMS.has(name.toLowerCase())) parsed.searchParams.delete(name);
  }
  return parsed.toString();
}

/**
 * Free text (an error message, a close reason, a banner) with every URL redacted, bearer and
 * Authorization values replaced, standalone six-digit codes masked, and controls flattened.
 */
export function redactErrorText(text: string): string {
  return text
    .replace(UNSAFE_CHARS, " ")
    .replace(AUTHORIZATION_HEADER, `Authorization: ${REDACTED}`)
    .replace(BEARER_TOKEN, `Bearer ${REDACTED}`)
    .replace(ABSOLUTE_URL, (match) => {
      const trailing = TRAILING_PUNCTUATION.exec(match)?.[0] ?? "";
      return redactUrl(match.slice(0, match.length - trailing.length)) + trailing;
    })
    .replace(RELATIVE_PATH, (_match, lead: string, path: string) => `${lead}${redactRelative(path)}`)
    .replace(SECRET_PARAM, (_match, separator: string, name: string) => `${separator}${name}=${REDACTED}`)
    .replace(SIX_DIGIT_PIN, REDACTED);
}

/** The redacted message of any thrown value, for display or diagnostics. */
export function redactError(error: unknown): string {
  if (error instanceof Error) return redactErrorText(error.message);
  if (typeof error === "string") return redactErrorText(error);
  if (error && typeof error === "object" && typeof (error as { message?: unknown }).message === "string") {
    return redactErrorText((error as { message: string }).message);
  }
  return redactErrorText(String(error));
}
