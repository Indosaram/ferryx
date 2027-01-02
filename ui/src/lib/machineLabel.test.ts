import { describe, expect, it } from "vitest";

import { isOpaqueMachineId, machineDisplayLabel, relayHostMachineId, resolveHostDisplayLabel } from "./machineLabel";

describe("machineDisplayLabel", () => {
  it("keeps a real machine name", () => {
    expect(machineDisplayLabel({ machineId: "ec3006e7717e", displayName: "muse-secure-vm", platform: "linux" })).toBe(
      "muse-secure-vm",
    );
  });

  it("never shows a machine id as its name, falling back to its kind and a short id", () => {
    expect(machineDisplayLabel({ machineId: "bb0cbcf0d1d3", displayName: "bb0cbcf0d1d3", platform: "linux" })).toBe(
      "Linux computer bb0c",
    );
    expect(machineDisplayLabel({ machineId: "ec3006e7717e", displayName: "", platform: "darwin" })).toBe("Mac ec30");
    expect(machineDisplayLabel({ machineId: "b6d83697c045", displayName: null })).toBe("Computer b6d8");
  });
});

describe("isOpaqueMachineId", () => {
  it("tells raw ids and relay keys from names", () => {
    expect(isOpaqueMachineId("ec3006e7717e")).toBe(true);
    expect(isOpaqueMachineId("7e0e383d-3528-4466-acb3-d7263f47963c")).toBe(true);
    expect(isOpaqueMachineId("unmapped:https://relay.ferryx.dev/host/144b31e7")).toBe(true);
    expect(isOpaqueMachineId("Indo MacBook Air")).toBe(false);
    expect(isOpaqueMachineId("host-9")).toBe(false);
  });
});

describe("relayHostMachineId", () => {
  it("parses relay URLs with ports, paths, query/fragment, unmapped prefix, and trims blank segments", () => {
    expect(relayHostMachineId("https://relay.ferryx.dev:8443/host/abc-123/?x=1#y")).toBe("abc-123");
    expect(relayHostMachineId("unmapped:https://relay.ferryx.dev/host/144b31e7")).toBe("144b31e7");
    expect(relayHostMachineId("https://relay.ferryx.dev/host/mac%20mini")).toBe("mac mini");
    expect(relayHostMachineId("https://relay.ferryx.dev/host/%20")).toBeNull();
    expect(relayHostMachineId("https://relay.ferryx.dev/host/%ZZ")).toBeNull();
  });
});

describe("resolveHostDisplayLabel", () => {
  const relayHostId = "https://relay.ferryx.dev/host/79b83fa8-5857-4934-9f20-ea220eb946f9";
  const shiftedRelayHostId = "https://relay-kr.ferryx.dev/host/79b83fa8-5857-4934-9f20-ea220eb946f9";

  it("prefers readable session hostLabel and skips opaque or echoed machineId fallbacks", () => {
    expect(
      resolveHostDisplayLabel(relayHostId, {
        sessions: [{ hostId: relayHostId, hostLabel: "Studio Mac" }],
      }),
    ).toBe("Studio Mac");

    expect(
      resolveHostDisplayLabel(shiftedRelayHostId, {
        sessions: [{ hostId: relayHostId, hostLabel: relayHostId }],
        remoteHosts: {
          [relayHostId]: {
            hostId: relayHostId,
            machineId: "79b83fa8-5857-4934-9f20-ea220eb946f9",
            displayName: "",
            name: "Mac Studio",
          },
        },
      }),
    ).toBe("Mac Studio");

    // Non-opaque short machine id echoed as session.hostLabel yields to remoteHosts display name.
    expect(
      resolveHostDisplayLabel("https://relay.ferryx.dev/host/m1", {
        sessions: [{ hostId: "https://relay.ferryx.dev/host/m1", hostLabel: "m1" }],
        remoteHosts: {
          "https://relay.ferryx.dev/host/m1": {
            hostId: "https://relay.ferryx.dev/host/m1",
            name: "Mac Studio",
          },
        },
      }),
    ).toBe("Mac Studio");
  });

  it("handles empty/URL-valued host.machineId, UUID casing, bare UUID inputs, and Object.prototype keys safely", () => {
    expect(
      resolveHostDisplayLabel(shiftedRelayHostId.toUpperCase(), {
        remoteHosts: {
          [relayHostId]: {
            hostId: relayHostId,
            machineId: "",
            displayName: "Mac Studio",
          },
        },
      }),
    ).toBe("Mac Studio");

    expect(
      resolveHostDisplayLabel(shiftedRelayHostId, {
        remoteHosts: {
          [relayHostId]: {
            hostId: relayHostId,
            machineId: relayHostId,
            name: "Legacy Studio",
          },
        },
      }),
    ).toBe("Legacy Studio");

    expect(
      resolveHostDisplayLabel("79b83fa8-5857-4934-9f20-ea220eb946f9", {
        sessions: [{ hostId: relayHostId, hostLabel: "Studio Mac" }],
      }),
    ).toBe("Studio Mac");

    expect(resolveHostDisplayLabel("constructor", { remoteHosts: {} })).toBe("constructor");
    expect(resolveHostDisplayLabel("__proto__", { remoteHosts: {} })).toBe("__proto__");
  });

  it("resolves SSH host labels (including ssh: prefix) and safely falls back for unlisted or malformed URLs", () => {
    expect(
      resolveHostDisplayLabel("ssh-build", {
        sshHosts: [{ id: "ssh-build", label: "Build Box" }],
      }),
    ).toBe("Build Box");

    expect(
      resolveHostDisplayLabel("ssh:ssh-build", {
        sshHosts: [{ id: "ssh-build", label: "Build Box" }],
      }),
    ).toBe("Build Box");

    expect(
      resolveHostDisplayLabel("https://relay.ferryx.dev/host/abcdef12-0000-4000-8000-000000000000", {}),
    ).toBe("Computer abcd");

    expect(resolveHostDisplayLabel("https://relay.ferryx.dev", {})).toBe("Computer");
    expect(resolveHostDisplayLabel("https://relay.ferryx.dev/host/%ZZ", {})).toBe("Computer");
    expect(resolveHostDisplayLabel("unmapped:https://relay.ferryx.dev/host/abcdef12", {})).toBe("Computer abcd");
    expect(resolveHostDisplayLabel("   ", {})).toBe("");
    expect(resolveHostDisplayLabel("mac", {})).toBe("mac");
  });
});
