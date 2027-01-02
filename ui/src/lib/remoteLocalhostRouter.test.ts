import { describe, expect, it, vi } from "vitest";

import type { HostEndpoint } from "../state/remoteHostStore";
import { PairedOperationError } from "./pairedDaemonProject";
import { routeRemoteLocalhostLink } from "./remoteLocalhostRouter";
import { parseRemoteLoopbackUrl } from "./remoteLoopbackLink";
import { SshTunnelBridgeError, type TunnelListResponse, type TunnelView } from "./sshTunnels";

function makePairedHost(overrides: Partial<HostEndpoint> = {}): HostEndpoint {
  return {
    hostId: "host-pro",
    machineId: "mach-pro",
    name: "MacBook Pro",
    displayName: "Pro",
    address: "https://relay.example/host/pro",
    transport: "relay",
    authStatus: "paired",
    grantScope: "machine",
    online: true,
    generation: "7",
    ...overrides,
  };
}

function makeTunnelView(overrides: Partial<TunnelView> = {}): TunnelView {
  return {
    specId: "spec-1",
    runtimeId: "rt-1",
    label: "dev:5173",
    hostId: "ssh-1",
    localPort: 5173,
    remoteHost: "localhost",
    remotePort: 5173,
    state: "listening",
    since: 1000,
    attempt: 1,
    failure: null,
    failurePiece: null,
    ...overrides,
  };
}

function makeTunnelList(views: TunnelView[] = [], hostRevision = 3): TunnelListResponse {
  return {
    views,
    definitions: [],
    hostRevisions: [{ hostId: "ssh-1", revision: hostRevision }],
    definitionsRevision: 1,
    storeStatus: { kind: "ok", path: "/tmp/tunnels.json", invalidHosts: [], quarantinedPath: null },
  };
}

