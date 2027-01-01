import type { ContinuityPorts } from "../continuity";
import type { createEngine as CreateEngine, Engine, networkOf as NetworkOf } from "../engine";
import { ConnectionError } from "../faults";
import { createLink, type Link } from "../link";
import type { HostMemory, RoutePreferences, Target } from "../types";
import { systemClock } from "../../../../packages/remote-core/src/ports";
import { createComputerList, readContinuity, writeContinuity } from "./accountApi";
import { createAccountOpener } from "./account";
import { loadNative } from "./native";
import { createPairedOpener } from "./paired";
import { standardErrors, type WirePorts } from "./ports";
import type { TunnelCore } from "./tunnels";

const keyOf = (target: Target) => (target.kind === "account" ? `account:${target.machineId}` : `paired:${target.computer.hostId}`);

const hostIdOf = (target: Target) => (target.kind === "account" ? target.machineId : target.computer.hostId);

interface Entry {
  link: Link;
  users: number;
  record: Target;
  /** The token this phone stored itself, which is no new pairing. */
  ownToken?: string;
  renew(next: Target): void;
}

/** Whether the record names another pairing than the one in use. Addresses are learned on the way. */
function isPairedAnew({ record, ownToken }: Entry, next: Target): boolean {
  if (record.kind !== "paired" || next.kind !== "paired") return false;
  const [a, b] = [record.computer, next.computer];
  return (
    (a.deviceToken !== b.deviceToken && b.deviceToken !== ownToken) ||
    a.attachPublicKey !== b.attachPublicKey ||
    a.enrollmentEpoch !== b.enrollmentEpoch ||
    a.relayOrigin !== b.relayOrigin
  );
}

export const createEngine: typeof CreateEngine = ({ access, hosts: stored, network, app, clientBuild }) => {
  const links = new Map<string, Entry>();
  const listeners = new Set<() => void>();
  // On top of `stored` and not a copy of it, which would lose the methods of a class.
  const hosts: HostMemory = Object.assign(Object.create(stored) as HostMemory, {
    replaceToken(hostId: string, previous: string, fresh: string) {
      const entry = links.get(`paired:${hostId}`);
      if (entry) entry.ownToken = fresh;
      return stored.replaceToken(hostId, previous, fresh);
    },
  });
  /** One object per choice, because React compares by identity. */
  const choices = new Map<string, RoutePreferences>();
  const preferencesOf = (hostId: string): RoutePreferences => {
    const now = { transport: hosts.transport(hostId), directPath: hosts.directPath() };
    const known = choices.get(hostId);
    if (known && known.transport === now.transport && known.directPath === now.directPath) return known;
    choices.set(hostId, now);
    return now;
  };
  const openerOf = (target: Target) =>
    target.kind === "account" ? createAccountOpener(target.machineId, ports) : createPairedOpener(target.computer, ports);
  const warn = (message: string) => console.warn(`[connection] ${message}`);

  /**
   * The core makes a new identity when it finds none, and then no paired computer knows this phone
   * any more. So nothing reaches it before the stored one is there.
   */
  const guarded = async <T>(use: (core: TunnelCore) => Promise<T>): Promise<T> => {
    if (access.attachIdentity() !== "ready") throw new ConnectionError("IDENTITY_NOT_READY", "the phone's identity is still being imported");
    return use(loadNative().core);
  };
  const core: TunnelCore = {
    openTunnel: (params, options) => guarded((real) => real.openTunnel(params, options)),
    openTunnelOver: (params, carrier, options) => guarded((real) => real.openTunnelOver(params, carrier, options)),
    probeDirectRoute: (request) => guarded((real) => real.probeDirectRoute(request)),
    attachPublicKey: () => guarded((real) => real.attachPublicKey()),
    forgetMachineKey: (machineId) => guarded((real) => real.forgetMachineKey(machineId)),
  };

  const ports: WirePorts = {
    core,
    clock: systemClock,
    crypto: {
      randomBytes: (length) => loadNative().crypto.randomBytes(length),
      sha1: (data) => loadNative().crypto.sha1(data),
    },
    fetch: standardErrors((url, init) => fetch(url, init)),
    app,
    access,
    hosts,
    computers: (session, signal, fresh) => computers(session, signal, fresh),
    preferences: preferencesOf,
    createPeerConnection: (configuration) => loadNative().createPeerConnection(configuration),
    clientBuild,
    warn,
  };
  const computers = createComputerList(ports);
  const continuity: ContinuityPorts = {
    session: () => access.session(),
    read: (session, signal) => readContinuity(ports, session, signal),
    write: (session, revision, target, signal) => writeContinuity(ports, session, revision, target, signal),
  };

  const engine: Engine = {
    network,
    app,
    access,
    take(target) {
      const key = keyOf(target);
      let entry = links.get(key);
      if (!entry) {
        let open = openerOf(target);
        const link = createLink((signal) => open(signal), target.kind === "account", { clock: ports.clock, network, app, access, random: Math.random, warn });
        entry = {
          link,
          users: 0,
          record: target,
          renew(next) {
            open = openerOf(next);
            link.reroute();
          },
        };
        links.set(key, entry);
      }
      const held = entry;
      const update = (next: Target) => {
        const anew = isPairedAnew(held, next);
        held.record = next;
        if (anew) held.renew(next);
      };
      update(target);
      held.users += 1;
      held.link.want();
      let released = false;
      return {
        link: held.link,
        update,
        release() {
          if (released) return;
          released = true;
          held.users -= 1;
          if (held.users > 0) return;
          held.link.dispose();
          if (links.get(key) === held) links.delete(key);
        },
      };
    },
    preferences: (target) => preferencesOf(hostIdOf(target)),
    setPreferences(target, next) {
      const hostId = hostIdOf(target);
      const before = preferencesOf(hostId);
      if (next.transport !== before.transport) hosts.setTransport(hostId, next.transport);
      if (next.directPath !== before.directPath) hosts.setDirectPath(next.directPath);
      // The direct path is one setting for every computer, the route one for each.
      for (const [key, { link }] of links) if (key === keyOf(target) || next.directPath !== before.directPath) link.reroute();
      for (const listener of [...listeners]) listener();
    },
    subscribe(listener) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
    async forget(machineId) {
      await core.forgetMachineKey(machineId);
    },
    continuity,
    input() {
      const { randomUUID, sha256Hex } = loadNative();
      return { clientInstanceId: randomUUID(), sha256Hex };
    },
    dispose() {
      for (const { link } of links.values()) link.dispose();
      links.clear();
      listeners.clear();
    },
  };
  return engine;
};

export const networkOf: typeof NetworkOf = (module) => {
  let online = true;
  let type: string | undefined;
  const listeners = new Set<(change: { online: boolean; moved: boolean }) => void>();
  const take = (state: { type?: string; isConnected?: boolean }) => {
    const next = state.isConnected !== false;
    const moved = type !== undefined && state.type !== undefined && state.type !== "UNKNOWN" && state.type !== type && next;
    const changed = next !== online || moved;
    online = next;
    // A phone without a network reports no type worth comparing with.
    if (next && state.type !== "UNKNOWN") type = state.type ?? type;
    if (changed) for (const listener of [...listeners]) listener({ online, moved });
  };
  if (module) {
    module.addNetworkStateListener(take);
    module.getNetworkStateAsync().then(take, () => {});
  }
  return {
    online: () => online,
    subscribe(listener) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
  };
};
