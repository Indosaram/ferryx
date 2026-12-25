import { useCallback, useEffect, useRef, useState } from "react";

import { adoptAccountSession } from "../../lib/accountPairing";
import { getAccountEnrollmentStatus, type AccountEnrollmentStatus } from "../../lib/tauri";
import { getConfiguredAccountOrigin, getStoredAccountSessionToken } from "../../remote/accountSession";
import { AccountSignIn } from "../settings/AccountSignIn";
import { WizardRow, WizardRowList, WizardStatus } from "./WizardPrimitives";

/**
 * Signing in is the whole step. There is no enrollment code to read out and no second "link"
 * action: the account session is handed to the daemon, which enrolls this computer when it has
 * to and pairs it with the account.
 */
export type AccountStepDeps = {
  loadStatus: () => Promise<AccountEnrollmentStatus>;
  readToken: (origin: string) => string | null;
  adopt: (origin: string, token: string | null) => Promise<void>;
};

const DEFAULT_DEPS: AccountStepDeps = {
  loadStatus: getAccountEnrollmentStatus,
  readToken: getStoredAccountSessionToken,
  adopt: adoptAccountSession,
};

export type AccountStepProps = {
  origin?: string;
  deps?: Partial<AccountStepDeps>;
  onLinked?: () => void;
};

type Phase =
  | { kind: "loading" }
  | { kind: "linking" }
  | { kind: "linked" }
  | { kind: "signed-out" }
  | { kind: "error"; message: string };

export function AccountStep({ origin, deps, onLinked }: AccountStepProps): JSX.Element {
  const accountOrigin = origin ?? getConfiguredAccountOrigin();
  const depsRef = useRef<AccountStepDeps>({ ...DEFAULT_DEPS, ...deps });
  const onLinkedRef = useRef(onLinked);
  onLinkedRef.current = onLinked;
  const mountedRef = useRef(true);
  const [phase, setPhase] = useState<Phase>({ kind: "loading" });

  const link = useCallback(async () => {
    setPhase({ kind: "linking" });
    try {
      await depsRef.current.adopt(accountOrigin, depsRef.current.readToken(accountOrigin));
      if (!mountedRef.current) return;
      setPhase({ kind: "linked" });
      onLinkedRef.current?.();
    } catch (error) {
      if (!mountedRef.current) return;
      const message =
        error instanceof Error
          ? error.message
          : typeof error === "object" && error !== null && "message" in error && typeof error.message === "string"
            ? error.message
            : "Could not link this computer to your account.";
      setPhase({ kind: "error", message });
    }
  }, [accountOrigin]);

  useEffect(() => {
    mountedRef.current = true;
    depsRef.current
      .loadStatus()
      .catch(() => ({ enrolled: false, accountOrigin: null, enrolledAt: null }))
      .then((status) => {
        if (!mountedRef.current) return;
        if (status.enrolled) {
          setPhase({ kind: "linked" });
          onLinkedRef.current?.();
          return;
        }
        const token = depsRef.current.readToken(accountOrigin);
        if (token) {
          void link();
        } else {
          setPhase({ kind: "signed-out" });
        }
      });
    return () => {
      mountedRef.current = false;
    };
  }, [accountOrigin, link]);

  if (phase.kind === "signed-out") {
    return (
      <AccountSignIn
        origin={accountOrigin}
        onSignIn={() => {
          void link();
        }}
      />
    );
  }

  const status =
    phase.kind === "linked"
      ? <WizardStatus tone="success" label="Linked" />
      : phase.kind === "error"
        ? <WizardStatus tone="warning" label="Link failed" />
        : <WizardStatus tone="neutral" label={phase.kind === "linking" ? "Linking…" : "Checking…"} />;

  return (
    <div data-testid="onboarding-account" data-phase={phase.kind} className="space-y-3">
      <WizardRowList>
        <WizardRow
          testId="onboarding-account-this-computer"
          title="This computer"
          description="Linked computers show up in the worktree picker on your phone."
          status={status}
        />
      </WizardRowList>
      {phase.kind === "error" ? (
        <div role="alert" className="flex items-center justify-between gap-2 text-[12px] text-status-warning">
          <span>{phase.message}</span>
          <button
            type="button"
            className="shrink-0 underline hover:text-foreground"
            onClick={() => void link()}
          >
            Retry
          </button>
        </div>
      ) : null}
    </div>
  );
}
