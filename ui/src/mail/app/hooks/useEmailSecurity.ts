import { useState, useCallback, useMemo, useRef } from "react";
import * as api from "../api";
import i18next from "i18next";
import type { EmailDetail } from "../types";
import type { PgpVerifyResult, SmimeVerifyResult } from "../types";
import type { PlainError } from "../../../lib/userFacingError";
import { MAIL_ERROR_CODES, mailErrorCode, mailErrorMessage, mailPlainError } from "../mail_errors";
import { tr } from "../i18n/language";

/** Why the reader asks for the passphrase of a protected PGP private key. */
export type PgpPassphrasePrompt = "required" | "incorrect";

interface UseEmailSecurityOptions {
  emailDetail: EmailDetail | null;
}

interface UseEmailSecurityResult {
  isPgpEncrypted: boolean;
  isPgpSigned: boolean;
  pgpDecryptedText: string | null;
  pgpDecrypting: boolean;
  pgpDecryptError: PlainError | null;
  pgpVerifyResult: PgpVerifyResult | null;
  /** Set while the private key waits for its passphrase; decrypt again with it. */
  pgpPassphrasePrompt: PgpPassphrasePrompt | null;
  handlePgpDecrypt: (passphrase?: string) => Promise<void>;
  handlePgpVerify: () => Promise<void>;
  isSmimeEncrypted: boolean;
  isSmimeSigned: boolean;
  smimeDecryptedText: string | null;
  smimeDecrypting: boolean;
  smimeDecryptError: PlainError | null;
  smimeVerifyResult: SmimeVerifyResult | null;
  handleSmimeDecrypt: () => Promise<void>;
  handleSmimeVerify: () => Promise<void>;
  resetSecurity: () => void;
}

