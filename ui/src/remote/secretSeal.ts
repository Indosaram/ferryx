import { xchacha20poly1305 } from "@noble/ciphers/chacha.js";
import { hmac } from "@noble/hashes/hmac.js";
import { sha256 } from "@noble/hashes/sha2.js";
import { invoke } from "@tauri-apps/api/core";
import * as core from "@ferryx/remote-core/secretSeal";
import type { SealedSecretEnvelope } from "@ferryx/remote-core/secretSeal";

import { createNoisePrimitives } from "./noisePrimitives";
import { pageStorage, webCrypto } from "./platformPorts";

export {
  canonicalSecretAad,
  SecretSealError,
  type SealedSecretEnvelope,
  type SealSecretInput,
  type SecretSealErrorCode,
} from "@ferryx/remote-core/secretSeal";

function webCryptoReady(): boolean {
  const subtle = globalThis.crypto?.subtle;
  return Boolean(
    subtle &&
      typeof subtle.generateKey === "function" &&
      typeof subtle.importKey === "function" &&
      typeof subtle.deriveBits === "function" &&
      typeof globalThis.crypto.getRandomValues === "function",
  );
}

/** X25519 comes from WebCrypto (`noisePrimitives`); no curve library is bundled. */
const sealer = core.createSecretSealer({
  isAvailable: webCryptoReady,
  randomBytes: webCrypto.randomBytes,
  generateEphemeralKey: () => createNoisePrimitives().generateEphemeralKey(),
  x25519: (privateKey, publicKey) => createNoisePrimitives().x25519(privateKey, publicKey),
  sha256: (data) => sha256(data),
  hmacSha256: (key, data) => hmac(sha256, key, data),
  xchacha20poly1305Encrypt: (key, nonce, aad, plaintext) => xchacha20poly1305(key, nonce, aad).encrypt(plaintext),
});

export const { sealSecret, deriveSealKey } = sealer;

/** Test seam only: the deterministic golden-vector seal. Production always uses `sealSecret`. */
export const __secretSealTestHooks = sealer.testHooks;

/** The attach key this browser pinned for `machineId` on first use; see the package's function. */
export function readPinnedMachineAttachKey(machineId: string): string | null {
  return core.readPinnedMachineAttachKey(pageStorage, machineId);
}

/** Refusal codes of the native biometric store (`mobile/src-tauri/src/biometric/mod.rs`). */
export type NativeSecretErrorCode =
  | "BIOMETRIC_UNAVAILABLE"
  | "USER_CANCELLED"
  | "BIOMETRY_LOCKED"
  | "SECRET_NOT_FOUND"
  | "INVALID_SECRET_NAME"
  | "INVALID_SECRET_VALUE"
  | "INVALID_KEY"
  | "INVALID_APPROVAL"
  | "LOW_ORDER_POINT"
  | "SECRET_STORE_FAILED";

export class NativeSecretError extends Error {
  readonly code: NativeSecretErrorCode;

  constructor(code: NativeSecretErrorCode, message: string) {
    super(`${code}: ${message}`);
    this.name = "NativeSecretError";
    this.code = code;
  }
}

const NATIVE_CODES: readonly NativeSecretErrorCode[] = [
  "BIOMETRIC_UNAVAILABLE", "USER_CANCELLED", "BIOMETRY_LOCKED", "SECRET_NOT_FOUND", "INVALID_SECRET_NAME",
  "INVALID_SECRET_VALUE", "INVALID_KEY", "INVALID_APPROVAL", "LOW_ORDER_POINT", "SECRET_STORE_FAILED",
];

/** Parses the structured `{ code, message }` a native command rejects with. */
function nativeError(error: unknown): NativeSecretError {
  const record = error && typeof error === "object" ? (error as { code?: unknown; message?: unknown }) : {};
  const code = NATIVE_CODES.find((known) => known === record.code) ?? "SECRET_STORE_FAILED";
  return new NativeSecretError(code, typeof record.message === "string" ? record.message : "the secret store failed");
}

export async function callNative<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  try {
    return await invoke<T>(command, args);
  } catch (error) {
    throw nativeError(error);
  }
}

/**
 * The native shell's biometric secret store. Names are the only thing that crosses back to the
 * webview: `approveAndSeal` unlocks and seals inside Rust and returns the envelope alone.
 */
export const nativeSecretStore = {
  listNames: () => callNative<string[]>("secret_list_names"),
  save: (name: string, value: string) => callNative<void>("secret_save", { name, value }),
  remove: (name: string) => callNative<void>("secret_delete", { name }),
  approveAndSeal: (request: {
    itemId: string;
    secretName: string;
    recipientEphemeralPubkeyB64: string;
    pinnedMachineAttachPubkeyB64: string;
    hostLabel: string | null;
  }) => callNative<SealedSecretEnvelope>("secret_approve_and_seal", request),
};
