import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { setEffectiveProjects } from "./effectiveProjects";
import {
  forwardAndOpenRemoteLocalhostUrl,
  getAutoForwardLocalhost,
  registerSplitBrowserForwardOpener,
  remoteLocalhostForwardStore,
  resolveRemoteSessionTarget,
  setAutoForwardLocalhost,
  stopAndClearRemoteLocalhostForward,
} from "./remoteLocalhostForward";
import { REMOTE_AUTO_FORWARD_LOCALHOST_STORAGE_KEY } from "./storageKeys";
import type { RemoteLocalhostForwardInfo } from "./tauri";

function makeForward(overrides: Partial<RemoteLocalhostForwardInfo> = {}): RemoteLocalhostForwardInfo {
  return {
    forwardId: "ssh:rt-1",
    hostKind: "ssh",
    hostId: "ssh-host-1",
    remoteHost: "127.0.0.1",
    remotePort: 3000,
    localHost: "127.0.0.1",
    localPort: 49200,
    localUrl: "http://127.0.0.1:49200/app",
    originalUrl: "http://localhost:3000/app",
    state: "listening",
    ephemeral: true,
    ownerSessionIds: ["backend-1"],
    reused: false,
    ...overrides,
  };
}

describe("remoteLocalhostForward", () => {
  beforeEach(() => {
    localStorage.clear();
    remoteLocalhostForwardStore.resetForTest();
    setEffectiveProjects(null);
  });

  afterEach(() => {
    setEffectiveProjects(null);
    remoteLocalhostForwardStore.resetForTest();
  });

  it("persists per-host ferryx.remote.autoForwardLocalhost settings independently", () => {
    expect(REMOTE_AUTO_FORWARD_LOCALHOST_STORAGE_KEY).toBe("ferryx.remote.autoForwardLocalhost");
    expect(getAutoForwardLocalhost("ssh-host-a")).toBe(false);

    setAutoForwardLocalhost("ssh-host-a", true);
    expect(getAutoForwardLocalhost("ssh-host-a")).toBe(true);
    expect(getAutoForwardLocalhost("paired-host-b")).toBe(false);

    setAutoForwardLocalhost("paired-host-b", true);
    expect(JSON.parse(localStorage.getItem(REMOTE_AUTO_FORWARD_LOCALHOST_STORAGE_KEY)!)).toEqual({
      "ssh-host-a": true,
      "paired-host-b": true,
    });

    setAutoForwardLocalhost("ssh-host-a", false);
    expect(getAutoForwardLocalhost("ssh-host-a")).toBe(false);
    expect(getAutoForwardLocalhost("paired-host-b")).toBe(true);
  });

  it("resolves SSH and paired-host sessions into remote targets and returns null for local sessions", () => {
    setEffectiveProjects([
      {
        workspaceId: "ssh:abc",
        repoRoot: "/srv/app",
        gitRoot: "/srv/app",
        target: { kind: "ssh", hostId: "box-ssh" },
      },
      {
        workspaceId: "daemon:xyz",
        remoteWorkspaceId: "remote-xyz",
        repoRoot: "/home/dev/app",
        gitRoot: "/home/dev/app",
        target: { kind: "pairedDaemon", hostId: "https://relay.test/host/m1" },
      },
    ]);

    expect(
      resolveRemoteSessionTarget({ id: "s1", backendSessionId: "b1", workspaceId: "local-ws" }),
    ).toBeNull();

    const sshTarget = resolveRemoteSessionTarget({
      id: "s-ssh",
      backendSessionId: "backend-ssh",
      workspaceId: "ssh:abc",
    });
    expect(sshTarget).toEqual({
      hostKind: "ssh",
      hostId: "box-ssh",
      hostSettingKey: "box-ssh",
      workspaceId: "ssh:abc",
      sessionId: "backend-ssh",
      sessionKeys: ["s-ssh", "backend-ssh"],
    });

    const pairedTarget = resolveRemoteSessionTarget({
      id: "s-paired",
      backendSessionId: "daemon-session:99",
      workspaceId: "daemon:xyz",
    });
    expect(pairedTarget).toEqual({
      hostKind: "paired",
      hostId: "https://relay.test/host/m1",
      hostSettingKey: "https://relay.test/host/m1",
      workspaceId: "daemon:xyz",
      sessionId: "daemon-session:99",
      sessionKeys: ["s-paired", "daemon-session:99"],
    });
  });

  it("forwards a valid loopback URL, records the active forward, and opens the rewritten URL in a split CEF tab", async () => {
    const splitOpener = vi.fn(async () => undefined);
    const unregister = registerSplitBrowserForwardOpener(splitOpener);
    try {
      const openForwardFn = vi.fn(async () =>
        makeForward({
          forwardId: "paired:fwd-1",
          hostKind: "paired",
          hostId: "host-p1",
          remotePort: 5173,
          localPort: 55123,
          localUrl: "http://127.0.0.1:55123/dashboard?tab=1",
          ownerSessionIds: ["daemon-session:1"],
        }),
      );

      const info = await forwardAndOpenRemoteLocalhostUrl({
        url: "http://localhost:5173/dashboard?tab=1",
        target: {
          hostKind: "paired",
          hostId: "host-p1",
          hostSettingKey: "host-p1",
          workspaceId: "daemon:ws1",
          sessionId: "daemon-session:1",
          sessionKeys: ["sess-ui-1", "daemon-session:1"],
        },
        tabId: "tab-1",
        leafId: "leaf-1",
        openForwardFn,
      });

      expect(openForwardFn).toHaveBeenCalledWith({
        hostKind: "paired",
        hostId: "host-p1",
        workspaceId: "daemon:ws1",
        url: "http://localhost:5173/dashboard?tab=1",
        sessionId: "daemon-session:1",
      });
      expect(splitOpener).toHaveBeenCalledWith({
        url: "http://127.0.0.1:55123/dashboard?tab=1",
        tabId: "tab-1",
        leafId: "leaf-1",
      });
      expect(remoteLocalhostForwardStore.getVisibleForPane("leaf-1", ["sess-ui-1"])).toEqual([info]);
    } finally {
      unregister();
    }
  });

  it("rejects non-loopback or SSRF URLs before calling IPC", async () => {
    const openForwardFn = vi.fn();
    await expect(
      forwardAndOpenRemoteLocalhostUrl({
        url: "http://localhost.evil.com:3000/steal",
        target: {
          hostKind: "ssh",
          hostId: "h1",
          hostSettingKey: "h1",
          workspaceId: "ssh:1",
          sessionId: "s1",
          sessionKeys: ["s1"],
        },
        openForwardFn,
      }),
    ).rejects.toThrow(/localhost/i);
    expect(openForwardFn).not.toHaveBeenCalled();
  });

  it("supports dismissing chips without stopping, re-surfacing on reopen, stopping via IPC, and session reaping", async () => {
    const fwd = makeForward({
      forwardId: "ssh:rt-9",
      remotePort: 8000,
      localPort: 50009,
      ownerSessionIds: ["sess-a"],
    });
    remoteLocalhostForwardStore.record(fwd, ["sess-a"]);
    expect(remoteLocalhostForwardStore.getVisibleForPane("leaf-1", ["sess-a"])).toHaveLength(1);

    // Dismiss hides chip for leaf-1 only, keeping the forward active in store.
    remoteLocalhostForwardStore.dismiss("leaf-1", fwd.forwardId);
    expect(remoteLocalhostForwardStore.getVisibleForPane("leaf-1", ["sess-a"])).toHaveLength(0);
    expect(remoteLocalhostForwardStore.getAll()).toHaveLength(1);

    // Re-recording surfaces the chip again.
    remoteLocalhostForwardStore.record(fwd, ["sess-a", "sess-b"]);
    expect(remoteLocalhostForwardStore.getVisibleForPane("leaf-1", ["sess-a"])).toHaveLength(1);

    // Reaping sess-a keeps the forward alive because sess-b still owns it.
    remoteLocalhostForwardStore.reapSession("sess-a");
    expect(remoteLocalhostForwardStore.getVisibleForPane("leaf-1", ["sess-b"])).toHaveLength(1);

    // Explicit stop invokes IPC and clears the store.
    const stopFn = vi.fn(async () => true);
    await expect(stopAndClearRemoteLocalhostForward(fwd, stopFn)).resolves.toBe(true);
    expect(stopFn).toHaveBeenCalledWith("ssh:rt-9", "ssh");
    expect(remoteLocalhostForwardStore.getAll()).toHaveLength(0);
  });
});
