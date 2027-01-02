import { describe, expect, it } from "vitest";

import { buildLocalForwardUrl, parseRemoteLoopbackUrl } from "./remoteLoopbackUrl";

describe("parseRemoteLoopbackUrl", () => {
  it("accepts strictly valid http/https loopback URLs with explicit ports", () => {
    const cases = [
      {
        raw: "http://localhost:3000",
        protocol: "http:",
        host: "localhost",
        remoteHostIp: "127.0.0.1",
        port: 3000,
        pathAndQuery: "/",
      },
      {
        raw: "HTTP://LOCALHOST:80/api/health?verbose=1#top",
        protocol: "http:",
        host: "localhost",
        remoteHostIp: "127.0.0.1",
        port: 80,
        pathAndQuery: "/api/health?verbose=1#top",
      },
      {
        raw: "https://127.0.0.1:443/dashboard",
        protocol: "https:",
        host: "127.0.0.1",
        remoteHostIp: "127.0.0.1",
        port: 443,
        pathAndQuery: "/dashboard",
      },
      {
        raw: "http://127.0.0.1:5173/vite?v=2",
        protocol: "http:",
        host: "127.0.0.1",
        remoteHostIp: "127.0.0.1",
        port: 5173,
        pathAndQuery: "/vite?v=2",
      },
      {
        raw: "https://[::1]:8443/secure?a=b#frag",
        protocol: "https:",
        host: "[::1]",
        remoteHostIp: "::1",
        port: 8443,
        pathAndQuery: "/secure?a=b#frag",
      },
      {
        raw: "  http://localhost:65535/max  ",
        protocol: "http:",
        host: "localhost",
        remoteHostIp: "127.0.0.1",
        port: 65535,
        pathAndQuery: "/max",
      },
      {
        raw: "http://127.0.0.1:1/min",
        protocol: "http:",
        host: "127.0.0.1",
        remoteHostIp: "127.0.0.1",
        port: 1,
        pathAndQuery: "/min",
      },
    ] as const;

    for (const c of cases) {
      const parsed = parseRemoteLoopbackUrl(c.raw);
      expect(parsed, c.raw).not.toBeNull();
      expect(parsed?.protocol).toBe(c.protocol);
      expect(parsed?.host).toBe(c.host);
      expect(parsed?.remoteHostIp).toBe(c.remoteHostIp);
      expect(parsed?.port).toBe(c.port);
      expect(parsed?.pathAndQuery).toBe(c.pathAndQuery);
    }
  });

  it("strictly rejects non-loopback hosts, SSRF tricks, userinfo, missing ports, and non-HTTP schemes", () => {
    const rejected = [
      "",
      "   ",
      "http://localhost",
      "https://localhost/app",
      "http://127.0.0.1",
      "http://[::1]",
      "http://localhost:0",
      "http://localhost:65536",
      "http://localhost:080",
      "http://localhost:-1",
      "http://localhost:abc",
      "http://localhost:",
      "http://localhost.evil.com:3000",
      "http://sub.localhost:3000",
      "http://localhost.:3000",
      "http://evil-localhost:3000",
      "http://127.0.0.1@evil.com:3000",
      "http://user@localhost:3000",
      "http://user:pass@127.0.0.1:3000",
      "http://@localhost:3000",
      "http://localhost:3000@evil.com/",
      "http://127.0.0.1\\@evil.com:3000",
      "http://evil.com\\@127.0.0.1:3000",
      "http://127.1:3000",
      "http://127.0.0.2:3000",
      "http://0177.0.0.1:3000",
      "http://0x7f000001:3000",
      "http://2130706433:3000",
      "http://0.0.0.0:3000",
      "http://169.254.169.254:80/latest/meta-data/",
      "http://10.0.0.1:3000",
      "http://example.com:3000",
      "http://[::ffff:127.0.0.1]:3000",
      "http://[0:0:0:0:0:0:0:1]:3000",
      "http://[127.0.0.1]:3000",
      "ws://localhost:3000",
      "wss://localhost:3000",
      "file:///etc/passwd",
      "ftp://localhost:21",
      "javascript:alert(1)",
      "data:text/html,hi",
      "http:/localhost:3000",
      "http:///localhost:3000",
      "http://localhost:3000\r\nInjected: 1",
      "http://localhost:3000/has space",
    ];

    for (const raw of rejected) {
      expect(parseRemoteLoopbackUrl(raw), `expected null for ${JSON.stringify(raw)}`).toBeNull();
    }
  });

  it("rewrites validated URLs onto 127.0.0.1:<localPort> while preserving path, query, and hash", () => {
    const httpParsed = parseRemoteLoopbackUrl("http://localhost:3000/app/index?foo=1#bar")!;
    expect(buildLocalForwardUrl(httpParsed, 49152)).toBe(
      "http://127.0.0.1:49152/app/index?foo=1#bar",
    );

    const httpsParsed = parseRemoteLoopbackUrl("https://[::1]:8443/secure")!;
    expect(buildLocalForwardUrl(httpsParsed, 50123)).toBe("https://127.0.0.1:50123/secure");

    expect(() => buildLocalForwardUrl(httpParsed, 0)).toThrow(RangeError);
    expect(() => buildLocalForwardUrl(httpParsed, 70000)).toThrow(RangeError);
  });
});
