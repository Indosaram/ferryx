import { useEffect, useRef, useState } from "react";

import { mailError, useMailStore, type Wire } from "../data";
import { protectionOf } from "./message";
import { readerWords } from "./words";

type Decryption = { state: "encrypted" | "working" | "failed" } | { state: "passphrase"; wrong: boolean } | { state: "open"; text: string };
type Signature = { state: "unchecked" | "working" } | { state: "good"; signer: string } | { state: "untrusted" } | { state: "mismatch"; signer: string } | { state: "bad"; reason: string | null };
export type Protection = { encrypted: Decryption | null; signed: Signature | null };
export type Method = "pgp" | "smime";

const say = readerWords.security;
const SIGNATURE = "-----BEGIN PGP SIGNATURE-----";

/** Decrypts and checks one message. Nothing happens before the person asks for it. */
export function useSecurity(email: Wire.Email) {
  const { source } = useMailStore();
  const found = protectionOf(email);
  const [pgp, setPgp] = useState<Protection>({ encrypted: found.pgpEncrypted ? { state: "encrypted" } : null, signed: found.pgpSigned ? { state: "unchecked" } : null });
  const [smime, setSmime] = useState<Protection>({ encrypted: found.smimeEncrypted ? { state: "encrypted" } : null, signed: found.smimeSigned ? { state: "unchecked" } : null });
  // A newer try, or leaving the message, makes an older answer worthless.
  const tries = useRef(0);
  useEffect(
    () => () => {
      tries.current += 1;
    },
    [],
  );

  const text = email.body_text ?? "";
  const set = { pgp: setPgp, smime: setSmime };

  async function decrypt(method: Method, passphrase?: string): Promise<void> {
    const mine = ++tries.current;
    const show = (encrypted: Decryption) => {
      if (mine === tries.current) set[method]((before) => ({ ...before, encrypted }));
    };
    show({ state: "working" });
    try {
      const plain =
        method === "pgp"
          ? (await source.call("DecryptEmailPgp", { account_id: email.account_id, ciphertext: text, ...(passphrase === undefined ? {} : { passphrase }) })).plaintext
          : (await source.call("DecryptEmailSmime", { account_id: email.account_id, encrypted_body: text })).decrypted;
      show({ state: "open", text: plain });
    } catch (error) {
      const { code } = mailError(error);
      if (code === "MAIL_PGP_PASSPHRASE_REQUIRED") show({ state: "passphrase", wrong: false });
      else if (code === "MAIL_PGP_PASSPHRASE_INCORRECT") show({ state: "passphrase", wrong: true });
      else show({ state: "failed" });
    }
  }

  async function verify(method: Method): Promise<void> {
    const show = (signed: Signature) => set[method]((before) => ({ ...before, signed }));
    show({ state: "working" });
    try {
      show(method === "pgp" ? await checkPgp() : await checkSmime());
    } catch {
      show({ state: "bad", reason: say.verifyFailed });
    }
  }

  async function checkPgp(): Promise<Signature> {
    // A signature of its own covers the text before it; a clear-signed message carries both.
    const start = text.includes("-----BEGIN PGP SIGNED MESSAGE-----") ? -1 : text.indexOf(SIGNATURE);
    const { is_valid, signer_email, fingerprint } = await source.call("VerifyEmailPgp", {
      sender_email: email.from_address,
      message: start === -1 ? "" : text.slice(0, start).trimEnd(),
      signature: start === -1 ? text : text.slice(start),
    });
    return is_valid ? { state: "good", signer: signer_email ?? fingerprint ?? say.unknownSigner } : { state: "bad", reason: null };
  }

  async function checkSmime(): Promise<Signature> {
    const { valid, trusted, signer_email, signer_subject, signer_matches_from } = await source.call("VerifyEmailSmime", text, email.from_address);
    const signer = signer_email ?? signer_subject ?? say.unknownSigner;
    if (!valid) return { state: "bad", reason: null };
    if (!trusted) return { state: "untrusted" };
    return signer_matches_from === true ? { state: "good", signer } : { state: "mismatch", signer };
  }

  const open = [pgp, smime].map(({ encrypted }) => (encrypted?.state === "open" ? encrypted.text : null)).find((plain) => plain !== null) ?? null;
  return { pgp, smime, decrypted: open, decrypt, verify };
}
