import React, { useEffect, useId, useRef, useState } from "react";
import { Check, LoaderCircle, Terminal, X } from "lucide-react";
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
import "./approveStage.css";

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

function ApproveStageBackdrop() {
  const uid = useId().replace(/:/g, "");
  const basePatternId = `approve-dots-base-${uid}`;
  const litPatternId = `approve-dots-lit-${uid}`;
  const ringGradId = `approve-ring-grad-${uid}`;
  const ringMaskId = `approve-ring-mask-${uid}`;

  return (
    <>
      <div className="approve-grid" aria-hidden="true">
        <svg
          className="approve-grid-svg"
          viewBox="0 0 1440 900"
          preserveAspectRatio="xMidYMid slice"
          focusable="false"
        >
          <defs>
            <pattern id={basePatternId} width="26" height="26" patternUnits="userSpaceOnUse">
              <circle cx="13" cy="13" r="1.25" className="approve-dot-base" />
            </pattern>
            <pattern id={litPatternId} width="26" height="26" patternUnits="userSpaceOnUse">
              <circle cx="13" cy="13" r="1.35" className="approve-dot-lit" />
            </pattern>
            <radialGradient id={ringGradId} cx="50%" cy="50%" r="50%">
              <stop offset="0%" stopColor="black" />
              <stop offset="68%" stopColor="black" />
              <stop offset="84%" stopColor="white" />
              <stop offset="100%" stopColor="black" />
            </radialGradient>
            <mask id={ringMaskId}>
              <rect width="1440" height="900" fill="black" />
              <circle
                cx="720"
                cy="396"
                r="460"
                fill={`url(#${ringGradId})`}
                className="approve-wave-ring"
              />
            </mask>
          </defs>
          <rect width="1440" height="900" fill={`url(#${basePatternId})`} />
          <rect width="1440" height="900" fill={`url(#${litPatternId})`} mask={`url(#${ringMaskId})`} />
        </svg>
      </div>
      <div className="approve-vignette" aria-hidden="true" />
    </>
  );
}

function ApproveBrandMark({ completion }: { completion?: MachineApprovalOutcome | null }) {
  return (
    <div className="approve-mark-wrap" aria-hidden="true">
      <div className="approve-mark-halo" />
      <img
        src="/icon-192.png"
        alt=""
        width={84}
        height={84}
        className="approve-mark-img"
      />
      {completion ? (
        <span
          className={
            completion === "approved"
              ? "absolute -right-1 -bottom-1 z-10 grid size-6 place-items-center rounded-full bg-status-success text-background ring-2 ring-background"
              : "absolute -right-1 -bottom-1 z-10 grid size-6 place-items-center rounded-full border border-border bg-secondary text-foreground ring-2 ring-background"
          }
        >
          {completion === "approved" ? <Check className="size-3.5 stroke-[2.6]" /> : <X className="size-3.5 stroke-[2.4]" />}
        </span>
      ) : null}
    </div>
  );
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
      <main className="remote-app-root approve-stage" data-tone="neutral" data-busy="true">
        <ApproveStageBackdrop />
        <div className="approve-mid">
          <ApproveBrandMark />
          <LoaderCircle className="size-5 animate-spin motion-reduce:animate-none text-muted-foreground" aria-label="Loading" />
        </div>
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

  const computerName = request ? request.displayName || request.machineId : "";
  const stageTone = completion === "approved"
    ? "success"
    : completion === "denied"
      ? "warning"
      : error
        ? "error"
        : "neutral";

  return (
    <main
      className="remote-app-root approve-stage"
      data-tone={stageTone}
      data-busy={loading ? "true" : undefined}
    >
      <ApproveStageBackdrop />
      <div className="approve-mid">
        <ApproveBrandMark completion={completion} />

        {request && completion ? (
          <>
            <div data-testid="approve-page-done" role="status" className="approve-copy">
              <h1>{completion === "approved" ? "Computer approved" : "Request denied"}</h1>
              <p>
                {completion === "approved"
                  ? `You are not signed in here. Go back to your terminal on ${computerName} — it finishes enrolling on its own. You can close this tab.`
                  : `${computerName} was not added to your account. It can request access again from its terminal.`}
              </p>
            </div>
            <div className="approve-act">
              <button type="button" className="approve-ghost-btn w-full" onClick={clearPendingCode}>
                Approve another computer
              </button>
              <button
                type="button"
                data-testid="approve-page-sign-out"
                onClick={signOut}
                className="approve-link-btn w-full"
              >
                Not your account? Sign out
              </button>
            </div>
          </>
        ) : request ? (
          <>
            <header className="approve-copy">
              <h1>Approve a computer</h1>
              <p>Check that the code and details match your terminal.</p>
            </header>
            {userCode ? (
              <p data-testid="approve-page-code-display" aria-label="Approval code" className="approve-code-pill">
                {userCode}
              </p>
            ) : null}
            <MachineApprovalCard
              variant="stage"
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
            <div className="flex w-full flex-col items-center gap-0.5">
              <Button type="button" variant="outline" className="h-11 w-full text-sm" onClick={clearPendingCode}>
                {completion ? "Approve another computer" : "Enter a different code"}
              </Button>
              <button
                type="button"
                data-testid="approve-page-sign-out"
                onClick={signOut}
                className="approve-link-btn w-full"
              >
                Not your account? Sign out
              </button>
            </div>
          </>
        ) : (
          <>
            <header className="approve-copy">
              <h1>Approve a computer</h1>
              <p>Enter the code shown in your terminal to review and approve it.</p>
            </header>
            <form className="approve-act" onSubmit={submitCode}>
              <div className="space-y-2">
                <label htmlFor="approve-page-code" className="block text-xs font-medium text-muted-foreground">
                  Approval code
                </label>
                <input
                  id="approve-page-code"
                  aria-label="Approval code"
                  autoComplete="off"
                  autoCapitalize="characters"
                  spellCheck={false}
                  maxLength={9}
                  placeholder="XXXX-XXXX"
                  className="approve-code-input"
                  disabled={loading}
                  value={codeDraft}
                  onChange={(e) => setCodeDraft(e.target.value)}
                />
              </div>
              {loading ? (
                <p role="status" className="flex items-center justify-center gap-2 text-sm text-muted-foreground">
                  <LoaderCircle className="size-4 animate-spin motion-reduce:animate-none" aria-hidden="true" />
                  Looking up the computer...
                </p>
              ) : null}
              {error ? (
                <div role="alert" className="rounded-[11px] bg-destructive/10 px-4 py-3 text-sm leading-relaxed text-destructive">
                  <span className="break-words">{error}</span>
                </div>
              ) : null}
              <button
                type="submit"
                className="approve-primary-btn w-full"
                disabled={loading || !codeDraft.trim()}
              >
                <span className="inline-grid place-items-center">
                  <span className="invisible col-start-1 row-start-1" aria-hidden="true">Looking up...</span>
                  <span className="col-start-1 row-start-1">{loading ? "Looking up..." : "Find computer"}</span>
                </span>
              </button>
            </form>
            <button
              type="button"
              data-testid="approve-page-sign-out"
              onClick={signOut}
              className="approve-link-btn w-full"
            >
              Not your account? Sign out
            </button>
          </>
        )}
      </div>
    </main>
  );
};
