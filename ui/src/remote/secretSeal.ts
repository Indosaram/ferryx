import { xchacha20poly1305 } from "@noble/ciphers/chacha.js";
import { hmac } from "@noble/hashes/hmac.js";
import { sha256 } from "@noble/hashes/sha2.js";
import { invoke } from "@tauri-apps/api/core";

import { createNoisePrimitives } from "./noisePrimitives";

/**
 * PWA half of the sealed secret hand-off. Byte-identical to
 * `src-tauri/src/agent_control/secret_seal.rs` and `mobile/src-tauri/src/biometric/mod.rs`:
 *
 *   aad    = "ferryx-secret-v1\0" || machineAttachPubkey || u32be(len) || itemId || u32be(len) || secretName
 *   shared = X25519(senderEphemeral, recipientEphemeral)        (all-zero refused)
 *   prk    = HMAC-SHA256(SHA-256(aad), shared)
 *   okm    = HMAC-SHA256(prk, "ferryx-secret-seal-v1" || 0x01)
 *   sealed = XChaCha20-Poly1305(okm, nonce24, aad, utf8(secret))
 *
 * X25519 comes from WebCrypto (`noisePrimitives`); no curve library is bundled. A runtime without
 * WebCrypto X25519 gets `WEBCRYPTO_UNAVAILABLE` and the caller must refuse: there is no plaintext
 * fallback. Nothing here stores the secret anywhere.
 */

/** Wire shape of the desktop inbox's `SealedSecretEnvelope` (snake_case, as serde emits it). */
export interface SealedSecretEnvelope {
  version: 1;
  sender_ephemeral_pubkey_b64: string;
  nonce_b64: string;
  ciphertext_b64: string;
  aad_sha256: string;
}

export type SecretSealErrorCode = "WEBCRYPTO_UNAVAILABLE" | "INVALID_KEY" | "LOW_ORDER_POINT" | "INVALID_SECRET";

export class SecretSealError extends Error {
  readonly code: SecretSealErrorCode;

  constructor(code: SecretSealErrorCode, message: string) {
    super(`${code}: ${message}`);
    this.name = "SecretSealError";
    this.code = code;
  }
}

export interface SealSecretInput {
  machineAttachPubkeyB64: string;
  itemId: string;
  secretName: string;
  recipientEphemeralPubkeyB64: string;
  plaintext: string;
}

const AAD_PREFIX = new TextEncoder().encode("ferryx-secret-v1\0");
const HKDF_INFO_T1 = new TextEncoder().encode("ferryx-secret-seal-v1\x01");
const NONCE_LENGTH = 24;
const MAX_SECRET_BYTES = 8 * 1024;
const BASE_POINT = (() => {
  const point = new Uint8Array(32);
  point[0] = 9;
  return point;
})();

function bytesToBase64(bytes: Uint8Array): string {
  let binary = "";
  for (const byte of bytes) binary += String.fromCharCode(byte);
  return btoa(binary);
}

function base64ToKey(value: string): Uint8Array {
  let bytes: Uint8Array;
  try {
    const binary = atob(value.trim());
    bytes = Uint8Array.from(binary, (char) => char.charCodeAt(0));
  } catch {
    throw new SecretSealError("INVALID_KEY", "a key is not valid base64");
  }
  if (bytes.length !== 32) throw new SecretSealError("INVALID_KEY", "a key must be 32 bytes");
  return bytes;
}

function toHex(bytes: Uint8Array): string {
  return Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
}

function u32be(value: number): Uint8Array {
  const out = new Uint8Array(4);
  new DataView(out.buffer).setUint32(0, value, false);
  return out;
}

export function canonicalSecretAad(machineAttachPubkey: Uint8Array, itemId: string, secretName: string): Uint8Array {
  const item = new TextEncoder().encode(itemId);
  const name = new TextEncoder().encode(secretName);
  const parts = [AAD_PREFIX, machineAttachPubkey, u32be(item.length), item, u32be(name.length), name];
  const aad = new Uint8Array(parts.reduce((sum, part) => sum + part.length, 0));
  let offset = 0;
  for (const part of parts) {
    aad.set(part, offset);
    offset += part.length;
  }
  return aad;
}

/** The 32-byte AEAD key: HKDF-SHA256 extract (salt = SHA-256(aad)) and one expand block. */
export function deriveSealKey(shared: Uint8Array, aad: Uint8Array): Uint8Array {
  const prk = hmac(sha256, sha256(aad), shared);
  const okm = hmac(sha256, prk, HKDF_INFO_T1);
  prk.fill(0);
  return okm;
}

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

function unavailable(): SecretSealError {
  return new SecretSealError(
    "WEBCRYPTO_UNAVAILABLE",
    "this browser has no WebCrypto X25519; approve the secret in the Ferryx mobile app (com.ferryx.mobile)",
  );
}

