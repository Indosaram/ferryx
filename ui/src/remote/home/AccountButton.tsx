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
      className="grid size-10 shrink-0 place-items-center rounded-full text-chat-foreground-secondary transition-colors hover:bg-chat-row-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
    >
      <UserRound aria-hidden="true" className="size-[19px]" />
    </button>
  );
}
