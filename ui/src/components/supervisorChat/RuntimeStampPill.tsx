// Lane 10 (plan goat-supervisor-lease-chat-ui rev 4) implements this body: harness kind, model or
// CLI, executing machine, BYOK provider/env var status and duration. The props are frozen by task 1.
import type { RuntimeStamp } from "../../lib/supervisorChatTypes";

export type RuntimeStampPillProps = {
  readonly stamp: RuntimeStamp;
  /** The assistant turn's run time; null while running or when unknown. */
  readonly durationMs?: number | null;
  /** One line for the phone's turn rows. */
  readonly compact?: boolean;
};

export function RuntimeStampPill(_props: RuntimeStampPillProps) {
  return null;
}
