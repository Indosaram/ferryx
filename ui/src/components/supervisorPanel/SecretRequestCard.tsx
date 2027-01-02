import { KeyRound, ShieldAlert } from "lucide-react";
import { useEffect, useRef, useState } from "react";

import { cn } from "../../lib/cn";
import { isMobileCompanion } from "../../lib/clientRuntime";
import type { SecretPromptMeta } from "../../lib/supervisorPanel/contract";
import { errorDetail } from "../../lib/userFacingError";
import {
  nativeSecretStore,
  NativeSecretError,
  readPinnedMachineAttachKey,
  sealSecret,
  SecretSealError,
  type SealedSecretEnvelope,
} from "../../remote/secretSeal";
import { ErrorNote } from "../ui/ErrorNote";

import { tr } from "../../mail/app/i18n/language";
export interface SecretRequestCardProps {
  /** The inbox item id the seal is bound to (the prompt id of an `inboxSecret` prompt). */
  readonly itemId: string;
  readonly machineId: string;
  readonly hostLabel: string;
  readonly secretMeta: SecretPromptMeta;
  /** Sends the sealed answer; only ciphertext ever reaches this callback. */
  readonly onShare: (envelope: SealedSecretEnvelope) => Promise<void>;
  readonly onDeny: () => void;
  readonly touch?: boolean;
}

type Phase =
  | { kind: "idle" }
  | { kind: "working" }
  | { kind: "shared" }
  | { kind: "error"; code: string; message: string; detail: string | null };

function describeError(error: unknown): { code: string; message: string; detail: string | null } {
  const detail = errorDetail(error);
  if (error instanceof SecretSealError && error.code === "WEBCRYPTO_UNAVAILABLE") {
    return {
      code: error.code,
      get message() { return tr("This browser cannot seal secrets. Approve it in the Ferryx mobile app (com.ferryx.mobile) instead.", "이 브라우저에서는 시크릿을 봉인할 수 없습니다. 대신 Ferryx 모바일 앱(com.ferryx.mobile)에서 승인하세요."); },
      detail,
    };
  }
  if (error instanceof NativeSecretError) {
    const messages: Partial<Record<NativeSecretError["code"], string>> = {
      get USER_CANCELLED() { return tr("Cancelled. Nothing was shared.", "취소했습니다. 아무것도 공유하지 않았습니다."); },
      get BIOMETRY_LOCKED() { return tr("Biometrics are locked. Unlock the device with its passcode, then try again.", "생체 인식이 잠겨 있습니다. 기기 암호로 잠금을 해제한 후 다시 시도하세요."); },
      get BIOMETRIC_UNAVAILABLE() { return tr("Set up Face ID or fingerprint unlock on this device to share saved secrets.", "저장된 시크릿을 공유하려면 이 기기에서 Face ID 또는 지문 잠금 해제를 설정하세요."); },
      get SECRET_NOT_FOUND() { return tr("This secret is no longer saved on this device.", "이 시크릿은 더 이상 이 기기에 저장되어 있지 않습니다."); },
    };
    return { code: error.code, message: messages[error.code] ?? tr("The secret could not be shared.", "시크릿을 공유하지 못했습니다."), detail };
  }
  if (error instanceof SecretSealError) return { code: error.code, get message() { return tr("The secret could not be sealed.", "시크릿을 봉인하지 못했습니다."); }, detail };
  return { code: "SHARE_FAILED", get message() { return tr("The sealed secret could not be sent.", "봉인된 시크릿을 보내지 못했습니다."); }, detail };
}

/**
 * An agent's request for a secret by name. It is sealed on this device to the asking CLI's
 * one-time key and bound to the machine attach key this client pinned; a request whose machine key
 * differs from the pin is refused (`MACHINE_KEY_MISMATCH`). The native shell unlocks a saved
 * secret with biometrics inside Rust; the browser takes a one-time manual entry that is never
 * stored and is wiped once sealed.
 */
