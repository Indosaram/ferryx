// The desktop's answer to an agent's secret request (`inboxSecret`): the requester and secret
// name, a one-time manual seal when this computer has pinned the asking machine's key, the way
// to approve it with biometrics on the phone instead, and Deny. Only the sealed envelope leaves.
import { Smartphone } from "lucide-react";
import { useCallback, useState, type ReactNode } from "react";

import type { PanelSnapshot } from "../../lib/supervisorPanel/contract";
import { inboxAnswerRequest, type DecisionView } from "../../lib/supervisorPanel/model";
import type { SessionTriagePort } from "../../lib/supervisorPanel/usePanelAttention";
import type { SealedSecretEnvelope } from "../../remote/secretSeal";
import { SecretRequestCard } from "./SecretRequestCard";

import { tr } from "../../mail/app/i18n/language";
export const PHONE_APPROVAL_HINT = "Or approve it with Face ID / fingerprint in the Ferryx mobile app, where the secret is saved.";

async function shareSealed(port: SessionTriagePort, askId: string, envelope: SealedSecretEnvelope): Promise<void> {
  const request = inboxAnswerRequest(askId, "", port.newRequestId?.() ?? globalThis.crypto.randomUUID());
  const result = await port.send({ ...request, body: { ...request.body, sealedPayload: envelope } });
  if (!result.ok) throw new Error(result.code);
}

/**
 * The `renderSecretRequest` for a decision, or undefined when the decision is not a secret
 * request or there is no port to answer through (the option card is drawn instead).
 */
export function useDesktopSecretRequest(
  snapshot: PanelSnapshot | null | undefined,
  port: SessionTriagePort | null | undefined,
): (decision: DecisionView) => (() => ReactNode) | undefined {
  const [denied, setDenied] = useState<ReadonlySet<string>>(() => new Set());
  return useCallback(
    (decision: DecisionView) => {
      if (decision.origin !== "inboxSecret" || !port || !snapshot) return undefined;
      const secretMeta = snapshot.decisions.find((escalation) => escalation.prompt.promptId === decision.promptId)?.prompt.secretMeta;
      const session = snapshot.sessions.find((candidate) => candidate.sessionRef === decision.sessionRef);
      return () => {
        if (denied.has(decision.promptId)) {
          return (
            <p role="status" data-testid="secret-request-denied" className="px-1 text-xs text-muted-foreground">
              {tr("Denied. Nothing was shared.", "거부했습니다. 아무것도 공유하지 않았습니다.")}
            </p>
          );
        }
        const deny = () => setDenied((current) => new Set(current).add(decision.promptId));
        return (
          <div data-testid="desktop-secret-request" className="flex flex-col gap-2">
            {secretMeta && session ? (
              <SecretRequestCard
                itemId={decision.promptId}
                machineId={session.hostId}
                hostLabel={decision.hostLabel ?? session.hostLabel}
                secretMeta={secretMeta}
                onShare={(envelope) => shareSealed(port, decision.promptId, envelope)}
                onDeny={deny}
              />
            ) : (
              <section
                data-testid="secret-request-card"
                aria-label={tr("Secret request", "시크릿 요청")}
                className="flex flex-col gap-2 rounded-lg border border-border bg-card p-3 text-sm text-card-foreground"
              >
                <p className="font-medium text-foreground">{`${decision.sessionTitle} asks for a secret`}</p>
                <p className="text-muted-foreground">{decision.question}</p>
                <button
                  type="button"
                  onClick={deny}
                  className="h-8 self-start rounded-md border border-border px-3 text-foreground hover:bg-muted focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                >
                  {tr("Deny / Cancel", "거부 / 취소")}
                </button>
              </section>
            )}
            <p data-testid="secret-request-phone-hint" className="flex items-start gap-1.5 px-1 text-xs text-muted-foreground">
              <Smartphone aria-hidden className="mt-0.5 size-3.5 shrink-0" />
              <span>{PHONE_APPROVAL_HINT}</span>
            </p>
          </div>
        );
      };
    },
    [denied, port, snapshot],
  );
}
