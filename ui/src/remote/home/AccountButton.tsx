// The Account entry each phone home destination's header carries.
import { UserRound } from "lucide-react";

export function AccountButton({ onOpen }: { readonly onOpen: () => void }) {
  return (
    <button
      type="button"
      aria-label="Account"
      title="Account"
      data-testid="account-open"
      onClick={onOpen}
      className="grid size-11 shrink-0 place-items-center rounded-full text-chat-link transition-colors hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
    >
      <span className="grid size-[34px] place-items-center rounded-full bg-chat-surface-raised">
        <UserRound aria-hidden="true" className="size-[17px]" />
      </span>
    </button>
  );
}
