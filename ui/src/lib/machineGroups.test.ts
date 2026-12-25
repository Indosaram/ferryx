import { describe, expect, it } from "vitest";
import type { SshHost } from "./sshHosts";
import type { HostEndpoint } from "../state/remoteHostStore";
import { groupMachines, machineNamesMatch, type MachineGroup } from "./machineGroups";

const NOW_MS = Date.UTC(2026, 11, 17);
const DAY_S = 24 * 60 * 60;
const nowS = NOW_MS / 1000;

const paired = (hostId: string, displayName: string, extra: Partial<HostEndpoint> = {}): HostEndpoint => ({
  hostId,
  name: displayName,
  displayName,
  address: "https://relay.ferryx.dev",
  relayOrigin: "https://relay.ferryx.dev",
  machineId: hostId,
  transport: "relay",
  authStatus: "paired",
  grantScope: "machine",
  generation: "1",
  online: true,
  ...extra,
});

const ssh = (id: string, label: string, hostname: string, extra: Partial<SshHost> = {}): SshHost => ({
  id,
  label,
  hostname,
  source: "manual",
  authMethod: "agent",
  ...extra,
});

const shape = (groups: MachineGroup[]) =>
  groups.map((g) => ({ key: g.key, paired: g.paired?.hostId ?? null, aliases: g.sshAliases.map((a) => a.id), stale: g.stale }));

