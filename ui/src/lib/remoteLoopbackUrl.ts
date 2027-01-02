/**
 * Strict loopback URL classifier and local-forward URL rewriter for remote
 * (SSH and Noise-IK paired-host) terminal links.
 *
 * Mirrors `ferryx_paired_host::desktop_localhost_forward::parse_remote_loopback_url`
 * on the Rust side so both renderer and backend enforce identical SSRF boundaries.
 */

export type LoopbackHost = "localhost" | "127.0.0.1" | "[::1]";

export interface ParsedRemoteLoopbackUrl {
  readonly protocol: "http:" | "https:";
  /** Normalized host literal: `"localhost"`, `"127.0.0.1"`, or `"[::1]"`. */
  readonly host: LoopbackHost;
  /** Canonical IP literal to dial on the remote machine (`"127.0.0.1"` or `"::1"`). */
  readonly remoteHostIp: "127.0.0.1" | "::1";
  /** Explicit TCP port in `1..=65535`. */
  readonly port: number;
  readonly pathname: string;
  readonly search: string;
  readonly hash: string;
  /** Combined `pathname + search + hash` preserved across local-port rewriting. */
  readonly pathAndQuery: string;
  /** Trimmed original URL string. */
  readonly originalUrl: string;
}

const STRICT_PORT_PATTERN = /^[1-9][0-9]{0,4}$/;
const ASCII_CONTROL_PATTERN = /[\u0000-\u001f\u007f]/;
const ASCII_WHITESPACE_PATTERN = /\s/;

/**
 * Recognizes ONLY `http://` or `https://` URLs targeting `localhost`, `127.0.0.1`,
 * or `[::1]` with an explicit valid port (`1..=65535`).
 *
 * Strictly rejects:
 * - Non-HTTP(S) schemes (`ws:`, `wss:`, `file:`, `ftp:`, `javascript:`, `data:`, etc.)
 * - Missing explicit ports (`http://localhost`, `https://127.0.0.1/app`)
 * - Out-of-range or leading-zero ports (`:0`, `:65536`, `:080`)
 * - Userinfo / `@` SSRF tricks (`http://127.0.0.1@evil.com:3000`, `http://user@localhost:3000`)
 * - Subdomain / suffix spoofing (`http://localhost.evil.com:3000`, `http://sub.localhost:3000`,
 *   `http://localhost.:3000`)
 * - Alternative IP encodings (`127.1`, `127.0.0.2`, `0177.0.0.1`, `0x7f000001`, `2130706433`,
 *   `0.0.0.0`, `[::ffff:127.0.0.1]`, `[0:0:0:0:0:0:0:1]`)
 * - Backslash authority confusion (`http://127.0.0.1\@evil.com:80`)
 * - Control characters or embedded whitespace.
 */
export function parseRemoteLoopbackUrl(raw: string): ParsedRemoteLoopbackUrl | null {
  if (typeof raw !== "string") return null;
  if (ASCII_CONTROL_PATTERN.test(raw)) return null;

  const trimmed = raw.replace(/^ +| +$/g, "");
  if (trimmed.length === 0 || ASCII_WHITESPACE_PATTERN.test(trimmed)) return null;

  let protocol: "http:" | "https:";
  let rest: string;
  if (trimmed.slice(0, 7).toLowerCase() === "http://") {
    protocol = "http:";
    rest = trimmed.slice(7);
  } else if (trimmed.slice(0, 8).toLowerCase() === "https://") {
    protocol = "https:";
    rest = trimmed.slice(8);
  } else {
    return null;
  }

  let authorityEnd = rest.length;
  for (let i = 0; i < rest.length; i += 1) {
    const ch = rest[i];
    if (ch === "/" || ch === "?" || ch === "#") {
      authorityEnd = i;
      break;
    }
  }
  const authority = rest.slice(0, authorityEnd);
  if (authority.length === 0) return null;
  if (authority.includes("\\") || authority.includes("@")) return null;

  let host: LoopbackHost;
  let remoteHostIp: "127.0.0.1" | "::1";
  let portStr: string;

  if (authority.startsWith("[")) {
    const colonIndex = authority.lastIndexOf(":");
    if (colonIndex <= 0) return null;
    const rawHost = authority.slice(0, colonIndex);
    if (rawHost.toLowerCase() !== "[::1]") return null;
    host = "[::1]";
    remoteHostIp = "::1";
    portStr = authority.slice(colonIndex + 1);
  } else {
    const colonIndex = authority.indexOf(":");
    if (colonIndex <= 0 || authority.indexOf(":", colonIndex + 1) !== -1) return null;
    const rawHost = authority.slice(0, colonIndex);
    const lowerHost = rawHost.toLowerCase();
    if (lowerHost === "localhost") {
      host = "localhost";
      remoteHostIp = "127.0.0.1";
    } else if (rawHost === "127.0.0.1") {
      host = "127.0.0.1";
      remoteHostIp = "127.0.0.1";
    } else {
      return null;
    }
    portStr = authority.slice(colonIndex + 1);
  }

  if (!STRICT_PORT_PATTERN.test(portStr)) return null;
  const port = Number(portStr);
  if (!Number.isInteger(port) || port < 1 || port > 65535) return null;

  let parsed: URL;
  try {
    parsed = new URL(trimmed);
  } catch {
    return null;
  }

  if (parsed.protocol !== protocol) return null;
  if (parsed.username !== "" || parsed.password !== "") return null;

  const parsedHost = parsed.hostname.toLowerCase();
  const hostMatches =
    host === "[::1]"
      ? parsedHost === "[::1]" || parsedHost === "::1"
      : parsedHost === host;
  if (!hostMatches) return null;

  // WHATWG `URL.port` strips the default port (`80` for http:, `443` for https:).
  const defaultPort = protocol === "http:" ? 80 : 443;
  const parsedPort = parsed.port === "" ? defaultPort : Number(parsed.port);
  if (parsedPort !== port) return null;

  const pathname = parsed.pathname || "/";
  const search = parsed.search || "";
  const hash = parsed.hash || "";

  return {
    protocol,
    host,
    remoteHostIp,
    port,
    pathname,
    search,
    hash,
    pathAndQuery: `${pathname}${search}${hash}`,
    originalUrl: trimmed,
  };
}

/**
 * Rewrites a validated remote loopback URL to target the local ephemeral listener
 * on `127.0.0.1:<localPort>`, preserving scheme, path, query string, and hash.
 */
export function buildLocalForwardUrl(parsed: ParsedRemoteLoopbackUrl, localPort: number): string {
  if (!Number.isInteger(localPort) || localPort < 1 || localPort > 65535) {
    throw new RangeError(`Invalid local forward port: ${localPort}`);
  }
  const path = parsed.pathAndQuery || "/";
  return `${parsed.protocol}//127.0.0.1:${localPort}${path}`;
}
