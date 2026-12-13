import { useMemo, useState, type ReactNode } from 'react';

import { STALE_DECISION_MESSAGE, type PanelActions } from '../../lib/supervisorPanel/actions';
import type { DecisionView } from '../../lib/supervisorPanel/model';
import { useGraceAction } from './controls';
import { DecisionCard } from './DecisionCard';

/**
 * One decision card wired to the panel's answer route: options in the prompt's own order, the
 * answer held for a grace window (Cancel / Send now) and then guarded by the screen revision the
 * owner saw, and a stale refusal shown in place. Shared by the desktop workspace, the sidebar
 * panel, the phone and the Inbox popup so all answer exactly the same way.
 */
export function LiveDecision({
  decision,
  actions,
  touch,
  showShortcuts,
  graceMs,
  renderSecretRequest,
}: {
  decision: DecisionView;
  actions: PanelActions;
  touch?: boolean;
  showShortcuts?: boolean;
  /** How long an answer is held before it is sent; the default is ACTION_GRACE_MS. */
  graceMs?: number;
  /** Draws an `inboxSecret` decision (the `SecretRequestCard`) in place of the option card. */
  renderSecretRequest?: () => ReactNode;
}) {
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const grace = useGraceAction<number>(graceMs);
  const options = useMemo(() => {
    const byIndex = [...decision.options].sort((a, b) => a.index - b.index);
    return byIndex.map((option) => option.label);
  }, [decision.options]);
  const send = async (optionIndex: number) => {
    setPending(true);
    setError(null);
    const result = await actions.answer(
      { sessionRef: decision.sessionRef, promptId: decision.promptId, screenRevision: decision.screenRevision },
      optionIndex,
    );
    setPending(false);
    if (!result.ok) setError(result.stale ? STALE_DECISION_MESSAGE : result.message);
  };
  const answer = (optionIndex: number) => {
    if (pending) return;
    setError(null);
    grace.queue(optionIndex, (index) => void send(index));
  };
  const recommended = decision.options.find((option) => option.recommended);
  return (
    <DecisionCard
      touch={touch}
      sessionName={decision.sessionTitle}
      computer={decision.hostLabel ?? ''}
      question={decision.question}
      command={decision.command}
      options={options}
      recommendation={recommended ? { index: recommended.index, reason: decision.reason } : null}
      onAnswer={answer}
      onOpenTerminal={() => actions.openSession(decision.sessionRef)}
      pending={pending}
      error={error}
      showShortcuts={showShortcuts}
      queued={
        grace.queued !== null
          ? { index: grace.queued, label: options[grace.queued] ?? '', secondsLeft: grace.secondsLeft }
          : null
      }
      onCancelQueued={grace.cancel}
      onSendQueuedNow={grace.flush}
      {...(decision.origin === 'inboxSecret' && renderSecretRequest ? { origin: decision.origin, renderSecretRequest } : {})}
    />
  );
}
