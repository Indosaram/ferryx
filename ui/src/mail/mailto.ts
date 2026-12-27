/** Maximum allowed `mailto:` URL size in UTF-8 bytes (64 KiB). */
export const MAILTO_MAX_BYTES = 64 * 1024;

export interface MailtoDraft {
  readonly to: readonly string[];
  readonly cc: readonly string[];
  readonly bcc: readonly string[];
  readonly subject: string;
  readonly body: string;
}

const utf8Encoder = new TextEncoder();

function decodeMailtoComponent(value: string): string | null {
  try {
    return decodeURIComponent(value);
  } catch {
    return null;
  }
}

// eslint-disable-next-line no-control-regex
const CONTROL_CHARS = /[\u0000-\u001f\u007f]+/;

/** Entries carrying control characters (CR/LF header injection) are dropped. */
function splitAddresses(raw: string): string[] {
  return raw
    .split(",")
    .map((entry) => entry.trim())
    .filter((entry) => entry.length > 0 && !CONTROL_CHARS.test(entry));
}

/** A subject is one header line. */
function singleLine(value: string): string {
  return value.split(CONTROL_CHARS).join(" ").trim();
}

/**
 * Parses a `mailto:` URL into a bounded draft.
 *
 * - Refuses URLs larger than 64 KiB (UTF-8).
 * - Parses only `to` (path + `to=`), `cc`, `bcc`, `subject`, and `body`.
 * - Ignores attachment parameters (`attach`, `attachment`, etc.) and any other unknown fields.
 * - Never lets CR/LF or other control characters into a header field; `+` stays literal.
 * - Returns `null` for non-`mailto:` URLs or percent-encoding that is malformed or not UTF-8.
 */
export function parseMailtoUrl(raw: string): MailtoDraft | null {
  const trimmed = raw.trim();
  if (!/^mailto:/i.test(trimmed)) return null;
  if (utf8Encoder.encode(trimmed).length > MAILTO_MAX_BYTES) return null;

  const withoutScheme = trimmed.slice("mailto:".length);
  const queryIndex = withoutScheme.indexOf("?");
  const rawPath = queryIndex === -1 ? withoutScheme : withoutScheme.slice(0, queryIndex);
  const rawQuery = queryIndex === -1 ? "" : withoutScheme.slice(queryIndex + 1);

  const decodedPath = decodeMailtoComponent(rawPath);
  if (decodedPath === null) return null;

  const to = splitAddresses(decodedPath);
  const cc: string[] = [];
  const bcc: string[] = [];
  let subject = "";
  let body = "";

  if (rawQuery.length > 0) {
    for (const pair of rawQuery.split("&")) {
      if (pair.length === 0) continue;
      const eqIndex = pair.indexOf("=");
      const rawKey = eqIndex === -1 ? pair : pair.slice(0, eqIndex);
      const rawVal = eqIndex === -1 ? "" : pair.slice(eqIndex + 1);

      const decodedKey = decodeMailtoComponent(rawKey);
      const decodedVal = decodeMailtoComponent(rawVal);
      if (decodedKey === null || decodedVal === null) return null;

      switch (decodedKey.toLowerCase()) {
        case "to":
          to.push(...splitAddresses(decodedVal));
          break;
        case "cc":
          cc.push(...splitAddresses(decodedVal));
          break;
        case "bcc":
          bcc.push(...splitAddresses(decodedVal));
          break;
        case "subject":
          subject = singleLine(decodedVal);
          break;
        case "body":
          body = decodedVal.replace(/\r\n?/g, "\n");
          break;
        default:
          // Ignore attachment parameters (attach, attachment, etc.) and unknown fields.
          break;
      }
    }
  }

  return { to, cc, bcc, subject, body };
}