describe("routeRemoteLocalhostLink", () => {
  it("opens or reuses a live headless tab on paired hosts in remote-browser mode", async () => {
    const host = makePairedHost();
    const openOrReusePairedTab = vi.fn(async () => ({
      browserId: "headless-42",
      title: "Vite App",
      url: "http://localhost:5173/",
      visible: true,
    }));
    const openRemoteBrowserTab = vi.fn();
    const parsed = parseRemoteLoopbackUrl("http://localhost:5173/")!;

    const outcome = await routeRemoteLocalhostLink(
      {
        url: parsed.originalUrl,
        parsed,
        origin: { kind: "paired", hostId: host.hostId, hostLabel: "Pro" },
        mode: "remote-browser",
        source: "terminal",
      },
      {
        getPairedHost: () => host,
        openOrReusePairedTab,
        openRemoteBrowserTab,
      },
    );

    expect(outcome).toBe("remote-browser");
    expect(openOrReusePairedTab).toHaveBeenCalledWith(host, "http://localhost:5173/");
    expect(openRemoteBrowserTab).toHaveBeenCalledWith("host-pro", "headless-42", "Vite App");
  });

  it("offers install and port-forward fallback when paired host lacks Chromium (CEF)", async () => {
    const host = makePairedHost();
    const notify = { info: vi.fn(), error: vi.fn(), success: vi.fn() };
    const startPairedForward = vi.fn(async () => ({
      forwardId: "fwd-1",
      hostId: host.hostId,
      generation: "7",
      localPort: 5173,
      remoteHost: "127.0.0.1",
      remotePort: 5173,
      fallbackIpv6Loopback: true,
      createdAtMs: 1,
      activeConnections: 0,
    }));
    const openLocalUrl = vi.fn(async () => "builtin" as const);
    const parsed = parseRemoteLoopbackUrl("http://localhost:5173/")!;

    const outcome = await routeRemoteLocalhostLink(
      {
        url: parsed.originalUrl,
        parsed,
        origin: { kind: "paired", hostId: host.hostId, hostLabel: "Pro" },
        mode: "remote-browser",
        source: "chat",
      },
      {
        getPairedHost: () => host,
        openOrReusePairedTab: vi.fn(async () => {
          throw new PairedOperationError("BROWSER_ENGINE_NOT_INSTALLED", false, undefined, { installable: true });
        }),
        openRemoteBrowserTab: vi.fn(),
        startPairedForward,
        stopPairedForward: vi.fn(async () => true),
        openLocalUrl,
        notify,
      },
    );

    expect(outcome).toBe("refused");
    expect(notify.info).toHaveBeenCalledTimes(1);
    const opts = notify.info.mock.calls[0][1];
    expect(opts.action.label).toBe("Install on Pro");
    expect(opts.cancel.label).toBe("Forward port instead");

    // Clicking the fallback action starts paired port forward and opens locally.
    opts.cancel.onClick();
    await vi.waitFor(() => {
      expect(startPairedForward).toHaveBeenCalledWith({
        hostId: "host-pro",
        generation: "7",
        remoteHost: "127.0.0.1",
        remotePort: 5173,
        preferredLocalPort: 5173,
        fallbackIpv6Loopback: true,
      });
      expect(openLocalUrl).toHaveBeenCalledWith("http://localhost:5173/", {
        shiftKey: undefined,
        modifierKey: undefined,
        source: "chat",
      });
    });
  });

  it("falls back automatically to paired port-forward when remote lacks browserHeadlessV1", async () => {
    const host = makePairedHost();
    const startPairedForward = vi.fn(async () => ({
      forwardId: "fwd-2",
      hostId: host.hostId,
      generation: "7",
      localPort: 55123,
      remoteHost: "127.0.0.1",
      remotePort: 3000,
      fallbackIpv6Loopback: true,
      createdAtMs: 1,
      activeConnections: 0,
    }));
    const openLocalUrl = vi.fn(async () => "builtin" as const);
    const notify = { info: vi.fn(), error: vi.fn(), success: vi.fn() };
    const parsed = parseRemoteLoopbackUrl("http://localhost:3000/api")!;

    const outcome = await routeRemoteLocalhostLink(
      {
        url: parsed.originalUrl,
        parsed,
        origin: { kind: "paired", hostId: host.hostId, hostLabel: "Pro" },
        mode: "remote-browser",
        source: "terminal",
      },
      {
        getPairedHost: () => host,
        openOrReusePairedTab: vi.fn(async () => {
          throw new PairedOperationError("UNSUPPORTED_CAPABILITY");
        }),
        openRemoteBrowserTab: vi.fn(),
        startPairedForward,
        stopPairedForward: vi.fn(async () => true),
        openLocalUrl,
        notify,
      },
    );

    expect(outcome).toBe("port-forward");
    expect(openLocalUrl).toHaveBeenCalledWith("http://localhost:55123/api", {
      shiftKey: undefined,
      modifierKey: undefined,
      source: "terminal",
    });
  });

  it("reuses an existing listening SSH tunnel without starting a duplicate", async () => {
    const existing = makeTunnelView({ localPort: 18000, remotePort: 8000, remoteHost: "localhost" });
    const startSshTunnel = vi.fn();
    const openLocalUrl = vi.fn(async () => "builtin" as const);
    const notify = { info: vi.fn(), error: vi.fn(), success: vi.fn() };
    const parsed = parseRemoteLoopbackUrl("http://localhost:8000/docs")!;

    const outcome = await routeRemoteLocalhostLink(
      {
        url: parsed.originalUrl,
        parsed,
        origin: { kind: "ssh", hostId: "ssh-1", hostLabel: "Dev Box" },
        mode: "port-forward",
        source: "terminal",
      },
      {
        openRemoteBrowserTab: vi.fn(),
        listSshTunnels: vi.fn(async () => makeTunnelList([existing])),
        startSshTunnel,
        stopSshTunnel: vi.fn(async () => ({ stopped: true })),
        openLocalUrl,
        notify,
      },
    );

    expect(outcome).toBe("port-forward");
    expect(startSshTunnel).not.toHaveBeenCalled();
    expect(openLocalUrl).toHaveBeenCalledWith("http://localhost:18000/docs", {
      shiftKey: undefined,
      modifierKey: undefined,
      source: "terminal",
    });
  });

  it("stops a failed SSH port_in_use runtime before retrying with an ephemeral local port", async () => {
    const failedView = makeTunnelView({
      runtimeId: "rt-failed",
      state: "failed",
      failure: "port_in_use",
      localPort: 5173,
      remotePort: 5173,
    });
    const listeningView = makeTunnelView({
      runtimeId: "rt-ok",
      state: "listening",
      localPort: 61234,
      remotePort: 5173,
    });
    const startSshTunnel = vi
      .fn()
      .mockResolvedValueOnce({ view: failedView, acceptedRevision: 3 })
      .mockResolvedValueOnce({ view: listeningView, acceptedRevision: 3 });
    const stopSshTunnel = vi.fn(async () => ({ stopped: true }));
    const openLocalUrl = vi.fn(async () => "builtin" as const);
    const notify = { info: vi.fn(), error: vi.fn(), success: vi.fn() };
    const parsed = parseRemoteLoopbackUrl("http://localhost:5173/")!;

    const outcome = await routeRemoteLocalhostLink(
      {
        url: parsed.originalUrl,
        parsed,
        origin: { kind: "ssh", hostId: "ssh-1", hostLabel: "Dev Box" },
        mode: "port-forward",
        source: "terminal",
      },
      {
        openRemoteBrowserTab: vi.fn(),
        listSshTunnels: vi.fn(async () => makeTunnelList([])),
        startSshTunnel,
        stopSshTunnel,
        openLocalUrl,
        notify,
      },
    );

    expect(outcome).toBe("port-forward");
    expect(stopSshTunnel).toHaveBeenCalledWith("rt-failed");
    expect(startSshTunnel).toHaveBeenNthCalledWith(1, expect.objectContaining({
      spec: expect.objectContaining({ localPort: 5173, remoteHost: "localhost", remotePort: 5173 }),
    }));
    expect(startSshTunnel).toHaveBeenNthCalledWith(2, expect.objectContaining({
      spec: expect.objectContaining({ localPort: null, remoteHost: "localhost", remotePort: 5173 }),
    }));
    expect(openLocalUrl).toHaveBeenCalledWith("http://localhost:61234/", expect.any(Object));
  });

  it("handles host_revision_stale retry and rejected port_in_use bridge errors", async () => {
    const listeningView = makeTunnelView({ runtimeId: "rt-ephemeral", localPort: 59999, remotePort: 8080 });
    const listSshTunnels = vi
      .fn()
      .mockResolvedValueOnce(makeTunnelList([], 1))
      .mockResolvedValueOnce(makeTunnelList([], 2));
    const startSshTunnel = vi
      .fn()
      .mockRejectedValueOnce(
        new SshTunnelBridgeError("CONFLICT", "stale", { reason: "host_revision_stale" }),
      )
      .mockRejectedValueOnce(
        new SshTunnelBridgeError("CONFLICT", "in use", { failureCode: "port_in_use" }),
      )
      .mockResolvedValueOnce({ view: listeningView, acceptedRevision: 2 });
    const openLocalUrl = vi.fn(async () => "builtin" as const);
    const notify = { info: vi.fn(), error: vi.fn(), success: vi.fn() };
    const parsed = parseRemoteLoopbackUrl("http://[::1]:8080/app")!;

    const outcome = await routeRemoteLocalhostLink(
      {
        url: parsed.originalUrl,
        parsed,
        origin: { kind: "ssh", hostId: "ssh-1", hostLabel: "Dev Box" },
        mode: "port-forward",
        source: "chat",
      },
      {
        openRemoteBrowserTab: vi.fn(),
        listSshTunnels,
        startSshTunnel,
        stopSshTunnel: vi.fn(async () => ({ stopped: true })),
        openLocalUrl,
        notify,
      },
    );

    expect(outcome).toBe("port-forward");
    expect(listSshTunnels).toHaveBeenCalledTimes(2);
    expect(startSshTunnel).toHaveBeenLastCalledWith(
      expect.objectContaining({
        hostRevision: 2,
        spec: expect.objectContaining({ localPort: null, remoteHost: "::1", remotePort: 8080 }),
      }),
    );
    expect(openLocalUrl).toHaveBeenCalledWith("http://127.0.0.1:59999/app", expect.any(Object));
  });

  it("reports a typed failure message on Windows unsupported_platform SSH tunnels", async () => {
    const notify = { info: vi.fn(), error: vi.fn(), success: vi.fn() };
    const parsed = parseRemoteLoopbackUrl("http://localhost:8000")!;

    const outcome = await routeRemoteLocalhostLink(
      {
        url: parsed.originalUrl,
        parsed,
        origin: { kind: "ssh", hostId: "ssh-1", hostLabel: "Dev Box" },
        mode: "port-forward",
        source: "terminal",
      },
      {
        openRemoteBrowserTab: vi.fn(),
        listSshTunnels: vi.fn(async () => makeTunnelList([])),
        startSshTunnel: vi.fn(async () => ({
          view: makeTunnelView({ state: "failed", failure: "unsupported_platform" }),
          acceptedRevision: 3,
        })),
        stopSshTunnel: vi.fn(async () => ({ stopped: false })),
        openLocalUrl: vi.fn(async () => "builtin" as const),
        notify,
      },
    );

    expect(outcome).toBe("refused");
    expect(notify.error).toHaveBeenCalledWith("This platform cannot forward ports.");
  });

  it("does not reuse an IPv6-only ::1 SSH tunnel for an explicit IPv4 127.0.0.1 URL and omits Stop for saved tunnels", async () => {
    const ipv6Only = makeTunnelView({
      runtimeId: "rt-v6",
      localPort: 18080,
      remoteHost: "::1",
      remotePort: 3000,
    });
    const startedV4 = makeTunnelView({
      runtimeId: "rt-v4",
      localPort: 3000,
      remoteHost: "127.0.0.1",
      remotePort: 3000,
    });
    const startSshTunnel = vi.fn(async () => ({ view: startedV4, acceptedRevision: 3 }));
    const openLocalUrl = vi.fn(async () => "builtin" as const);
    const notify = { info: vi.fn(), error: vi.fn(), success: vi.fn() };
    const parsedV4 = parseRemoteLoopbackUrl("http://127.0.0.1:3000/")!;

    await expect(
      routeRemoteLocalhostLink(
        {
          url: parsedV4.originalUrl,
          parsed: parsedV4,
          origin: { kind: "ssh", hostId: "ssh-1", hostLabel: "Dev Box" },
          mode: "port-forward",
          source: "terminal",
        },
        {
          openRemoteBrowserTab: vi.fn(),
          listSshTunnels: vi.fn(async () => makeTunnelList([ipv6Only])),
          startSshTunnel,
          stopSshTunnel: vi.fn(async () => ({ stopped: true })),
          openLocalUrl,
          notify,
        },
      ),
    ).resolves.toBe("port-forward");
    expect(startSshTunnel).toHaveBeenCalledTimes(1);

    // Reusing a user-saved tunnel definition omits the destructive Stop action from the toast.
    notify.info.mockClear();
    const savedView = makeTunnelView({
      specId: "def-saved-1",
      runtimeId: "rt-saved",
      localPort: 19000,
      remoteHost: "127.0.0.1",
      remotePort: 3000,
    });
    const listWithDef = makeTunnelList([savedView]);
    listWithDef.definitions.push({
      hostId: "ssh-1",
      specs: [
        {
          id: "def-saved-1",
          label: "Dev",
          localPort: 19000,
          remoteHost: "127.0.0.1",
          remotePort: 3000,
          enabled: true,
        },
      ],
    });
    await expect(
      routeRemoteLocalhostLink(
        {
          url: parsedV4.originalUrl,
          parsed: parsedV4,
          origin: { kind: "ssh", hostId: "ssh-1", hostLabel: "Dev Box" },
          mode: "port-forward",
          source: "terminal",
        },
        {
          openRemoteBrowserTab: vi.fn(),
          listSshTunnels: vi.fn(async () => listWithDef),
          startSshTunnel: vi.fn(),
          stopSshTunnel: vi.fn(async () => ({ stopped: true })),
          openLocalUrl,
          notify,
        },
      ),
    ).resolves.toBe("port-forward");
    expect(notify.info).toHaveBeenCalledWith(
      expect.stringContaining("19000"),
      expect.objectContaining({ action: undefined }),
    );
  });
});
