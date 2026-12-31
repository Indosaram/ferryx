import { useCallback, useEffect, useRef, useState } from "react";

import { adoptAccountSession } from "../../lib/accountPairing";
import { getAccountEnrollmentStatus, type AccountEnrollmentStatus } from "../../lib/tauri";
import { plainError, type PlainError } from "../../lib/userFacingError";
import { tr } from "../../mail/app/i18n/language";
import { getConfiguredAccountOrigin, getStoredAccountSessionToken } from "../../remote/accountSession";
import { AccountSignIn } from "../settings/AccountSignIn";
import { ErrorNote } from "../ui/ErrorNote";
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
  | { kind: "error"; error: PlainError };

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
      setPhase({
        kind: "error",
        error: plainError(error, tr("Could not link this computer to your account.", "이 컴퓨터를 계정에 연결하지 못했습니다.")),
      });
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
      ? <WizardStatus tone="success" label={tr("Linked", "연결됨")} />
      : phase.kind === "error"
        ? <WizardStatus tone="warning" label={tr("Link failed", "연결 실패")} />
        : <WizardStatus tone="neutral" label={phase.kind === "linking" ? tr("Linking…", "연결하는 중…") : tr("Checking…", "확인하는 중…")} />;

  return (
    <div data-testid="onboarding-account" data-phase={phase.kind} className="space-y-3">
      <WizardRowList>
        <WizardRow
          testId="onboarding-account-this-computer"
          title={tr("This computer", "이 컴퓨터")}
          description={tr("Linked computers show up in the worktree picker on your phone.", "연결된 컴퓨터는 휴대폰의 워크트리 선택 화면에 표시됩니다.")}
          status={status}
        />
      </WizardRowList>
      {phase.kind === "error" ? (
        <div className="flex items-start justify-between gap-2 text-[12px] text-status-warning">
          <ErrorNote error={phase.error} className="text-status-warning" />
          <button
            type="button"
            className="shrink-0 underline hover:text-foreground"
            onClick={() => void link()}
          >
            {tr("Retry", "다시 시도")}
          </button>
        </div>
      ) : null}
    </div>
  );
}