describe("groupMachines", () => {
  it("groups three SSH aliases on one hostname into one machine", () => {
    const groups = groupMachines(
      [],
      [ssh("win", "maho-win", "100.70.1.5"), ssh("scalper", "maho-scalper", "100.70.1.5"), ssh("steam", "maho-steam", " 100.70.1.5 ")],
      { nowMs: NOW_MS },
    );
    expect(shape(groups)).toEqual([{ key: "ssh:win", paired: null, aliases: ["win", "scalper", "steam"], stale: false }]);
  });

  it("keeps two hostnames with the same label as two machines", () => {
    const groups = groupMachines([], [ssh("a", "server", "10.0.0.1"), ssh("b", "server", "10.0.0.2")], { nowMs: NOW_MS });
    expect(shape(groups).map((g) => g.aliases)).toEqual([["a"], ["b"]]);
  });

  it("splits the same hostname on different ports and treats no port as 22", () => {
    const groups = groupMachines(
      [],
      [ssh("a", "a", "box.lan"), ssh("b", "b", "BOX.lan", { port: 22 }), ssh("c", "c", "box.lan", { port: 2222 })],
      { nowMs: NOW_MS },
    );
    expect(shape(groups).map((g) => g.aliases)).toEqual([["a", "b"], ["c"]]);
  });

  it("attaches every alias on the paired machine's IP, including its Tailscale name", () => {
    const groups = groupMachines(
      [paired("host-win", "maho-win"), paired("host-omarchy", "omarchy")],
      [
        ssh("tailscale:w", "maho-win.taila0cef2.ts.net", "100.70.1.5", { source: "tailscale" }),
        ssh("scalper", "maho-scalper", "100.70.1.5"),
        ssh("steam", "maho-steam", "100.70.1.5"),
        ssh("omarchy", "omarchy", "100.91.254.71"),
        ssh("daas", "daas", "100.64.0.9"),
      ],
      { nowMs: NOW_MS },
    );
    expect(shape(groups)).toEqual([
      { key: "ssh:daas", paired: null, aliases: ["daas"], stale: false },
      { key: "host-win", paired: "host-win", aliases: ["tailscale:w", "scalper", "steam"], stale: false },
      { key: "host-omarchy", paired: "host-omarchy", aliases: ["omarchy"], stale: false },
    ]);
  });

  it("follows an explicit sshHostId link and brings that alias's siblings along", () => {
    const groups = groupMachines(
      [paired("host-pro", "Custom Name", { sshHostId: "ssh-macbook-pro" })],
      [ssh("ssh-macbook-pro", "macbook-pro", "100.110.225.110"), ssh("sibling", "work", "100.110.225.110")],
      { nowMs: NOW_MS },
    );
    expect(shape(groups)).toEqual([{ key: "host-pro", paired: "host-pro", aliases: ["ssh-macbook-pro", "sibling"], stale: false }]);
  });

  it("never joins a different-port tunnel on the linked alias's address to the paired machine", () => {
    const tunnels = [ssh("t1", "tunnel-a", "127.0.0.1", { port: 2201 }), ssh("t2", "tunnel-b", "127.0.0.1", { port: 2202 })];
    expect(shape(groupMachines([paired("host-a", "host-a", { sshHostId: "t1" })], tunnels, { nowMs: NOW_MS }))).toEqual([
      { key: "host-a", paired: "host-a", aliases: ["t1"], stale: false },
      { key: "ssh:t2", paired: null, aliases: ["t2"], stale: false },
    ]);
    expect(shape(groupMachines([], tunnels, { nowMs: NOW_MS })).map((g) => g.aliases)).toEqual([["t1"], ["t2"]]);
  });

  it("keeps a different-port alias apart even when the name match links its address", () => {
    const groups = groupMachines(
      [paired("host-dev", "devbox")],
      [ssh("named", "devbox", "127.0.0.1", { port: 2201 }), ssh("same-port", "dev-root", "127.0.0.1", { port: 2201 }), ssh("other", "other", "127.0.0.1", { port: 2202 })],
      { nowMs: NOW_MS },
    );
    expect(shape(groups)).toEqual([
      { key: "host-dev", paired: "host-dev", aliases: ["named", "same-port"], stale: false },
      { key: "ssh:other", paired: null, aliases: ["other"], stale: false },
    ]);
  });

  it("matches an alias through the paired host's published origin IP", () => {
    const groups = groupMachines(
      [paired("host-x", "DESKTOP-ABC", { publishedOrigins: [{ kind: "lan", origin: "http://192.168.1.20:7681", observedAt: 1 }] })],
      [ssh("lan", "gaming-pc", "192.168.1.20")],
      { nowMs: NOW_MS },
    );
    expect(shape(groups)).toEqual([{ key: "host-x", paired: "host-x", aliases: ["lan"], stale: false }]);
  });

  it("never merges paired hosts with each other", () => {
    const groups = groupMachines([paired("a", "maho-win"), paired("b", "maho-win")], [], { nowMs: NOW_MS });
    expect(shape(groups).map((g) => g.key)).toEqual(["a", "b"]);
  });

  it("drops disabled SSH hosts unless asked, and then keeps each one alone", () => {
    const hosts = [
      ssh("on", "maho-win", "100.70.1.5"),
      ssh("off", "maho-old", "100.70.1.5", { disabled: true }),
      ssh("off2", "maho-older", "100.70.1.5", { disabled: true }),
    ];
    const pairedHosts = [paired("host-win", "maho-win", { sshHostId: "off" })];
    expect(shape(groupMachines(pairedHosts, hosts, { nowMs: NOW_MS }))).toEqual([
      { key: "host-win", paired: "host-win", aliases: ["on"], stale: false },
    ]);
    expect(shape(groupMachines(pairedHosts, hosts, { nowMs: NOW_MS, includeDisabledSsh: true }))).toEqual([
      { key: "ssh:off", paired: null, aliases: ["off"], stale: false },
      { key: "ssh:off2", paired: null, aliases: ["off2"], stale: false },
      { key: "host-win", paired: "host-win", aliases: ["on"], stale: false },
    ]);
  });

  it("marks offline paired machines stale after 14 days or when last seen is unknown", () => {
    const pairedHosts = [
      paired("gone", "a-gone", { online: false }),
      paired("recent", "b-recent", { online: false }),
      paired("unknown", "c-unknown", { online: false }),
      paired("live", "d-live", { online: true }),
    ];
    const lastSeenAtByMachineId = new Map([
      ["gone", nowS - 20 * DAY_S],
      ["recent", nowS - 2 * DAY_S],
      ["live", nowS - 30 * DAY_S],
    ]);
    const groups = groupMachines(pairedHosts, [ssh("solo", "e-solo", "10.0.0.9")], { nowMs: NOW_MS, lastSeenAtByMachineId });
    expect(shape(groups).map((g) => [g.key, g.stale])).toEqual([
      ["gone", true],
      ["recent", false],
      ["unknown", true],
      ["live", false],
      ["ssh:solo", false],
    ]);
    const withoutAccount = groupMachines(pairedHosts, [], { nowMs: NOW_MS });
    expect(withoutAccount.filter((g) => g.stale).map((g) => g.key)).toEqual(["gone", "recent", "unknown"]);
  });

  it("sorts by display name and keeps input order for equal names", () => {
    const groups = groupMachines(
      [paired("p-zeta", "zeta"), paired("p-alpha-1", "alpha"), paired("p-alpha-2", "alpha")],
      [ssh("mid", "mid", "10.0.0.3")],
      { nowMs: NOW_MS },
    );
    expect(shape(groups).map((g) => g.key)).toEqual(["p-alpha-1", "p-alpha-2", "ssh:mid", "p-zeta"]);
  });

  it("matches spaced, apostrophe, and possessive macOS names against Tailscale DNS names", () => {
    expect(machineNamesMatch("Indo MacBook Air", "indos-macbook-air.taila0cef2.ts.net")).toBe(true);
    expect(machineNamesMatch("Indo's MacBook Air", "indos-macbook-air.taila0cef2.ts.net")).toBe(true);
    expect(machineNamesMatch("Indo MacBook Air", "indo-macbook-air.local")).toBe(true);
    expect(machineNamesMatch("box", "boxs")).toBe(false);
    expect(machineNamesMatch("maho-win", "maho-mac")).toBe(false);

    const groups = groupMachines(
      [paired("host-air", "Indo MacBook Air")],
      [
        ssh("tailscale:air", "indos-macbook-air.taila0cef2.ts.net", "100.90.254.115", { source: "tailscale" }),
        ssh("ssh-air", "air", "100.90.254.115", { source: "config" }),
      ],
      { nowMs: NOW_MS },
    );
    expect(shape(groups)).toEqual([
      { key: "host-air", paired: "host-air", aliases: ["tailscale:air", "ssh-air"], stale: false },
    ]);
  });

  it("merges SSH hosts by observed paired host addresses and excludes unprovisioned Tailscale peers", () => {
    const groups = groupMachines(
      [paired("host-box", "bb0cbcf0d1d3"), paired("host-air", "Indo MacBook Air")],
      [
        ssh("tailscale:air", "indos-macbook-air.taila0cef2.ts.net", "100.90.254.115", { source: "tailscale" }),
        ssh("ssh-air-manual", "my-air", "100.90.254.115", { source: "manual" }),
        ssh("ssh-box", "instabox", "100.95.52.109", { source: "config" }),
        ssh("tailscale:dots", "dots", "100.74.232.69", { source: "tailscale" }),
        ssh("ssh-local", "this-mac", "100.78.73.127", { source: "config" }),
        ssh("ssh-omarchy", "omarchy", "100.91.254.71", { source: "config" }),
      ],
      {
        nowMs: NOW_MS,
        pairedAddressesByHostId: new Map([["host-box", ["100.95.52.109"]]]),
        localAddresses: ["100.78.73.127"],
        isUnprovisionedSsh: (host) => host.source === "tailscale",
      },
    );
    expect(shape(groups)).toEqual([
      { key: "host-box", paired: "host-box", aliases: ["ssh-box"], stale: false },
      { key: "host-air", paired: "host-air", aliases: ["ssh-air-manual"], stale: false },
      { key: "ssh:ssh-omarchy", paired: null, aliases: ["ssh-omarchy"], stale: false },
    ]);
  });

  it("omits this machine's own SSH entries but keeps machines that only share its name or LAN address", () => {
    const groups = groupMachines(
      [],
      [
        ssh("ssh-self-v4", "a", "100.78.73.127"),
        ssh("ssh-self-v6", "b", "FD7A:115C:A1E0::42"),
        ssh("ssh-self-name", "c", "ubuntu.local"),
        ssh("ssh-same-label", "ubuntu", "10.0.0.9"),
        ssh("ssh-same-lan", "vm", "192.168.1.10"),
      ],
      {
        nowMs: NOW_MS,
        localAddresses: ["100.78.73.127", "fd7a:115c:a1e0::42", "192.168.1.10"],
        localHostNames: ["ubuntu"],
      },
    );
    expect(shape(groups).map((group) => group.key)).toEqual(["ssh:ssh-same-label", "ssh:ssh-same-lan"]);
  });

  it("does not merge a custom-port SSH target into a paired host by IP alone", () => {
    const groups = groupMachines(
      [paired("host-box", "bb0cbcf0d1d3")],
      [
        ssh("ssh-host", "instabox", "100.95.52.109"),
        ssh("ssh-container", "dev-container", "100.95.52.109", { port: 2222 }),
      ],
      {
        nowMs: NOW_MS,
        pairedAddressesByHostId: new Map([["host-box", ["100.95.52.109"]]]),
      },
    );
    expect(shape(groups)).toEqual([
      { key: "host-box", paired: "host-box", aliases: ["ssh-host"], stale: false },
      { key: "ssh:ssh-container", paired: null, aliases: ["ssh-container"], stale: false },
    ]);
  });
});
