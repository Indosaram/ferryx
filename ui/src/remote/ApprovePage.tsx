import React, { useEffect, useRef, useState } from "react";
import { Check, LoaderCircle, Terminal } from "lucide-react";
import { SuccessCheck } from "./motionPrimitives";
import { AccountLoginPage } from "./AccountLoginPage";
import {
  AccountSessionError,
  approveMachineRequest,
  clearStoredAccountSessionToken,
  denyMachineRequest,
  getStoredAccountSessionToken,
  lookupMachineRequest,
  normalizeUserCode,
  resolveAccountOrigin,
  type MachineRequestView,
} from "./accountSession";
import { MachineApprovalCard, machineApprovalErrorMessage, type MachineApprovalOutcome } from "../components/settings/remote/MachineApprovalCard";
import { Button } from "../components/ui/button";
import { Input } from "../components/ui/input";

export const APPROVE_ROUTE_PATH = "/approve";
/** Holds the approval code across the sign-in detour; the URL copy is removed on entry. */
export const APPROVE_PENDING_CODE_KEY = "ferryx.approve.pendingCode";

export function isApproveRoute(pathname: string): boolean {
  return pathname.replace(/\/+$/, "") === APPROVE_ROUTE_PATH;
}

function sessionStore(): Storage | null {
  try {
    return typeof window !== "undefined" ? window.sessionStorage ?? null : null;
  } catch {
    return null;
  }
}

/**
 * Reads ?code= once, keeps it in sessionStorage and strips it from the URL: AccountLoginPage
 * treats a ?code= query as a magic-link login code, so it must never see the approval code.
 */
function takeApprovalCode(): string {
  const storage = sessionStore();
  let code = "";
  try {
    code = new URLSearchParams(window.location.search).get("code")?.trim() ?? "";
  } catch {
    code = "";
  }
  if (code) {
    try {
      storage?.setItem(APPROVE_PENDING_CODE_KEY, code);
    } catch {}
    if (window.history && typeof window.history.replaceState === "function") {
      window.history.replaceState(null, "", window.location.pathname);
    }
    return code;
  }
  try {
    return storage?.getItem(APPROVE_PENDING_CODE_KEY) ?? "";
  } catch {
    return "";
  }
}

function clearStoredPendingCode(): void {
  try {
    sessionStore()?.removeItem(APPROVE_PENDING_CODE_KEY);
  } catch {}
}

interface ApprovePageProps {
  relayUrl: string;
}

