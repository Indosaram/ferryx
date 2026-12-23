// The Account entry each phone home destination's header carries.
import { UserRound } from "lucide-react";

import { HOME_HEADER_ICON } from "./PhoneHomeHeader";

export function AccountButton({ onOpen }: { readonly onOpen: () => void }) {
  return (
    <button
      type="button"
      aria-label="Account"
      title="Account"
      data-testid="account-open"
      onClick={onOpen}
      className={HOME_HEADER_ICON}
    >
      <UserRound aria-hidden="true" className="size-[19px]" />
    </button>
  );
}
