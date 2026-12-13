// Emits the shared sealed-secret golden vector as JSON. The same constants are pinned in
// src-tauri/src/agent_control/secret_seal.rs, mobile/src-tauri/src/biometric/mod.rs and
// src/remote/secretSeal.test.ts; regenerate them together from this output if the spec changes.
// Keys are the RFC 7748 section 6.1 pair (recipient = Alice, sender = Bob).
// Run: bun scripts/emit-secret-seal-golden.mts
import { __secretSealTestHooks, canonicalSecretAad, deriveSealKey } from "../src/remote/secretSeal";

function hexToBytes(hex: string): Uint8Array {
  return Uint8Array.from(hex.match(/../g) ?? [], (pair) => parseInt(pair, 16));
}

function bytesToHex(bytes: Uint8Array): string {
  return Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
}

function bytesToBase64(bytes: Uint8Array): string {
  return btoa(String.fromCharCode(...bytes));
}

async function main() {
  const machineAttachPubkey = Uint8Array.from({ length: 32 }, (_, index) => index + 1);
  const itemId = "inbox-item-0001";
  const secretName = "GITHUB_TOKEN";
  const recipientSecret = hexToBytes("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a");
  const senderSecret = hexToBytes("5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb");
  const nonce = Uint8Array.from({ length: 24 }, (_, index) => index);
  const plaintext = "ferryx-golden-secret-value";

  const recipientPublic = await __secretSealTestHooks.publicKeyOf(recipientSecret);
  const shared = await __secretSealTestHooks.agree(senderSecret, recipientPublic);
  const aad = canonicalSecretAad(machineAttachPubkey, itemId, secretName);
  const envelope = await __secretSealTestHooks.sealWith(
    {
      machineAttachPubkeyB64: bytesToBase64(machineAttachPubkey),
      itemId,
      secretName,
      recipientEphemeralPubkeyB64: bytesToBase64(recipientPublic),
      plaintext,
    },
    senderSecret,
    nonce,
  );

  console.log(
    JSON.stringify(
      {
        machineAttachPubkeyB64: bytesToBase64(machineAttachPubkey),
        itemId,
        secretName,
        recipientSecretHex: bytesToHex(recipientSecret),
        recipientPublicB64: bytesToBase64(recipientPublic),
        senderSecretHex: bytesToHex(senderSecret),
        senderPublicB64: envelope.sender_ephemeral_pubkey_b64,
        nonceB64: envelope.nonce_b64,
        plaintext,
        sharedHex: bytesToHex(shared),
        aadHex: bytesToHex(aad),
        aadSha256: envelope.aad_sha256,
        okmHex: bytesToHex(deriveSealKey(shared, aad)),
        ciphertextB64: envelope.ciphertext_b64,
      },
      null,
      2,
    ),
  );
}

main().catch((error) => {
  console.error(error);
  process.exit(1);
});