export function SecretRequestCard({ itemId, machineId, hostLabel, secretMeta, onShare, onDeny, touch }: SecretRequestCardProps) {
  const native = isMobileCompanion();
  const pinned = readPinnedMachineAttachKey(machineId);
  const keyMatches = pinned !== null && pinned === secretMeta.machineAttachPubkeyB64;
  const [phase, setPhase] = useState<Phase>({ kind: "idle" });
  const [saved, setSaved] = useState<boolean | null>(native ? null : false);
  const [hasValue, setHasValue] = useState(false);
  const valueRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    if (!native) return;
    let live = true;
    nativeSecretStore.listNames().then(
      (names) => live && setSaved(names.includes(secretMeta.name)),
      () => live && setSaved(false),
    );
    return () => {
      live = false;
    };
  }, [native, secretMeta.name]);

  const wipeInput = () => {
    if (valueRef.current) valueRef.current.value = "";
    setHasValue(false);
  };

  const share = async () => {
    if (!keyMatches || pinned === null || phase.kind === "working" || phase.kind === "shared") return;
    setPhase({ kind: "working" });
    try {
      let envelope: SealedSecretEnvelope;
      if (native) {
        if (!saved) {
          const value = valueRef.current?.value ?? "";
          wipeInput();
          await nativeSecretStore.save(secretMeta.name, value);
          setSaved(true);
        }
        envelope = await nativeSecretStore.approveAndSeal({
          itemId,
          secretName: secretMeta.name,
          recipientEphemeralPubkeyB64: secretMeta.ephemeralPubkeyB64,
          pinnedMachineAttachPubkeyB64: pinned,
          hostLabel,
        });
      } else {
        const plaintext = valueRef.current?.value ?? "";
        wipeInput();
        envelope = await sealSecret({
          machineAttachPubkeyB64: pinned,
          itemId,
          secretName: secretMeta.name,
          recipientEphemeralPubkeyB64: secretMeta.ephemeralPubkeyB64,
          plaintext,
        });
      }
      await onShare(envelope);
      setPhase({ kind: "shared" });
    } catch (error) {
      wipeInput();
      setPhase({ kind: "error", ...describeError(error) });
    }
  };

  const needsEntry = !native || saved === false;
  const busy = phase.kind === "working";
  const done = phase.kind === "shared";
  const canShare = keyMatches && !busy && !done && (needsEntry ? hasValue : saved === true);
  const shareLabel = native
    ? saved === false
      ? tr("Save and approve with Face ID / Biometrics", "저장하고 Face ID / 생체 인식으로 승인")
      : tr("Approve with Face ID / Biometrics", "Face ID / 생체 인식으로 승인")
    : tr("Seal and share once", "봉인해서 한 번만 공유");

  return (
    <section
      data-testid="secret-request-card"
      aria-label={tr(`Secret request: ${secretMeta.name}`, `시크릿 요청: ${secretMeta.name}`)}
      className={cn(
        "flex flex-col gap-3 rounded-lg border border-border bg-card text-card-foreground",
        touch ? "p-4 text-phone-body" : "p-3 text-sm",
      )}
    >
      <header className="flex items-start gap-2">
        <KeyRound aria-hidden className="mt-0.5 size-4 shrink-0 text-muted-foreground" />
        <div className="min-w-0">
          <p className="font-medium text-foreground">
            <span className="font-mono" data-testid="secret-request-name">{secretMeta.name}</span>
          </p>
          <p className="text-muted-foreground">{`Requested by ${hostLabel}`}</p>
        </div>
      </header>

      {!keyMatches && (
        <p
          role="alert"
          data-testid="secret-request-key-mismatch"
          data-code="MACHINE_KEY_MISMATCH"
          className="flex items-start gap-2 rounded-md bg-status-warning-container px-3 py-2 text-status-warning-on"
        >
          <ShieldAlert aria-hidden className="mt-0.5 size-4 shrink-0" />
          <span>
            {pinned === null
              ? tr("This machine's key is not pinned on this device yet. Connect to it once before sharing secrets.", "이 컴퓨터의 키가 아직 이 기기에 등록되지 않았습니다. 시크릿을 공유하기 전에 한 번 연결하세요.")
              : tr("This machine's key does not match the one pinned on this device. Nothing will be shared.", "이 컴퓨터의 키가 이 기기에 등록된 키와 다릅니다. 아무것도 공유하지 않았습니다.")}
          </span>
        </p>
      )}

      {done ? (
        <p role="status" data-testid="secret-request-shared" className="font-medium text-foreground">
          {tr("Shared", "공유함")}
        </p>
      ) : (
        <>
          {needsEntry && (
            <label className="flex flex-col gap-1">
              <span className="text-muted-foreground">
                {native ? tr("Save this secret on this device", "이 기기에 시크릿 저장") : tr("Manual one-time seal (not saved in browser)", "직접 한 번만 봉인 (브라우저에 저장 안 함)")}
              </span>
              <input
                ref={valueRef}
                type="password"
                autoComplete="off"
                spellCheck={false}
                aria-label={tr(`Value for ${secretMeta.name}`, `${secretMeta.name} 값`)}
                disabled={!keyMatches || busy}
                onChange={(event) => setHasValue(event.currentTarget.value.length > 0)}
                className={cn(
                  "rounded-md border border-input bg-background px-2.5 font-mono text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50",
                  touch ? "min-h-11 text-phone-input" : "h-8 text-sm",
                )}
              />
            </label>
          )}

          {phase.kind === "error" && (
            <div data-testid="secret-request-error" data-code={phase.code}>
              <ErrorNote error={{ text: phase.message, detail: phase.detail }} />
            </div>
          )}

          <div className="flex flex-wrap gap-2">
            <button
              type="button"
              onClick={() => void share()}
              disabled={!canShare}
              className={cn(
                "rounded-md bg-primary px-3 font-medium text-primary-foreground hover:bg-primary/90 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:pointer-events-none disabled:opacity-50",
                touch ? "min-h-11" : "h-8",
              )}
            >
              {busy ? tr("Sharing…", "공유 중…") : shareLabel}
            </button>
            <button
              type="button"
              onClick={() => {
                wipeInput();
                onDeny();
              }}
              disabled={busy}
              className={cn(
                "rounded-md border border-border px-3 text-foreground hover:bg-muted focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50",
                touch ? "min-h-11" : "h-8",
              )}
            >
              {tr("Deny / Cancel", "거부 / 취소")}
            </button>
          </div>
        </>
      )}
    </section>
  );
}
