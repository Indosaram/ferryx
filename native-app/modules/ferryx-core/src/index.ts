// Loads the Rust library and gives it its typed API. Everything else the bindings offer (mail, car,
// previews, secrets) is in `bindings`, for the features that own it.
import { DevSettings } from "react-native";

import * as bindings from "./generated";
import { closeBeforeReload, createFerryxCore, type CoreErrorCode, type NativeCore } from "./core";

export * from "./core";
export * from "./initFailure";
export { bindings };

const BRIDGE_CODES: Record<bindings.BridgeError_Tags, CoreErrorCode> = {
  MachineKeyChanged: "MACHINE_KEY_CHANGED",
  HandshakeFailed: "HANDSHAKE_FAILED",
  Unauthenticated: "UNAUTHENTICATED",
  Unreachable: "UNREACHABLE",
  Timeout: "TIMEOUT",
  InvalidRequest: "INVALID_REQUEST",
  StoreFailed: "ATTACH_STORE_FAILED",
};

const native: NativeCore = {
  // The bindings type a new object by its interface; it is the class, which also has uniffiDestroy.
  openTunnel: async (params, timeoutMs) => (await bindings.openTunnel(params, timeoutMs)) as bindings.Tunnel,
  openTunnelOver: async (params, carrier, timeoutMs) =>
    (await bindings.openTunnelOver(params, carrier, timeoutMs)) as bindings.Tunnel,
  async probeDirectRoute({ timeoutMs, ...request }) {
    const proven = await bindings.probeDirectRoute({ ...request, timeoutMs: BigInt(timeoutMs) });
    return { rttMs: Number(proven.rttMs), machineAttachPublicKey: proven.machineAttachPublicKey };
  },
  attachPublicKey: () => bindings.attachPublicKey(),
  forgetMachineKey: (machineId) => bindings.forgetMachineKey(machineId),
  x25519: (privateKey, publicKey) => bindings.x25519(privateKey, publicKey),
  errorCode(error) {
    if (bindings.BridgeError.instanceOf(error)) return BRIDGE_CODES[error.tag];
    if (bindings.KeyAgreementError.instanceOf(error)) return "INVALID_REQUEST";
    return null;
  },
};

export const core = createFerryxCore(native);

// Fast Refresh's full reload, and any reload the app asks for.
closeBeforeReload(DevSettings, () => core.closeAll());
