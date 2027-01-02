import { afterEach, describe, expect, it } from "vitest";

import { remoteHostStore } from "../state/remoteHostStore";
import { resolveSupervisorLinkOrigin, resolveWorkspaceLinkOrigin } from "./linkOrigin";

afterEach(() => {
  remoteHostStore.reset();
});

describe("linkOrigin", () => {
  it("resolves supervisor origin to local when heldHere or holderMachineId matches hereId", () => {
    expect(
      resolveSupervisorLinkOrigin({ heldHere: true, holderMachineId: "mach-air", hereId: "mach-air" }),
    ).toEqual({ kind: "local" });
    expect(
      resolveSupervisorLinkOrigin({ heldHere: true, holderMachineId: null, heldByLabel: null, hereId: "mach-air" }),
    ).toEqual({ kind: "local" });
    expect(
      resolveSupervisorLinkOrigin({ heldHere: false, holderMachineId: "mach-air", hereId: "mach-air" }),
    ).toEqual({ kind: "local" });
    expect(
      resolveSupervisorLinkOrigin({ heldHere: false, holderMachineId: null, heldByLabel: null, hereId: "mach-air" }),
    ).toEqual({ kind: "local" });
  });

  it("resolves away supervisor bot by machineId to paired host even if local daemon holds its own lease", () => {
    remoteHostStore.setHosts([
      {
        hostId: "host-pro",
        machineId: "mach-pro",
        name: "MacBook Pro",
        displayName: "Pro",
        address: "https://relay.example/host/pro",
        transport: "relay",
        authStatus: "paired",
        grantScope: "machine",
        online: true,
        generation: "2",
      },
    ]);

    expect(
      resolveSupervisorLinkOrigin({
        heldHere: false,
        holderMachineId: "mach-pro",
        heldByLabel: "Pro",
        hereId: "mach-air",
      }),
    ).toEqual({
      kind: "paired",
      hostId: "host-pro",
      hostLabel: "Pro",
    });

    // Away bot switched in BotSwitcher while local daemon also holds its own lease (`heldHere: true`).
    expect(
      resolveSupervisorLinkOrigin({
        heldHere: true,
        holderId: "mach-pro",
        heldByLabel: "Pro",
        hereId: "mach-air",
      }),
    ).toEqual({
      kind: "paired",
      hostId: "host-pro",
      hostLabel: "Pro",
    });

    expect(
      resolveSupervisorLinkOrigin({
        heldHere: false,
        holderMachineId: "mach-missing",
        heldByLabel: "Studio",
        hereId: "mach-air",
      }),
    ).toEqual({
      kind: "unresolved-remote",
      label: "Studio",
    });
  });

  it("fails safe to unresolved-remote for paired proxy sessions or remote workspace ids when host is missing", () => {
    expect(
      resolveWorkspaceLinkOrigin("daemon:abcdef0123456789", "daemon-session:sess-1"),
    ).toEqual({
      kind: "unresolved-remote",
      label: "remote computer",
    });

    expect(resolveWorkspaceLinkOrigin("ssh:missing-host:ws-1")).toEqual({
      kind: "unresolved-remote",
      label: "SSH host",
    });

    expect(resolveWorkspaceLinkOrigin("local-ws")).toEqual({ kind: "local" });
  });
});
