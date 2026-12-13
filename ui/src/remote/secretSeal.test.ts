import { xchacha20poly1305 } from "@noble/ciphers/chacha.js";
import { afterEach, describe, expect, it, vi } from "vitest";

import {
  __secretSealTestHooks,
  canonicalSecretAad,
  deriveSealKey,
  sealSecret,
  SecretSealError,
  type SealedSecretEnvelope,
} from "./secretSeal";

// The shared golden vector: the same constants pin `src-tauri/src/agent_control/secret_seal.rs`
// and `mobile/src-tauri/src/biometric/mod.rs` (regenerate with scripts/emit-secret-seal-golden.mts).
const GOLDEN = {
  machineAttachPubkeyB64: "AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA=",
  itemId: "inbox-item-0001",
  secretName: "GITHUB_TOKEN",
  recipientSecretHex: "77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a",
  recipientPublicB64: "hSDwCYkwp1R0i33ctD73Wg2/Og0mOBr066SpjqqbTmo=",
  senderSecretHex: "5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb",
  senderPublicB64: "3p7bfXt9wbTTW2HC7OQ1Nz+DQ8hbeGdNrfx+FG+IK08=",
  nonceB64: "AAECAwQFBgcICQoLDA0ODxAREhMUFRYX",
  plaintext: "ferryx-golden-secret-value",
  sharedHex: "4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742",
  aadHex:
    "6665727279782d7365637265742d7631000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f200000000f696e626f782d6974656d2d303030310000000c4749544855425f544f4b454e",
  aadSha256: "ca79db953dab9803f17c6ca26274d50ffaaac7371fbaf356862d6d83325957a0",
  okmHex: "194290edc3cdf7e0f40c2ab2a3315489ba175c5d59d93264bf10d442b9fe3a96",
  ciphertextB64: "CTut8gFw0zeLQmLhnCPV8wQ8eLJDbVEwoG+djVhM/+4mLDWrfUDWzy9H",
};

function hex(value: string): Uint8Array {
  return Uint8Array.from(value.match(/../g) ?? [], (pair) => parseInt(pair, 16));
}

function toHex(bytes: Uint8Array): string {
  return Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
}

function b64(value: string): Uint8Array {
  return Uint8Array.from(atob(value), (char) => char.charCodeAt(0));
}

const input = {
  machineAttachPubkeyB64: GOLDEN.machineAttachPubkeyB64,
  itemId: GOLDEN.itemId,
  secretName: GOLDEN.secretName,
  recipientEphemeralPubkeyB64: GOLDEN.recipientPublicB64,
  plaintext: GOLDEN.plaintext,
};

/** The asking CLI's half: opens an envelope with the recipient secret, or throws. */
async function open(envelope: SealedSecretEnvelope, machineB64: string, itemId: string, name: string): Promise<string> {
  const shared = await __secretSealTestHooks.agree(hex(GOLDEN.recipientSecretHex), b64(envelope.sender_ephemeral_pubkey_b64));
  const aad = canonicalSecretAad(b64(machineB64), itemId, name);
  const key = deriveSealKey(shared, aad);
  const plaintext = xchacha20poly1305(key, b64(envelope.nonce_b64), aad).decrypt(b64(envelope.ciphertext_b64));
  return new TextDecoder().decode(plaintext);
}

describe("secretSeal", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("builds the canonical AAD and key schedule of the golden vector", async () => {
    const aad = canonicalSecretAad(b64(GOLDEN.machineAttachPubkeyB64), GOLDEN.itemId, GOLDEN.secretName);
    expect(toHex(aad)).toBe(GOLDEN.aadHex);
    const shared = await __secretSealTestHooks.agree(hex(GOLDEN.senderSecretHex), b64(GOLDEN.recipientPublicB64));
    expect(toHex(shared)).toBe(GOLDEN.sharedHex);
    expect(toHex(deriveSealKey(shared, aad))).toBe(GOLDEN.okmHex);
    expect(btoaBytes(await __secretSealTestHooks.publicKeyOf(hex(GOLDEN.recipientSecretHex)))).toBe(GOLDEN.recipientPublicB64);
  });

  it("seals the golden vector byte for byte, matching Rust", async () => {
    const envelope = await __secretSealTestHooks.sealWith(input, hex(GOLDEN.senderSecretHex), b64(GOLDEN.nonceB64));
    expect(envelope).toEqual({
      version: 1,
      sender_ephemeral_pubkey_b64: GOLDEN.senderPublicB64,
      nonce_b64: GOLDEN.nonceB64,
      ciphertext_b64: GOLDEN.ciphertextB64,
      aad_sha256: GOLDEN.aadSha256,
    });
  });

  it("seals with fresh randomness that opens only for the bound machine, item and name", async () => {
    const first = await sealSecret(input);
    const second = await sealSecret(input);
    expect(first.nonce_b64).not.toBe(second.nonce_b64);
    expect(first.sender_ephemeral_pubkey_b64).not.toBe(second.sender_ephemeral_pubkey_b64);
    expect(await open(first, GOLDEN.machineAttachPubkeyB64, GOLDEN.itemId, GOLDEN.secretName)).toBe(GOLDEN.plaintext);
    const swappedMachine = btoaBytes(new Uint8Array(32).fill(8));
    await expect(open(first, swappedMachine, GOLDEN.itemId, GOLDEN.secretName)).rejects.toThrow();
    await expect(open(first, GOLDEN.machineAttachPubkeyB64, "inbox-item-0002", GOLDEN.secretName)).rejects.toThrow();
    await expect(open(first, GOLDEN.machineAttachPubkeyB64, GOLDEN.itemId, "OTHER")).rejects.toThrow();
    const tampered = { ...first, ciphertext_b64: btoaBytes(b64(first.ciphertext_b64).map((byte, index) => (index === 0 ? byte ^ 1 : byte))) };
    await expect(open(tampered, GOLDEN.machineAttachPubkeyB64, GOLDEN.itemId, GOLDEN.secretName)).rejects.toThrow();
  });

  it("refuses a low-order recipient key and malformed keys", async () => {
    await expect(sealSecret({ ...input, recipientEphemeralPubkeyB64: btoaBytes(new Uint8Array(32)) })).rejects.toMatchObject({
      code: "LOW_ORDER_POINT",
    });
    await expect(sealSecret({ ...input, machineAttachPubkeyB64: "AQID" })).rejects.toMatchObject({ code: "INVALID_KEY" });
    await expect(sealSecret({ ...input, plaintext: "" })).rejects.toMatchObject({ code: "INVALID_SECRET" });
  });

  it("refuses with WEBCRYPTO_UNAVAILABLE and never returns plaintext when X25519 is missing", async () => {
    vi.stubGlobal("crypto", { getRandomValues: (bytes: Uint8Array) => bytes });
    const sealing = sealSecret(input);
    await expect(sealing).rejects.toBeInstanceOf(SecretSealError);
    await expect(sealing).rejects.toMatchObject({ code: "WEBCRYPTO_UNAVAILABLE" });
  });
});

function btoaBytes(bytes: Uint8Array): string {
  return btoa(String.fromCharCode(...bytes));
}
