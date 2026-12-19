import { describe, expect, it } from "vitest";

import { isOpaqueMachineId, machineDisplayLabel } from "./machineLabel";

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
