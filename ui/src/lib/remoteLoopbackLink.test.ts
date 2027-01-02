import { describe, expect, it } from "vitest";

import {
  parseRemoteLoopbackUrl,
  rewriteLoopbackUrlForLocalPort,
} from "./remoteLoopbackLink";

describe("remoteLoopbackUrl", () => {
  it("parses localhost, *.localhost, 127.0.0.1, [::1], 0.0.0.0, and [::]", () => {
    const localhost = parseRemoteLoopbackUrl("http://localhost:5173/dashboard?tab=1#top");
    expect(localhost).toEqual({
      originalUrl: "http://localhost:5173/dashboard?tab=1#top",
      remoteUrl: "http://localhost:5173/dashboard?tab=1#top",
      protocol: "http:",
      hostname: "localhost",
      targetLoopbackHost: "127.0.0.1",
      allowIpv6Fallback: true,
      sshRemoteHost: "localhost",
      displayHost: "localhost",
      port: 5173,
      suffix: "/dashboard?tab=1#top",
      isWildcardBind: false,
      isSubdomainLocalhost: false,
      hasNonRootPath: true,
    });

    const sub = parseRemoteLoopbackUrl("https://app.localhost:8443/");
    expect(sub).toMatchObject({
      protocol: "https:",
      hostname: "app.localhost",
      targetLoopbackHost: "127.0.0.1",
      allowIpv6Fallback: true,
      sshRemoteHost: "localhost",
      displayHost: "app.localhost",
      port: 8443,
      isSubdomainLocalhost: true,
      hasNonRootPath: false,
    });

    const ipv4 = parseRemoteLoopbackUrl("http://127.0.0.1:3000");
    expect(ipv4).toMatchObject({
      targetLoopbackHost: "127.0.0.1",
      allowIpv6Fallback: false,
      sshRemoteHost: "127.0.0.1",
      displayHost: "127.0.0.1",
      port: 3000,
      hasNonRootPath: false,
    });

    const ipv6 = parseRemoteLoopbackUrl("http://[::1]:4000/api");
    expect(ipv6).toMatchObject({
      targetLoopbackHost: "::1",
      allowIpv6Fallback: false,
      sshRemoteHost: "::1",
      displayHost: "[::1]",
      port: 4000,
      hasNonRootPath: true,
    });

    const wildcardV4 = parseRemoteLoopbackUrl("http://0.0.0.0:8000/health");
    expect(wildcardV4).toMatchObject({
      remoteUrl: "http://127.0.0.1:8000/health",
      targetLoopbackHost: "127.0.0.1",
      allowIpv6Fallback: false,
      sshRemoteHost: "127.0.0.1",
      displayHost: "127.0.0.1",
      isWildcardBind: true,
      port: 8000,
    });

    const wildcardV6 = parseRemoteLoopbackUrl("http://[::]:3000/");
    expect(wildcardV6).toMatchObject({
      remoteUrl: "http://[::1]:3000/",
      targetLoopbackHost: "::1",
      allowIpv6Fallback: false,
      sshRemoteHost: "::1",
      displayHost: "[::1]",
      isWildcardBind: true,
      port: 3000,
    });

    const defaultPorts = parseRemoteLoopbackUrl("https://localhost");
    expect(defaultPorts?.port).toBe(443);
    expect(parseRemoteLoopbackUrl("http://localhost")?.port).toBe(80);
  });

  it("rejects non-http schemes, embedded credentials, non-loopback hosts, and malformed URLs", () => {
    for (const bad of [
      "file:///localhost/index.html",
      "mailto:user@localhost",
      "http://user:pass@localhost:3000/",
      "https://notlocalhost.example.com:3000/",
      "https://localhost.example.com/",
      "http://10.0.0.1:3000/",
      "http://169.254.169.254/latest/meta-data",
      "http://127.0.0.2:3000/",
      "not a url",
      "",
    ]) {
      expect(parseRemoteLoopbackUrl(bad), `should reject ${bad}`).toBeNull();
    }
  });

  it("rewrites loopback URLs for a forwarded local port on 127.0.0.1", () => {
    const parsedLocal = parseRemoteLoopbackUrl("http://localhost:5173/app?a=1#h")!;
    expect(rewriteLoopbackUrlForLocalPort(parsedLocal, 54321)).toBe(
      "http://localhost:54321/app?a=1#h",
    );

    const parsedSub = parseRemoteLoopbackUrl("http://api.localhost:3000/v1")!;
    expect(rewriteLoopbackUrlForLocalPort(parsedSub, 9000)).toBe(
      "http://api.localhost:9000/v1",
    );

    const parsedV6 = parseRemoteLoopbackUrl("http://[::1]:4000/docs")!;
    expect(rewriteLoopbackUrlForLocalPort(parsedV6, 4000)).toBe(
      "http://127.0.0.1:4000/docs",
    );
  });
});
