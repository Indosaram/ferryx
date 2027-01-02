import { useRef, useState } from "react";

import { strings } from "../../../strings";
import { haptic, Row, RowGroup } from "../../../ui";
import { useWorktreeActions } from "../../worktrees/useWorktreeActions";
import type { ChatLane } from "../transcript/contract";
import { type Continuing, continuationsOf, continueChat } from "./launch";
import { useWhere } from "./useWhere";

/** Offers the conversation in a session of its own. `before` closes the sheet it is in; without it, this stands above the message box. */
export function Continuation({ lane, before }: { lane: ChatLane; before?: () => void }) {
  const { machine, session, capabilities } = lane;
  const at = useWhere(machine, { session: session.sessionId });
  const { show } = useWorktreeActions();
  const [busy, setBusy] = useState(false);
  const [problem, setProblem] = useState<string | null>(null);
  const once = useRef(false);
  const say = strings.chatWriting.continueChat;
  const entry = at?.place.sessions.find(({ sessionId }) => sessionId === session.sessionId);
  if (!at || !entry) return null;
  const offered = continuationsOf({ ...entry, providerSession: session.providerSession }, capabilities);
  // A copy of a chat that runs is offered in its settings only.
  if (offered.length === 0 || (!before && entry.running)) return null;
  const go = async (chosen: Continuing) => {
    if (once.current || !at.where) return;
    once.current = true;
    haptic("commit");
    setBusy(true);
    setProblem(null);
    const result = await continueChat(at.where, chosen);
    setBusy(false);
    // Without an answer a second one could run beside it: the sessions tell.
    once.current = result.state === "unknown";
    if (result.state !== "started") return setProblem(result.message);
    before?.();
    show(at.target(result));
  };
  return (
    <RowGroup title={say.title} footer={problem ?? undefined}>
      {offered.map((chosen) => <Row key={chosen.mode} testID={`continue-${chosen.mode}`} icon="branch" title={say[chosen.mode]} disabled={busy || !at.where || problem === say.unknown} onPress={() => void go(chosen)} />)}
    </RowGroup>
  );
}
