// Lane 10 (plan goat-supervisor-lease-chat-ui rev 4) implements this body: the child threads of a
// thread, folded to one row each with their latest reply. The props are frozen by task 1.
import type { FoldedChildSummary } from "../../lib/supervisorChatTypes";

export type FoldedChildrenSectionProps = {
  readonly items: readonly FoldedChildSummary[];
  readonly onOpenChild: (threadId: string) => void;
  readonly defaultOpen?: boolean;
  readonly variant: "desktop" | "mobile";
};

export function FoldedChildrenSection(_props: FoldedChildrenSectionProps) {
  return null;
}