function isNotSupported(error: unknown): boolean {
  return (
    (error instanceof Error && (error.name === "NotSupportedError" || error.message.startsWith("WEBCRYPTO_UNAVAILABLE"))) ||
    (typeof DOMException !== "undefined" && error instanceof DOMException && error.name === "NotSupportedError")
  );
}

async function agree(privateKey: Uint8Array, recipient: Uint8Array): Promise<Uint8Array> {
  if (recipient.every((byte) => byte === 0)) {
    throw new SecretSealError("LOW_ORDER_POINT", "the recipient key is a low-order point");
  }
  let shared: Uint8Array;
  try {
    shared = await createNoisePrimitives().x25519(privateKey, recipient);
  } catch (error) {
    if (isNotSupported(error)) throw unavailable();
    // WebCrypto rejects a non-contributory result with OperationError.
    throw new SecretSealError("LOW_ORDER_POINT", "the recipient key is a low-order point");
  }
  if (shared.every((byte) => byte === 0)) {
    throw new SecretSealError("LOW_ORDER_POINT", "the recipient key is a low-order point");
  }
  return shared;
}

async function sealWith(input: SealSecretInput, senderPrivate: Uint8Array, nonce: Uint8Array): Promise<SealedSecretEnvelope> {
  const machine = base64ToKey(input.machineAttachPubkeyB64);
  const recipient = base64ToKey(input.recipientEphemeralPubkeyB64);
  const plaintext = new TextEncoder().encode(input.plaintext);
  try {
    if (plaintext.length === 0 || plaintext.length > MAX_SECRET_BYTES) {
      throw new SecretSealError("INVALID_SECRET", "the secret must be 1 to 8192 bytes");
    }
    const senderPublic = await agreeOrUnavailable(senderPrivate, BASE_POINT);
    const shared = await agree(senderPrivate, recipient);
    const aad = canonicalSecretAad(machine, input.itemId, input.secretName);
    const key = deriveSealKey(shared, aad);
    shared.fill(0);
    const ciphertext = xchacha20poly1305(key, nonce, aad).encrypt(plaintext);
    key.fill(0);
    return {
      version: 1,
      sender_ephemeral_pubkey_b64: bytesToBase64(senderPublic),
      nonce_b64: bytesToBase64(nonce),
      ciphertext_b64: bytesToBase64(ciphertext),
      aad_sha256: toHex(sha256(aad)),
    };
  } finally {
    plaintext.fill(0);
  }
}

async function agreeOrUnavailable(privateKey: Uint8Array, publicKey: Uint8Array): Promise<Uint8Array> {
  try {
    return await createNoisePrimitives().x25519(privateKey, publicKey);
  } catch (error) {
    if (isNotSupported(error)) throw unavailable();
    throw error;
  }
}

/**
 * Seals `plaintext` for the asking CLI's ephemeral key. The sender key and nonce always come from
 * the platform CSPRNG; the plaintext buffer is wiped before this resolves.
 */
export async function sealSecret(input: SealSecretInput): Promise<SealedSecretEnvelope> {
  if (!webCryptoReady()) throw unavailable();
  let senderPrivate: Uint8Array;
  try {
    senderPrivate = (await createNoisePrimitives().generateEphemeralKey()).privateKey;
  } catch {
    throw unavailable();
  }
  const nonce = globalThis.crypto.getRandomValues(new Uint8Array(NONCE_LENGTH));
  try {
    return await sealWith(input, senderPrivate, nonce);
  } finally {
    senderPrivate.fill(0);
  }
}

/** Test seam only: the deterministic golden-vector seal. Production always uses `sealSecret`. */
export const __secretSealTestHooks = {
  sealWith,
  agree,
  publicKeyOf: (privateKey: Uint8Array) => agreeOrUnavailable(privateKey, BASE_POINT),
};

const MACHINE_ATTACH_KEY_PIN_PREFIX = "ferryx.account.machine_attach_key_pin.";

/**
 * The attach key this browser pinned for `machineId` on first use (`verifyMachineAttachKeyPin` in
 * `accountSession.ts`), or null when none is pinned. A secret is only ever sealed to a request
 * whose machine key equals this pin.
 */
export function readPinnedMachineAttachKey(machineId: string): string | null {
  try {
    const raw = window.localStorage.getItem(`${MACHINE_ATTACH_KEY_PIN_PREFIX}${encodeURIComponent(machineId)}`);
    const parsed: unknown = raw ? JSON.parse(raw) : null;
    if (parsed && typeof parsed === "object" && typeof (parsed as { attachPublicKey?: unknown }).attachPublicKey === "string") {
      return (parsed as { attachPublicKey: string }).attachPublicKey;
    }
  } catch {
    return null;
  }
  return null;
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
