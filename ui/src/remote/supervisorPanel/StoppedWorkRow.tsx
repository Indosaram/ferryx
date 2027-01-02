// One stopped goal on a remote surface: its title, why it stopped and what the owner can do.
import {
  StopReasonLine,
  type useStopReasonActions,
} from "../../components/supervisorPanel/StopReasonLine";
import type { WorkItem } from "../../lib/supervisorPanel/contract";

export function StoppedWorkRow({
  item,
  actions,
}: {
  readonly item: WorkItem;
  readonly actions: ReturnType<typeof useStopReasonActions>;
}) {
  return (
    <div data-testid="work-row" className="flex flex-col gap-1 px-4 py-3">
      <p className="truncate text-phone-input text-chat-foreground">{item.title}</p>
      <StopReasonLine
        touch
        blocks={item.blocks}
        handlers={actions.handlersFor(item.goalId)}
        disabled={actions.pending}
        className="text-phone-label"
      />
      {item.detail && item.detail !== item.blocks?.[0]?.detail ? (
        <p className="break-words text-phone-label text-chat-foreground-secondary">{item.detail}</p>
      ) : null}
    </div>
  );
}
