// Lane 10 (plan goat-supervisor-lease-chat-ui rev 4) implements this body: search, scope filter,
// user-edited badge, the remember form (secret-blocked error by code), forget, and a refresh on
// every `memoryChanged` event. The props are frozen by task 1.
import type { SupervisorChatClient } from "../../lib/supervisorChat";

export type SyncedMemoryDrawerProps = {
  readonly client: SupervisorChatClient;
  readonly open: boolean;
  readonly onOpenChange: (open: boolean) => void;
  /** Scopes the list and the remember form to a project. */
  readonly projectBinding?: string | null;
  /** Offers `thread` scope for this thread. */
  readonly threadId?: string | null;
  readonly variant: "desktop" | "mobile";
};

export function SyncedMemoryDrawer(_props: SyncedMemoryDrawerProps) {
  return null;
}
