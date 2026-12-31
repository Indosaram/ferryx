// Loads the Rust library and gives it its typed API. Everything else the bindings offer (mail, car,
// previews, secrets) is in `bindings`, for the features that own it.
import * as bindings from "./generated";
import { createFerryxCore, type CoreErrorCode, type NativeCore } from "./core";

export * from "./core";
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
  openTunnel: (params, timeoutMs) => bindings.openTunnel(params, timeoutMs),
  openTunnelOver: (params, carrier, timeoutMs) => bindings.openTunnelOver(params, carrier, timeoutMs),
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
