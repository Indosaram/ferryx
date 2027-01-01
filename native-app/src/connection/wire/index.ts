import type { ContinuityPorts } from "../continuity";
import type { createEngine as CreateEngine, Engine, networkOf as NetworkOf } from "../engine";
import { ConnectionError } from "../faults";
import { createLink, type Link } from "../link";
import type { Target } from "../types";
import { systemClock } from "../../../../packages/remote-core/src/ports";
import { readContinuity, writeContinuity } from "./accountApi";
import { createAccountOpener } from "./account";
import { loadNative } from "./native";
import { createPairedOpener } from "./paired";
import type { WirePorts } from "./ports";
import type { TunnelCore } from "./tunnels";

const keyOf = (target: Target) => (target.kind === "account" ? `account:${target.machineId}` : `paired:${target.computer.hostId}`);

export const createEngine: typeof CreateEngine = ({ access, routes, network, app, clientBuild, preferences }) => {
  const links = new Map<string, { link: Link; users: number }>();
  const listeners = new Set<() => void>();
  let chosen = preferences;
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
    // Expo's fetch has an error class of its own for a host that does not answer, and the relay
    // code passes over such a host by the TypeError that the standard asks for.
    fetch: (url, init) =>
      fetch(url, init).catch((error: unknown) => {
        throw error instanceof TypeError ? error : new TypeError("the request got no answer");
      }),
    app,
    access,
    routes,
    preferences: () => chosen,
    createPeerConnection: (configuration) => loadNative().createPeerConnection(configuration),
    clientBuild,
    warn,
  };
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
        const open = target.kind === "account" ? createAccountOpener(target.machineId, ports) : createPairedOpener(target.computer, ports);
        entry = { link: createLink(open, target.kind === "account", { clock: ports.clock, network, app, access, warn }), users: 0 };
        links.set(key, entry);
      }
      const held = entry;
      held.users += 1;
      held.link.want();
      let released = false;
      return {
        link: held.link,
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
    preferences: () => chosen,
    setPreferences(next) {
      chosen = next;
      for (const { link } of links.values()) link.restart();
      for (const listener of [...listeners]) listener();
    },
    subscribe(listener) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
    async forget(machineId) {
      access.pins.forget(machineId);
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
    const moved = type !== undefined && state.type !== undefined && state.type !== type && next;
    const changed = next !== online || moved;
    online = next;
    // A phone without a network reports no type worth comparing with.
    if (next) type = state.type ?? type;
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
