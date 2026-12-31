import { useEffect, useRef, useState, type FormEvent } from "react";
import { AlertCircle, CheckCircle2, Mail } from "lucide-react";
import {
  AccountSessionError,
  consumeLogin,
  isTerminalLoginPollError,
  pollLogin,
  requestLogin,
  storeAccountSessionToken,
} from "../../remote/accountSession";
import { DEFAULT_RELAY_ORIGIN } from "../../lib/pairedHostInventory";
import { errorDetail, plainError, type PlainError } from "../../lib/userFacingError";
import { tr } from "../../mail/app/i18n/language";
import { Button } from "../ui/button";
import { ErrorNote } from "../ui/ErrorNote";
import { Input } from "../ui/input";
import { Label } from "../ui/label";

export interface AccountSignInProps {
  origin?: string;
  onSignIn?: (token: string, email: string) => void;
  className?: string;
}

const LOGIN_POLL_INTERVAL_MS = 2000;
const LOGIN_POLL_TIMEOUT_MS = 10 * 60 * 1000; // 10 minutes (TTL 600s)

/** Poll error codes after which the emailed link can never work again, so a resend is the only path. */
const RESENDABLE_ERROR_CODES = new Set([
  "EXPIRED",
  "LOGIN_HANDLE_INVALID",
  "LOGIN_CODE_USED",
  "LOGIN_CODE_EXPIRED",
  "LOGIN_CODE_EXPIRED_OR_UNKNOWN",
]);

/**
 * The emailed link is `{origin}/login?code=<code>`; accept the whole link or the bare code,
 * since the email only ever shows the link.
 */
export function loginCodeFromInput(input: string): string {
  const trimmed = input.trim();
  try {
    const url = new URL(trimmed);
    return (url.searchParams.get("code") ?? url.searchParams.get("login") ?? "").trim();
  } catch {
    return trimmed;
  }
}

function readErrorCode(err: unknown): string | null {
  if (err instanceof AccountSessionError) return err.code;
  if (
    err &&
    typeof err === "object" &&
    "code" in err &&
    typeof (err as { code: unknown }).code === "string"
  ) {
    return (err as { code: string }).code;
  }
  return null;
}

function signInPlainError(err: unknown, lead: string): { code: string | null; error: PlainError } {
  const code = readErrorCode(err);
  if (
    code === "EXPIRED" ||
    code === "LOGIN_HANDLE_INVALID" ||
    code === "LOGIN_CODE_EXPIRED" ||
    code === "LOGIN_CODE_EXPIRED_OR_UNKNOWN"
  ) {
    return {
      code,
      error: {
        text: tr(
          "That sign-in link has expired or is no longer valid. Request a new link and try again.",
          "로그인 링크가 만료되었거나 더 이상 유효하지 않습니다. 새 링크를 요청해 다시 시도하세요.",
        ),
        detail: errorDetail(err),
      },
    };
  }
  if (code === "LOGIN_CODE_USED") {
    return {
      code,
      error: {
        text: tr(
          "That sign-in link has already been used. Request a new link to sign in.",
          "이미 사용된 로그인 링크입니다. 로그인하려면 새 링크를 요청하세요.",
        ),
        detail: errorDetail(err),
      },
    };
  }
  return { code, error: plainError(err, lead) };
}