/** Web approval page for /approve?code=XXXX-XXXX: sign in if needed, then approve or deny. */
export const ApprovePage: React.FC<ApprovePageProps> = ({ relayUrl }) => {
  const [initialCode] = useState(takeApprovalCode);
  const [origin, setOrigin] = useState<string | null>(null);
  const [token, setToken] = useState<string | null>(null);
  const [codeDraft, setCodeDraft] = useState(initialCode);
  const [userCode, setUserCode] = useState(initialCode ? normalizeUserCode(initialCode) : "");
  const [request, setRequest] = useState<MachineRequestView | null>(null);
  const [lookupAttempt, setLookupAttempt] = useState(0);
  const [completion, setCompletion] = useState<MachineApprovalOutcome | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    let active = true;
    void resolveAccountOrigin(relayUrl).then((resolved) => {
      if (!active) return;
      setOrigin(resolved);
      setToken(getStoredAccountSessionToken(resolved));
    });
    return () => {
      active = false;
    };
  }, [relayUrl]);

  useEffect(() => {
    if (!origin || !token || !userCode) return;
    let active = true;
    setLoading(true);
    setError(null);
    setRequest(null);
    lookupMachineRequest(origin, token, userCode)
      .then((found) => {
        if (active) setRequest(found);
      })
      .catch((err: unknown) => {
        if (!active) return;
        if (err instanceof AccountSessionError && err.code === "UNAUTHORIZED") {
          clearStoredAccountSessionToken();
          setToken(null);
          return;
        }
        setError(machineApprovalErrorMessage(err));
      })
      .finally(() => {
        if (active) setLoading(false);
      });
    return () => {
      active = false;
    };
  }, [origin, token, userCode, lookupAttempt]);

  if (!origin) {
    return (
      <main className="remote-app-root flex min-h-dvh items-center justify-center bg-background pt-[env(safe-area-inset-top)] pb-[env(safe-area-inset-bottom)] text-foreground">
        <LoaderCircle className="size-5 animate-spin motion-reduce:animate-none text-muted-foreground" aria-label="Loading" />
      </main>
    );
  }

  if (!token) {
    return (
      <AccountLoginPage
        relayUrl={relayUrl}
        onLoginSuccess={(tok) => {
          if (mountedRef.current) setToken(tok);
        }}
      />
    );
  }

  const submitCode = (e: React.FormEvent) => {
    e.preventDefault();
    const next = normalizeUserCode(codeDraft);
    if (!next) return;
    try {
      sessionStore()?.setItem(APPROVE_PENDING_CODE_KEY, next);
    } catch {}
    setUserCode(next);
    setLookupAttempt((attempt) => attempt + 1);
  };

  const clearPendingCode = () => {
    clearStoredPendingCode();
    setCodeDraft("");
    setUserCode("");
    setRequest(null);
    setCompletion(null);
    setError(null);
    setLoading(false);
  };

  const signOut = () => {
    clearStoredAccountSessionToken();
    setRequest(null);
    setCompletion(null);
    setError(null);
    setToken(null);
  };

  return (
    <main className="remote-app-root flex min-h-dvh items-start justify-center bg-background px-4 pt-[max(env(safe-area-inset-top),1rem)] pb-[max(env(safe-area-inset-bottom),1rem)] text-foreground sm:items-center sm:p-6">
      <div className="w-full max-w-sm space-y-4">
        <header className="space-y-2 pb-1">
          <p className="flex items-center gap-1.5 text-[11px] font-semibold uppercase tracking-[0.11em] text-muted-foreground">
            <span className="size-1.5 rounded-[2px] bg-primary" aria-hidden="true" />
            Ferryx
          </p>
          <h1 className="text-[22px] font-semibold leading-tight tracking-tight">Approve a computer</h1>
          <p className="text-sm leading-relaxed text-muted-foreground">
            A computer asked to join your Ferryx account. Check its details before you decide.
          </p>
        </header>

        {request ? (
          <>
            <MachineApprovalCard
              request={request}
              onApprove={() => approveMachineRequest(origin, token, request.requestId, userCode)}
              onDeny={() => denyMachineRequest(origin, token, request.requestId, userCode)}
              onDecided={(outcome) => {
                clearStoredPendingCode();
                setCompletion(outcome);
              }}
            />
            {completion ? (
              <div data-testid="approve-page-done" className="space-y-2 rounded-xl border border-border bg-muted/20 p-4">
                <p className="flex items-center gap-2 text-sm font-medium text-foreground">
                  {/* onDecided runs only after the backend answered, so the tick draws once for a confirmed approval. */}
                  {completion === "approved" ? (
                    <SuccessCheck className="size-4 text-status-success" />
                  ) : (
                    <Check className="size-4 text-status-success" aria-hidden="true" />
                  )}
                  {completion === "approved" ? "Computer approved" : "Request denied"}
                </p>
                <p className="flex items-start gap-2 text-[13px] leading-relaxed text-muted-foreground">
                  <Terminal className="mt-0.5 size-3.5 shrink-0" aria-hidden="true" />
                  <span>
                    {completion === "approved"
                      ? "You are not signed in here. Go back to the terminal on that computer — it finishes enrolling on its own, and you can close this tab."
                      : "That computer was not added to your account. It can request access again from its terminal."}
                  </span>
                </p>
              </div>
            ) : null}
            <Button type="button" variant="outline" className="h-11 w-full text-sm" onClick={clearPendingCode}>
              {completion ? "Approve another computer" : "Enter a different code"}
            </Button>
          </>
        ) : (
          <form className="space-y-3" onSubmit={submitCode}>
            <label htmlFor="approve-page-code" className="block text-sm font-medium">Approval code</label>
            <Input
              id="approve-page-code"
              aria-label="Approval code"
              autoComplete="off"
              autoCapitalize="characters"
              spellCheck={false}
              maxLength={9}
              placeholder="XXXX-XXXX"
              className="h-11 font-mono text-base uppercase tracking-wider"
              disabled={loading}
              value={codeDraft}
              onChange={(e) => setCodeDraft(e.target.value)}
            />
            {loading ? (
              <p role="status" className="flex items-center gap-2 text-sm text-muted-foreground">
                <LoaderCircle className="size-4 animate-spin motion-reduce:animate-none" aria-hidden="true" />
                Looking up the computer...
              </p>
            ) : null}
            {error ? (
              <div role="alert" className="rounded-lg bg-destructive/10 p-3.5 text-sm leading-relaxed text-foreground">
                <span className="break-words">{error}</span>
              </div>
            ) : null}
            <Button type="submit" className="h-11 w-full text-sm" disabled={loading || !codeDraft.trim()}>
              Find computer
            </Button>
          </form>
        )}
        <button
          type="button"
          data-testid="approve-page-sign-out"
          onClick={signOut}
          className="flex h-11 w-full items-center justify-center rounded-lg text-sm font-medium text-muted-foreground transition-colors hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
        >
          Not your account? Sign out
        </button>
      </div>
    </main>
  );
};
