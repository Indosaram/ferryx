// Lane 10 (plan goat-supervisor-lease-chat-ui rev 4) implements this body: thread list, turn feed
// (queued / running / completed / error, queued sends drawn from the outbox), harness selector,
// runtime stamp pills, folded children, the synced memory drawer, and a composer that creates a
// requestId per send and reuses it on retry. The props are frozen by task 1; the desktop
// workspace and the phone panel both render this component.
import type { SupervisorChatClient } from "../../lib/supervisorChat";

export type SupervisorChatSurfaceProps = {
  readonly client: SupervisorChatClient;
  readonly variant: "desktop" | "mobile";
  /** Opens this thread (a chat deep link); later changes open the new one. */
  readonly threadId?: string | null;
  readonly onThreadChange?: (threadId: string | null) => void;
  /** New threads bind to this project. */
  readonly projectBinding?: string | null;
  /** Set while the supervisor holder is unreachable: creating a thread is disabled with this reason. */
  readonly holderUnavailableReason?: string | null;
  /** The machine holding queued sends, named beside a queued turn. */
  readonly queueMachineLabel?: string | null;
  /** The workspace is read-only (a stale view): nothing can be sent. */
  readonly readOnly?: boolean;
  readonly className?: string;
};

export function SupervisorChatSurface(_props: SupervisorChatSurfaceProps) {
  return null;
}
