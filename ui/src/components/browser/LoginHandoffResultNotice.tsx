import { AlertTriangle, Check, KeyRound, Monitor, X } from "lucide-react";

import {
  formatLoginHandoffHeadline,
  type LoginHandoffResult,
} from "../../lib/browserLoginHandoff";

export type LoginHandoffResultNoticeProps = {
  machineName: string;
  result: LoginHandoffResult;
  onViewLiveOnMachine?: () => void;
  onSignInWithVault?: () => void;
  onDismiss?: () => void;
};

/**
 * Non-blocking status notice shown after handing one site's login to another machine.
 *
 * When the target reports `"refused"` (e.g. device-bound or token-bound session cookies),
 * offers both `"View live on <machine>"` and `"Sign in with Vault"` actions.
 */
export function LoginHandoffResultNotice({
  machineName,
  result,
  onViewLiveOnMachine,
  onSignInWithVault,
  onDismiss,
}: LoginHandoffResultNoticeProps) {
  const label = machineName.trim() || "Target machine";
  const headline = formatLoginHandoffHeadline(label, result.outcome);
  const showRefusalActions = result.outcome === "refused" || result.offerLiveView || result.offerVaultSignIn;

  return (
    <div
      role="status"
      data-testid="login-handoff-result-notice"
      data-outcome={result.outcome}
      className={`maho-synced-banner maho-synced-banner--login-handoff maho-synced-banner--${result.outcome}`}
    >
      <div className="maho-synced-banner__copy">
        <span className="maho-synced-banner__label">
          {result.outcome === "works" ? (
            <Check aria-hidden="true" className="mr-1.5 inline-block h-3.5 w-3.5" />
          ) : (
            <AlertTriangle aria-hidden="true" className="mr-1.5 inline-block h-3.5 w-3.5" />
          )}
          {headline}
        </span>
        <span className="maho-synced-banner__detail">
          {`${result.registrableDomain} · profile ${result.profileId}`}
        </span>
      </div>
      <div className="maho-synced-banner__actions">
        {showRefusalActions && result.offerLiveView && onViewLiveOnMachine ? (
          <button
            type="button"
            className="maho-synced-banner__button maho-synced-banner__button--primary"
            data-testid="login-handoff-view-live"
            onClick={onViewLiveOnMachine}
          >
            <Monitor aria-hidden="true" />
            <span>{`View live on ${label}`}</span>
          </button>
        ) : null}
        {showRefusalActions && result.offerVaultSignIn && onSignInWithVault ? (
          <button
            type="button"
            className="maho-synced-banner__button"
            data-testid="login-handoff-sign-in-vault"
            onClick={onSignInWithVault}
          >
            <KeyRound aria-hidden="true" />
            <span>Sign in with Vault</span>
          </button>
        ) : null}
        {onDismiss ? (
          <button
            type="button"
            className="maho-synced-banner__icon-button"
            aria-label="Dismiss login handoff notice"
            title="Dismiss"
            data-testid="login-handoff-dismiss"
            onClick={onDismiss}
          >
            <X aria-hidden="true" />
          </button>
        ) : null}
      </div>
    </div>
  );
}