export function AccountSignIn({
  origin = DEFAULT_RELAY_ORIGIN,
  onSignIn,
  className = "",
}: AccountSignInProps) {
  const [email, setEmail] = useState("");
  const [code, setCode] = useState("");
  const [codeRequested, setCodeRequested] = useState(false);
  /** The address the pending link went to, so an expired link can be resent without retyping it. */
  const [requestedEmail, setRequestedEmail] = useState("");
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<PlainError | string | null>(null);
  const [errorCode, setErrorCode] = useState<string | null>(null);
  const [infoMessage, setInfoMessage] = useState<string | null>(null);

  const pollTimerRef = useRef<ReturnType<typeof setInterval> | null>(null);
  const isMountedRef = useRef(true);
  const originRef = useRef(origin);
  originRef.current = origin;
  const onSignInRef = useRef(onSignIn);
  onSignInRef.current = onSignIn;

  const stopPolling = () => {
    if (pollTimerRef.current !== null) {
      clearInterval(pollTimerRef.current);
      pollTimerRef.current = null;
    }
  };

  useEffect(() => {
    isMountedRef.current = true;
    return () => {
      isMountedRef.current = false;
      stopPolling();
    };
  }, []);

  const startPolling = (loginHandle: string) => {
    stopPolling();
    const startTime = Date.now();
    let inFlight = false;

    pollTimerRef.current = setInterval(async () => {
      if (!isMountedRef.current) return;
      if (inFlight) return;

      if (Date.now() - startTime >= LOGIN_POLL_TIMEOUT_MS) {
        stopPolling();
        if (!isMountedRef.current) return;
        setError(
          tr(
            "The sign-in link has expired. Please request a new link.",
            "로그인 링크가 만료되었습니다. 새 링크를 요청해 주세요.",
          ),
        );
        setErrorCode("EXPIRED");
        setInfoMessage(null);
        return;
      }

      inFlight = true;
      try {
        const res = await pollLogin(originRef.current, loginHandle);
        if (!isMountedRef.current) return;

        if (res.status === "approved" && res.token) {
          stopPolling();
          storeAccountSessionToken(res.token, originRef.current);
          onSignInRef.current?.(res.token, res.email ?? "");
        }
      } catch (err: unknown) {
        if (!isMountedRef.current) return;

        // Distinguish terminal from transient errors: if transient (network failure,
        // fetch TypeError, 5xx server error), leave the timer running and retry silently.
        // Stopping on a transient error would abandon a login code that may already be
        // consumed server-side once the user opened the magic link.
        if (isTerminalLoginPollError(err)) {
          stopPolling();
          const { code: nextCode, error: nextError } = signInPlainError(
            err,
            tr("Couldn't check sign-in status.", "로그인 상태를 확인하지 못했습니다."),
          );
          setErrorCode(nextCode);
          setError(nextError);
        }
        // Transient errors do NOT stop polling and do NOT set error state,
        // preserving infoMessage so the automatic sign-in status remains visible.
      } finally {
        inFlight = false;
      }
    }, LOGIN_POLL_INTERVAL_MS);
  };

  useEffect(() => {
    let tokenFromUrl: string | null = null;
    const hash = window.location.hash;
    if (hash.startsWith("#login=")) {
      tokenFromUrl = new URLSearchParams(hash.slice(1)).get("login");
    } else if (hash.startsWith("#account_token=")) {
      tokenFromUrl = new URLSearchParams(hash.slice(1)).get("account_token");
    }
    if (!tokenFromUrl && window.location.search) {
      const searchParams = new URLSearchParams(window.location.search);
      tokenFromUrl =
        searchParams.get("login") ??
        searchParams.get("account_token") ??
        searchParams.get("code");
    }

    if (tokenFromUrl && tokenFromUrl.trim()) {
      stopPolling();
      const trimmed = tokenFromUrl.trim();
      setLoading(true);
      setError(null);
      setErrorCode(null);
      consumeLogin(origin, trimmed)
        .then((res) => {
          storeAccountSessionToken(res.token, origin);
          if (window.history && typeof window.history.replaceState === "function") {
            window.history.replaceState(null, "", window.location.pathname);
          }
          window.location.hash = "";
          onSignIn?.(res.token, res.email);
        })
        .catch((err: unknown) => {
          const { code: nextCode, error: nextError } = signInPlainError(
            err,
            tr("Couldn't sign in with that link.", "그 링크로 로그인하지 못했습니다."),
          );
          setErrorCode(nextCode);
          setError(nextError);
          if (window.history && typeof window.history.replaceState === "function") {
            window.history.replaceState(null, "", window.location.pathname);
          }
          window.location.hash = "";
        })
        .finally(() => {
          setLoading(false);
        });
    }
  }, [onSignIn, origin]);

  const requestLink = async (cleanEmail: string) => {
    stopPolling();
    setLoading(true);
    setError(null);
    setErrorCode(null);
    try {
      const res = await requestLogin(origin, cleanEmail);
      setCodeRequested(true);
      setRequestedEmail(cleanEmail);
      setInfoMessage(
        `Magic sign-in link sent to ${cleanEmail}. Open the link in the email; this window will sign in automatically. If it does not, paste the whole link below.`,
      );
      startPolling(res.loginHandle);
    } catch (err: unknown) {
      const { code: nextCode, error: nextError } = signInPlainError(
        err,
        tr("Couldn't send the sign-in link.", "로그인 링크를 보내지 못했습니다."),
      );
      setErrorCode(nextCode);
      setError(nextError);
    } finally {
      setLoading(false);
    }
  };

  const handleRequestMagicLink = async (e: FormEvent) => {
    e.preventDefault();
    const cleanEmail = email.trim();
    if (!cleanEmail || loading) return;
    await requestLink(cleanEmail);
  };

  const handleConsumeCode = async (e: FormEvent) => {
    e.preventDefault();
    const cleanCode = loginCodeFromInput(code);
    if (!cleanCode || loading) return;

    setLoading(true);
    setError(null);
    setErrorCode(null);
    try {
      const res = await consumeLogin(origin, cleanCode);
      stopPolling();
      storeAccountSessionToken(res.token, origin);
      onSignIn?.(res.token, res.email);
    } catch (err: unknown) {
      const { code: nextCode, error: nextError } = signInPlainError(
        err,
        tr("Couldn't sign in with that link.", "그 링크로 로그인하지 못했습니다."),
      );
      setErrorCode(nextCode);
      setError(nextError);
    } finally {
      setLoading(false);
    }
  };

  const resendEmail = requestedEmail || email.trim();
  // Only an address we already sent a link to can be resent; otherwise the email form is the path.
  const linkExpired = codeRequested && resendEmail !== "" && errorCode !== null && RESENDABLE_ERROR_CODES.has(errorCode);

  return (
    <div
      data-testid="account-sign-in"
      className={`rounded-lg border border-border bg-card p-5 space-y-4 ${className}`}
    >
      <div className="space-y-1">
        <h3 className="text-[15px] font-semibold leading-5 tracking-[-0.01em] text-foreground flex items-center gap-2">
          <Mail className="size-4 text-primary" />
          Sign in to Ferryx
        </h3>
        <p className="text-[13px] text-muted-foreground">
          Sign in with your email to view, enroll, and manage remote machines.
        </p>
      </div>

      {error ? (
        <div
          data-testid="account-signin-error"
          data-code={errorCode ?? undefined}
          className="flex items-start gap-2 rounded-md border border-destructive/50 bg-destructive/10 p-2.5 text-[13px] text-destructive"
        >
          <AlertCircle className="mt-0.5 size-4 shrink-0" />
          <ErrorNote error={error} className="flex-1 text-[13px]" />
        </div>
      ) : null}

      {infoMessage && !error ? (
        <div
          role="status"
          data-testid="account-signin-info"
          className="flex items-center gap-2 rounded-md border border-primary/30 bg-primary/10 p-2.5 text-[13px] text-foreground"
        >
          <CheckCircle2 className="size-4 shrink-0 text-primary" />
          <span>{infoMessage}</span>
        </div>
      ) : null}

      {!codeRequested ? (
        <form onSubmit={handleRequestMagicLink} className="space-y-3">
          <div className="space-y-1.5">
            <Label htmlFor="account-email" className="text-[14px] font-medium">
              Email Address
            </Label>
            <Input
              id="account-email"
              aria-label="Email Address"
              type="email"
              placeholder="name@example.com"
              value={email}
              onChange={(e) => setEmail(e.target.value)}
              disabled={loading}
              required
              className="h-8 text-[13px] max-w-sm"
            />
          </div>
          <Button
            type="submit"
            size="sm"
            className="text-[13px]"
            disabled={loading || !email.trim()}
          >
            {loading ? "Sending link…" : "Send Magic Link"}
          </Button>
        </form>
      ) : (
        <form onSubmit={handleConsumeCode} className="space-y-3">
          <div className="space-y-1.5">
            <Label htmlFor="account-code" className="text-[14px] font-medium">
              Sign-in Link
            </Label>
            <Input
              id="account-code"
              aria-label="Sign-in Link"
              type="text"
              placeholder="Paste the link from the email"
              value={code}
              onChange={(e) => setCode(e.target.value)}
              disabled={loading}
              required
              className="h-8 text-[13px] max-w-sm font-mono"
            />
          </div>
          <div className="flex items-center gap-2">
            <Button
              type="submit"
              size="sm"
              className="text-[13px]"
              disabled={loading || !code.trim()}
            >
              {loading ? "Signing in…" : "Sign In"}
            </Button>
            {linkExpired ? (
              <Button
                type="button"
                variant="secondary"
                size="sm"
                className="text-[13px]"
                disabled={loading}
                onClick={() => void requestLink(resendEmail)}
              >
                Send a new link
              </Button>
            ) : null}
            <Button
              type="button"
              variant="ghost"
              size="sm"
              className="text-[13px]"
              disabled={loading}
              onClick={() => {
                stopPolling();
                setCodeRequested(false);
                setRequestedEmail("");
                setCode("");
                setError(null);
                setErrorCode(null);
                setInfoMessage(null);
              }}
            >
              Use a different email
            </Button>
          </div>
        </form>
      )}
    </div>
  );
}
