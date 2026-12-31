import { useMemo, useState, type ReactNode } from 'react';

import { STALE_DECISION_MESSAGE, type PanelActions } from '../../lib/supervisorPanel/actions';
import type { DecisionView } from '../../lib/supervisorPanel/model';
import { tr } from '../../mail/app/i18n/language';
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
  const grace = useGraceAction<{ index: number; text?: string }>(graceMs);
  const custom = decision.customOptionIndex;
  const options = useMemo(() => {
    const byIndex = [...decision.options].sort((a, b) => a.index - b.index);
    // The row a typed answer goes to is the reply field, not a button. It is always the last row.
    return byIndex.filter((option) => option.index !== custom).map((option) => option.label);
  }, [decision.options, custom]);
  const send = async ({ index, text }: { index: number; text?: string }) => {
    setPending(true);
    setError(null);
    const target = { sessionRef: decision.sessionRef, promptId: decision.promptId, screenRevision: decision.screenRevision };
    const result = text === undefined ? await actions.answer(target, index) : await actions.reply!(target, text);
    setPending(false);
    if (!result.ok) {
      setError(result.stale ? tr(STALE_DECISION_MESSAGE, '그 프롬프트가 바뀌어 답변을 보내지 않았습니다.') : result.message);
    }
  };
  const answer = (index: number, text?: string) => {
    if (pending) return;
    setError(null);
    grace.queue({ index, text }, (queued) => void send(queued));
  };
  const takesText = custom !== undefined && actions.reply !== undefined;
  // An approval names its own reply row ("Deny with feedback"); a question's is just an answer.
  const replyLabel = decision.options.find((option) => option.index === custom)?.label;
  const recommended = decision.options.find((option) => option.recommended);
  return (
    <DecisionCard
      touch={touch}
      sessionName={decision.sessionTitle}
      computer={decision.hostLabel ?? ''}
      question={decision.question}
      command={decision.command}
      options={options}
      recommendation={{ index: recommended?.index ?? null, reason: decision.reason }}
      onAnswer={(index) => answer(index)}
      {...(takesText ? { allowFreeText: true, replyLabel, onReply: (text: string) => answer(custom, text) } : {})}
      onOpenTerminal={() => actions.openSession(decision.sessionRef)}
      pending={pending}
      error={error}
      showShortcuts={showShortcuts}
      queued={
        grace.queued !== null
          ? {
              index: grace.queued.index,
              label: grace.queued.text ?? options[grace.queued.index] ?? '',
              secondsLeft: grace.secondsLeft,
            }
          : null
      }
      onCancelQueued={grace.cancel}
      onSendQueuedNow={grace.flush}
      {...(decision.origin === 'inboxSecret' && renderSecretRequest ? { origin: decision.origin, renderSecretRequest } : {})}
    />
  );
}
