import { useRef, useState } from "react";

import { strings } from "../../../strings";
import { haptic, Row, RowGroup } from "../../../ui";
import { useWorktreeActions } from "../../worktrees/useWorktreeActions";
import type { ChatLane } from "../transcript/contract";
import { continuationOf, continueChat } from "./launch";
import type { ContinueMode } from "./shared";
import { useWhere } from "./useWhere";

/** Offers the conversation in a session of its own. `before` closes the sheet it is in. */
export function Continuation({ lane, modes = ["resume"], before }: { lane: ChatLane; modes?: readonly ContinueMode[]; before?: () => void }) {
  const { machine, session, capabilities } = lane;
  const at = useWhere(machine, { session: session.sessionId });
  const { show } = useWorktreeActions();
  const [busy, setBusy] = useState(false);
  const [problem, setProblem] = useState<string | null>(null);
  const once = useRef(false);
  const say = strings.chatWriting.continueChat;
  const entry = at?.place.sessions.find(({ sessionId }) => sessionId === session.sessionId);
  if (!at || !entry) return null;
  const affordance = continuationOf({ ...entry, providerSession: session.providerSession }, at.place.sessions, at.place.node.workspaceId, capabilities);
  const offered = affordance.availableModes.filter((mode) => modes.includes(mode));
  if (offered.length === 0) return null;
  const go = async (mode: ContinueMode) => {
    if (once.current || !at.where) return;
    once.current = true;
    haptic("commit");
    setBusy(true);
    setProblem(null);
    const result = await continueChat(at.where, affordance, mode);
    setBusy(false);
    // Without an answer a second one could run beside it: the sessions tell.
    once.current = result.state === "unknown";
    if (result.state !== "started") return setProblem(result.message);
    before?.();
    show(at.target(result));
  };
  return (
    <RowGroup title={say.title} footer={problem ?? undefined}>
      {offered.map((mode) => <Row key={mode} testID={`continue-${mode}`} icon="branch" title={say[mode]} disabled={busy || !at.where || problem === say.unknown} onPress={() => void go(mode)} />)}
    </RowGroup>
  );
}
