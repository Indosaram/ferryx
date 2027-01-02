/**
 * Shared, Tauri-free loopback URL parser and rewriter used across Desktop and Mobile/Web
 * to route remote `localhost` dev-server URLs to their owning paired/SSH host instead of
 * the viewer's own machine.
 */

export interface ParsedRemoteLoopback {
  readonly originalUrl: string;
  /** Normalized URL suitable for opening on the remote host itself (0.0.0.0 -> 127.0.0.1, [::] -> [::1]). */
  readonly remoteUrl: string;
  readonly protocol: "http:" | "https:";
  /** Lowercased hostname without trailing dot or IPv6 brackets. */
  readonly hostname: string;
  /** Canonical loopback IP literal for TCP forwarding (zero DNS resolution on the gateway). */
  readonly targetLoopbackHost: "127.0.0.1" | "::1";
  /** True for `localhost` / `*.localhost` so paired TCP forwarding can fall back from 127.0.0.1 to ::1. */
  readonly allowIpv6Fallback: boolean;
  /** Target host passed to OpenSSH `-L` (`localhost` lets OpenSSH dial both IPv4 and IPv6). */
  readonly sshRemoteHost: "localhost" | "127.0.0.1" | "::1";
  /** Hostname to preserve on local rewrite when safe (`localhost`, `app.localhost`, `127.0.0.1`, `[::1]`). */
  readonly displayHost: string;
  readonly port: number;
  /** `pathname + search + hash` preserved verbatim. */
  readonly suffix: string;
  readonly isWildcardBind: boolean;
  readonly isSubdomainLocalhost: boolean;
  readonly hasNonRootPath: boolean;
}

const PORT_MIN = 1;
const PORT_MAX = 65_535;

function stripBrackets(hostname: string): string {
  return hostname.startsWith("[") && hostname.endsWith("]")
    ? hostname.slice(1, -1)
    : hostname;
}

function isSubdomainLocalhostHost(host: string): boolean {
  if (!host.endsWith(".localhost") || host.length <= ".localhost".length) return false;
  const prefix = host.slice(0, -".localhost".length);
  if (!prefix || prefix.startsWith(".") || prefix.endsWith(".") || prefix.includes("..")) return false;
  return /^[a-z0-9-]+(?:\.[a-z0-9-]+)*$/i.test(prefix);
}

/**
 * Classifies an `http(s)://` URL targeting a machine-local loopback or wildcard dev-server
 * bind address (`localhost`, `*.localhost`, `127.0.0.1`, `[::1]`, `0.0.0.0`, `[::]`).
 * Returns `null` for non-http(s) URLs, credentialed URLs, malformed ports, or non-loopback hosts.
 */
export function parseRemoteLoopbackUrl(url: string): ParsedRemoteLoopback | null {
  const trimmed = url.trim();
  if (!trimmed) return null;
  let parsed: URL;
  try {
    parsed = new URL(trimmed);
  } catch {
    return null;
  }
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
  if (parsed.username !== "" || parsed.password !== "") return null;

  const protocol: "http:" | "https:" = parsed.protocol;
  const rawHost = stripBrackets(parsed.hostname.toLowerCase()).replace(/\.$/, "");
  if (!rawHost) return null;

  const isLocalhost = rawHost === "localhost";
  const isSubdomainLocalhost = isSubdomainLocalhostHost(rawHost);
  const isIpv4Loopback = rawHost === "127.0.0.1";
  const isIpv6Loopback = rawHost === "::1";
  const isIpv4Wildcard = rawHost === "0.0.0.0";
  const isIpv6Wildcard = rawHost === "::";

  if (
    !isLocalhost &&
    !isSubdomainLocalhost &&
    !isIpv4Loopback &&
    !isIpv6Loopback &&
    !isIpv4Wildcard &&
    !isIpv6Wildcard
  ) {
    return null;
  }

  const defaultPort = protocol === "https:" ? 443 : 80;
  let port = defaultPort;
  if (parsed.port !== "") {
    if (!/^\d+$/.test(parsed.port)) return null;
    port = Number(parsed.port);
    if (!Number.isInteger(port) || port < PORT_MIN || port > PORT_MAX) return null;
  }

  const isWildcardBind = isIpv4Wildcard || isIpv6Wildcard;
  const targetLoopbackHost: "127.0.0.1" | "::1" =
    isIpv6Loopback || isIpv6Wildcard ? "::1" : "127.0.0.1";
  const allowIpv6Fallback = isLocalhost || isSubdomainLocalhost;
  const sshRemoteHost: "localhost" | "127.0.0.1" | "::1" =
    isLocalhost || isSubdomainLocalhost
      ? "localhost"
      : isIpv6Loopback || isIpv6Wildcard
        ? "::1"
        : "127.0.0.1";
  const displayHost = isIpv4Wildcard
    ? "127.0.0.1"
    : isIpv6Wildcard || isIpv6Loopback
      ? "[::1]"
      : rawHost;

  const suffix = `${parsed.pathname}${parsed.search}${parsed.hash}`;
  const explicitPortSuffix = parsed.port !== "" ? `:${port}` : "";
  const remoteUrl = isWildcardBind
    ? `${protocol}//${displayHost}${explicitPortSuffix}${suffix}`
    : parsed.toString();
  const hasNonRootPath = parsed.pathname !== "/" || parsed.search !== "" || parsed.hash !== "";

  return {
    originalUrl: trimmed,
    remoteUrl,
    protocol,
    hostname: rawHost,
    targetLoopbackHost,
    allowIpv6Fallback,
    sshRemoteHost,
    displayHost,
    port,
    suffix,
    isWildcardBind,
    isSubdomainLocalhost,
    hasNonRootPath,
  };
}

/**
 * Rewrites a parsed remote loopback URL to point at the local `127.0.0.1:<localPort>` forward.
 * Preserves `localhost` / `*.localhost` / `127.0.0.1` for browser Host header compatibility,
 * and maps `[::1]` to `127.0.0.1` since local forwards bind IPv4 loopback.
 */
export function rewriteLoopbackUrlForLocalPort(
  parsed: ParsedRemoteLoopback,
  localPort: number,
): string {
  if (!Number.isInteger(localPort) || localPort < PORT_MIN || localPort > PORT_MAX) {
    throw new Error(`Invalid local port: ${localPort}`);
  }
  const localHost = parsed.displayHost === "[::1]" ? "127.0.0.1" : parsed.displayHost;
  return `${parsed.protocol}//${localHost}:${localPort}${parsed.suffix}`;
}
