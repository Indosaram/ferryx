import { bytesToBase64 } from "../src/bytes";
import { createSecretSealer, readPinnedMachineAttachKey, type SecretSealCryptoPort } from "../src/secretSeal";

const INPUT = {
  machineAttachPubkeyB64: bytesToBase64(new Uint8Array(32).fill(1)),
  itemId: "item",
  secretName: "TOKEN",
  recipientEphemeralPubkeyB64: bytesToBase64(new Uint8Array(32).fill(2)),
  plaintext: "value",
};

/** Stand-in primitives; ui's secretSeal.test.ts holds the golden vector over the real ones. */
function crypto(overrides: Partial<SecretSealCryptoPort> = {}): SecretSealCryptoPort {
  return {
    isAvailable: () => true,
    randomBytes: (length) => new Uint8Array(length).fill(9),
    generateEphemeralKey: async () => ({ publicKey: new Uint8Array(32), privateKey: new Uint8Array(32).fill(5) }),
    x25519: async () => new Uint8Array(32).fill(6),
    sha256: () => new Uint8Array(32),
    hmacSha256: () => new Uint8Array(32),
    xchacha20poly1305Encrypt: (_key, _nonce, _aad, plaintext) => plaintext.map((byte) => byte ^ 0xff),
    ...overrides,
  };
}

describe("secret sealing ports", () => {
  it("refuses before it touches a key when the runtime cannot seal", async () => {
    let generated = false;
    const { sealSecret } = createSecretSealer(crypto({
      isAvailable: () => false,
      generateEphemeralKey: async () => {
        generated = true;
        throw new Error("unreachable");
      },
    }));
    await expect(sealSecret(INPUT)).rejects.toMatchObject({ code: "WEBCRYPTO_UNAVAILABLE" });
    expect(generated).toBe(false);
  });

  it("agrees on the key and takes the nonce through the port, then wipes the sender key", async () => {
    const privateKey = new Uint8Array(32).fill(5);
    const agreed: number[] = [];
    const { sealSecret } = createSecretSealer(crypto({
      generateEphemeralKey: async () => ({ publicKey: new Uint8Array(32), privateKey }),
      x25519: async (own, peer) => {
        agreed.push(own[0], peer[0]);
        return new Uint8Array(32).fill(6);
      },
    }));
    expect((await sealSecret(INPUT)).nonce_b64).toBe(bytesToBase64(new Uint8Array(24).fill(9)));
    // The base point for the sender's public key, then the recipient.
    expect(agreed).toEqual([5, 9, 5, 2]);
    expect(privateKey.every((byte) => byte === 0)).toBe(true);
  });

  it("refuses an all-zero shared secret even when the port returns one", async () => {
    const { testHooks } = createSecretSealer(crypto({ x25519: async () => new Uint8Array(32) }));
    await expect(testHooks.agree(new Uint8Array(32).fill(5), new Uint8Array(32).fill(2)))
      .rejects.toMatchObject({ code: "LOW_ORDER_POINT" });
  });

  it("reads a pinned key only from a well-formed record", () => {
    const pin = (raw: string | null) => readPinnedMachineAttachKey({ getItem: () => raw }, "m1");
    expect(pin(JSON.stringify({ attachPublicKey: "pinned" }))).toBe("pinned");
    expect(pin(JSON.stringify({ attachPublicKey: 1 }))).toBeNull();
    expect(pin("{")).toBeNull();
    expect(pin(null)).toBeNull();
    const blocked = { getItem: (): string => { throw new Error("storage blocked"); } };
    expect(readPinnedMachineAttachKey(blocked, "m1")).toBeNull();
  });
});