export function useEmailSecurity({
  emailDetail,
}: UseEmailSecurityOptions): UseEmailSecurityResult {
  const [pgpDecryptedText, setPgpDecryptedText] = useState<string | null>(null);
  const [pgpDecrypting, setPgpDecrypting] = useState(false);
  const [pgpDecryptError, setPgpDecryptError] = useState<PlainError | null>(null);
  const [pgpVerifyResult, setPgpVerifyResult] = useState<PgpVerifyResult | null>(null);
  const [pgpPassphrasePrompt, setPgpPassphrasePrompt] = useState<PgpPassphrasePrompt | null>(null);

  const [smimeDecryptedText, setSmimeDecryptedText] = useState<string | null>(null);
  const [smimeDecrypting, setSmimeDecrypting] = useState(false);
  const [smimeDecryptError, setSmimeDecryptError] = useState<PlainError | null>(null);
  const [smimeVerifyResult, setSmimeVerifyResult] = useState<SmimeVerifyResult | null>(null);

  // Bumped on every request and on reset; a response whose generation no
  // longer matches belongs to a previously shown email and is dropped.
  const generationRef = useRef(0);

  const email = emailDetail?.email ?? null;
  const bodyText = email?.body_text ?? "";
  const bodyHtmlStr = email?.body_html ?? "";

  const isPgpEncrypted = bodyText.includes("-----BEGIN PGP MESSAGE-----");
  const isPgpSigned = bodyText.includes("-----BEGIN PGP SIGNED MESSAGE-----");

  const isSmimeEncrypted =
    bodyText.includes("application/pkcs7-mime") ||
    bodyText.includes("application/x-pkcs7-mime") ||
    bodyHtmlStr.includes("application/pkcs7-mime") ||
    bodyHtmlStr.includes("application/x-pkcs7-mime") ||
    bodyText.includes("enveloped-data");
  const isSmimeSigned =
    bodyText.includes("application/pkcs7-signature") ||
    bodyText.includes("application/x-pkcs7-signature") ||
    bodyHtmlStr.includes("application/pkcs7-signature") ||
    bodyHtmlStr.includes("application/x-pkcs7-signature") ||
    bodyText.includes("signed-data") ||
    bodyText.includes("multipart/signed");

  const handlePgpDecrypt = useCallback(async (passphrase?: string) => {
    if (!email) return;
    const generation = ++generationRef.current;
    const isCurrent = () => generation === generationRef.current;
    try {
      setPgpDecrypting(true);
      setPgpDecryptError(null);
      const decrypted = await api.decryptEmailPgp(email.account_id, bodyText, passphrase);
      if (isCurrent()) {
        setPgpPassphrasePrompt(null);
        setPgpDecryptedText(decrypted);
      }
    } catch (err) {
      if (!isCurrent()) return;
      const code = mailErrorCode(err);
      if (code === MAIL_ERROR_CODES.pgpPassphraseRequired) setPgpPassphrasePrompt("required");
      else if (code === MAIL_ERROR_CODES.pgpPassphraseIncorrect) setPgpPassphrasePrompt("incorrect");
      else setPgpDecryptError(mailPlainError(err, i18next.t("email.decryptionFailed")));
    } finally {
      if (isCurrent()) setPgpDecrypting(false);
    }
  }, [email, bodyText]);

  const handlePgpVerify = useCallback(async () => {
    if (!email) return;
    try {
      let message: string;
      let signature: string;

      if (bodyText.includes("-----BEGIN PGP SIGNED MESSAGE-----")) {
        message = "";
        signature = bodyText;
      } else {
        const sigStart = bodyText.indexOf("-----BEGIN PGP SIGNATURE-----");
        if (sigStart !== -1) {
          message = bodyText.slice(0, sigStart).trimEnd();
          signature = bodyText.slice(sigStart);
        } else {
          message = "";
          signature = bodyText;
        }
      }

      const result = await api.verifyEmailPgp(email.from_address, message, signature);
      setPgpVerifyResult(result);
    } catch (err) {
      setPgpVerifyResult({
        is_valid: false,
        signer_email: email.from_address,
        fingerprint: null,
        error: mailErrorMessage(err, i18next.t("email.verificationFailed")),
      });
    }
  }, [email, bodyText]);

  const handleSmimeDecrypt = useCallback(async () => {
    if (!email) return;
    const generation = ++generationRef.current;
    const isCurrent = () => generation === generationRef.current;
    try {
      setSmimeDecrypting(true);
      setSmimeDecryptError(null);
      const decrypted = await api.decryptEmailSmime(email.account_id, bodyText);
      if (isCurrent()) setSmimeDecryptedText(decrypted);
    } catch (err) {
      if (isCurrent()) {
        setSmimeDecryptError(
          mailPlainError(
            err,
            tr("Couldn't decrypt the S/MIME message.", "S/MIME 메시지를 복호화하지 못했습니다."),
          ),
        );
      }
    } finally {
      if (isCurrent()) setSmimeDecrypting(false);
    }
  }, [email, bodyText]);

  const handleSmimeVerify = useCallback(async () => {
    if (!email) return;
    try {
      const result = await api.verifyEmailSmime(bodyText, email.from_address);
      setSmimeVerifyResult(result);
    } catch (err) {
      setSmimeVerifyResult({
        valid: false,
        trusted: false,
        signer_matches_from: false,
        signer_email: null,
        signer_subject: mailErrorMessage(err, i18next.t("email.verificationFailed")),
      });
    }
  }, [email, bodyText]);

  const resetSecurity = useCallback(() => {
    generationRef.current += 1;
    setPgpDecryptedText(null);
    setPgpDecrypting(false);
    setPgpDecryptError(null);
    setPgpVerifyResult(null);
    setPgpPassphrasePrompt(null);
    setSmimeDecryptedText(null);
    setSmimeDecrypting(false);
    setSmimeDecryptError(null);
    setSmimeVerifyResult(null);
  }, []);

  return useMemo(
    () => ({
      isPgpEncrypted,
      isPgpSigned,
      pgpDecryptedText,
      pgpDecrypting,
      pgpDecryptError,
      pgpVerifyResult,
      pgpPassphrasePrompt,
      handlePgpDecrypt,
      handlePgpVerify,
      isSmimeEncrypted,
      isSmimeSigned,
      smimeDecryptedText,
      smimeDecrypting,
      smimeDecryptError,
      smimeVerifyResult,
      handleSmimeDecrypt,
      handleSmimeVerify,
      resetSecurity,
    }),
    [
      isPgpEncrypted,
      isPgpSigned,
      pgpDecryptedText,
      pgpDecrypting,
      pgpDecryptError,
      pgpVerifyResult,
      pgpPassphrasePrompt,
      handlePgpDecrypt,
      handlePgpVerify,
      isSmimeEncrypted,
      isSmimeSigned,
      smimeDecryptedText,
      smimeDecrypting,
      smimeDecryptError,
      smimeVerifyResult,
      handleSmimeDecrypt,
      handleSmimeVerify,
      resetSecurity,
    ],
  );
}
