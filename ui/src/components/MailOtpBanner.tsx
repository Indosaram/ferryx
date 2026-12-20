import { useCallback, useEffect, useState } from "react";
import { Check, Copy, KeyRound, Mail, X } from "lucide-react";
import type { ActiveMailOtp } from "@/mail/useMailShellMonitor";
import { usePageHidden } from "@/lib/pageVisibility";

export interface MailOtpBannerProps {
  readonly otp: ActiveMailOtp | null;
  readonly onDismiss: () => void;
  readonly onOpenEmail: () => void;
}

function formatRemaining(expiresAtMs: number, nowMs: number): string {
  const sec = Math.max(0, Math.ceil((expiresAtMs - nowMs) / 1000));
  const min = Math.floor(sec / 60);
  const rem = sec % 60;
  return min > 0 ? `${min}:${rem.toString().padStart(2, "0")}` : `${rem}s`;
}

export function MailOtpBanner({ otp, onDismiss, onOpenEmail }: MailOtpBannerProps) {
  const [copied, setCopied] = useState(false);
  const [nowMs, setNowMs] = useState(() => Date.now());
  const pageHidden = usePageHidden();

  useEffect(() => {
    setCopied(false);
  }, [otp?.code, otp?.emailId]);

  // The countdown is only paint: it stops while the window is hidden and catches up on reveal.
  useEffect(() => {
    if (!otp || pageHidden) return;
    setNowMs(Date.now());
    const id = window.setInterval(() => setNowMs(Date.now()), 1_000);
    return () => window.clearInterval(id);
  }, [otp?.code, otp?.emailId, pageHidden]);

  const handleCopy = useCallback(async () => {
    if (!otp) return;
    try {
      await navigator.clipboard.writeText(otp.code);
      setCopied(true);
      window.setTimeout(() => onDismiss(), 1_400);
    } catch {
      // Clipboard denied — keep banner visible so user can select the code manually.
    }
  }, [otp, onDismiss]);

  if (!otp) return null;

  return (
    <div
      role="status"
      aria-live="polite"
      data-testid="mail-otp-banner"
      className="fixed top-11 right-4 z-[90] w-[320px] max-w-[calc(100vw-2rem)] rounded-lg border border-border bg-popover p-3 text-popover-foreground shadow-lg"
    >
      <div className="flex items-start justify-between gap-2">
        <div className="flex min-w-0 items-center gap-2">
          <div className="flex size-7 shrink-0 items-center justify-center rounded-md bg-secondary text-foreground">
            <KeyRound className="size-3.5" aria-hidden="true" />
          </div>
          <div className="min-w-0">
            <div className="truncate text-[12px] font-medium text-foreground">
              {otp.sender || "Verification code"}
            </div>
            <div className="truncate text-[11px] text-muted-foreground">
              {otp.subject || "One-time passcode"}
            </div>
          </div>
        </div>
        <button
          type="button"
          onClick={onDismiss}
          aria-label="Dismiss verification code"
          className="flex size-6 shrink-0 items-center justify-center rounded-md text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
        >
          <X className="size-3.5" />
        </button>
      </div>

      <div className="mt-2.5 flex items-center justify-between gap-2 rounded-md border border-border bg-background px-2.5 py-1.5">
        <span
          data-testid="mail-otp-code"
          className="select-all font-mono text-[16px] font-semibold tracking-[0.14em] tabular-nums text-foreground"
        >
          {otp.code}
        </span>
        <span className="text-[11px] tabular-nums text-muted-foreground">
          {formatRemaining(otp.expiresAtMs, nowMs)}
        </span>
      </div>

      <div className="mt-2.5 flex items-center justify-end gap-1.5">
        <button
          type="button"
          onClick={onOpenEmail}
          className="inline-flex h-7 items-center gap-1.5 rounded-md px-2 text-[11.5px] font-medium text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
        >
          <Mail className="size-3.5" />
          Open email
        </button>
        <button
          type="button"
          onClick={() => void handleCopy()}
          data-testid="mail-otp-copy-button"
          className="inline-flex h-7 items-center gap-1.5 rounded-md bg-primary px-2.5 text-[11.5px] font-medium text-primary-foreground transition-opacity hover:opacity-90"
        >
          {copied ? <Check className="size-3.5" /> : <Copy className="size-3.5" />}
          {copied ? "Copied" : "Copy code"}
        </button>
      </div>
    </div>
  );
}
