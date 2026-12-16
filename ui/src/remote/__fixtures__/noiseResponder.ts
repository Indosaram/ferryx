import type { NoisePrimitives } from "../attachFraming";

/** Test-only Noise IK responder: the host side of the attach handshake, in TypeScript. */

const NOISE_PROTOCOL_NAME = new TextEncoder().encode("Noise_IK_25519_ChaChaPoly_BLAKE2s");

export function concatAll(arrays: Uint8Array[]): Uint8Array {
  const total = arrays.reduce((acc, a) => acc + a.length, 0);
  const out = new Uint8Array(total);
  let off = 0;
  for (const a of arrays) {
    out.set(a, off);
    off += a.length;
  }
  return out;
}

export class TestNoiseResponder {
  private primitives: NoisePrimitives;
  private responderPriv: Uint8Array;
  private responderPub: Uint8Array;
  private prologue: Uint8Array;
  private txKey: Uint8Array | null = null;
  private rxKey: Uint8Array | null = null;
  private txNonce = 0;
  private rxNonce = 0;

  constructor(
    primitives: NoisePrimitives,
    responderPriv: Uint8Array,
    responderPub: Uint8Array,
    prologue: Uint8Array,
  ) {
    this.primitives = primitives;
    this.responderPriv = responderPriv;
    this.responderPub = responderPub;
    this.prologue = prologue;
  }

  async accept(
    msg1: Uint8Array,
    authorize: (initiatorPub: Uint8Array) => boolean,
  ): Promise<{ msg2: Uint8Array; initiatorStaticPub: Uint8Array }> {
    if (msg1.length !== 96) {
      throw new Error(`RESPONDER_BAD_MSG1_LEN: expected 96, got ${msg1.length}`);
    }

    const hkdf = this.primitives.hkdf!.bind(this.primitives);

    let h: Uint8Array = await this.primitives.hash(NOISE_PROTOCOL_NAME);
    let ck: Uint8Array = new Uint8Array(h);

    h = await this.primitives.hash(concatAll([h, this.prologue]));
    h = await this.primitives.hash(concatAll([h, this.responderPub]));

    const e_init = msg1.subarray(0, 32);
    h = await this.primitives.hash(concatAll([h, e_init]));

    const dh_es = await this.primitives.x25519(this.responderPriv, e_init);
    const [ck1, k1] = await hkdf(ck, dh_es);
    ck = ck1;
    let n1 = 0;

    const ct_s = msg1.subarray(32, 80);
    const initiatorStaticPub = await this.primitives.aeadDecrypt(k1, n1++, h, ct_s);
    h = await this.primitives.hash(concatAll([h, ct_s]));

    if (!authorize(initiatorStaticPub)) {
      throw new Error("UNAUTHORIZED_INITIATOR_KEY");
    }

    const dh_ss = await this.primitives.x25519(this.responderPriv, initiatorStaticPub);
    const [ck2, k2] = await hkdf(ck, dh_ss);
    ck = ck2;
    let n2 = 0;

    const ct_p = msg1.subarray(80, 96);
    await this.primitives.aeadDecrypt(k2, n2++, h, ct_p);
    h = await this.primitives.hash(concatAll([h, ct_p]));

    const re_resp = await this.primitives.generateEphemeralKey();
    h = await this.primitives.hash(concatAll([h, re_resp.publicKey]));

    const dh_ee = await this.primitives.x25519(re_resp.privateKey, e_init);
    const [ck3] = await hkdf(ck, dh_ee);
    ck = ck3;

    const dh_se = await this.primitives.x25519(re_resp.privateKey, initiatorStaticPub);
    const [ck4, k4] = await hkdf(ck, dh_se);
    ck = ck4;
    let n4 = 0;

    const ct_p2 = await this.primitives.aeadEncrypt(k4, n4++, h, new Uint8Array(0));
    h = await this.primitives.hash(concatAll([h, ct_p2]));

    const msg2 = concatAll([re_resp.publicKey, ct_p2]);

    const [rx, tx] = await hkdf(ck, new Uint8Array(0));
    this.rxKey = rx;
    this.txKey = tx;
    this.txNonce = 0;
    this.rxNonce = 0;

    return { msg2, initiatorStaticPub };
  }

  async encrypt(plaintext: Uint8Array): Promise<Uint8Array> {
    if (!this.txKey) throw new Error("NOT_IN_TRANSPORT_MODE");
    return this.primitives.aeadEncrypt(this.txKey, this.txNonce++, new Uint8Array(0), plaintext);
  }

  async decrypt(ciphertext: Uint8Array): Promise<Uint8Array> {
    if (!this.rxKey) throw new Error("NOT_IN_TRANSPORT_MODE");
    return this.primitives.aeadDecrypt(this.rxKey, this.rxNonce++, new Uint8Array(0), ciphertext);
  }
}
