// The one header every phone home destination uses: the destination title and its trailing
// actions, pinned above the destination's own scroller.
import type { ReactNode } from "react";

import { cn } from "../../lib/cn";

/** A header action: a plain icon with a 44px target, the same on every destination. */
export const HOME_HEADER_ICON =
  "grid size-11 shrink-0 place-items-center rounded-full text-chat-foreground-secondary transition-colors hover:bg-chat-row-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50";

export function PhoneHomeHeader({ title, beside, trailing }: { readonly title: string; /** Drawn right after the title. */ readonly beside?: ReactNode; readonly trailing?: ReactNode }) {
  return (
    <header data-testid="phone-home-header" className="flex h-14 shrink-0 items-center justify-between gap-2 px-5">
      <div className="flex min-w-0 flex-1 items-center gap-1.5">
        <h1 className={cn("truncate text-[22px] font-semibold leading-7 tracking-[-0.02em] text-chat-foreground", beside ? "shrink-0" : "min-w-0")}>{title}</h1>
        {beside}
      </div>
      {/* The outer icon's centre sits 32px from the edge, on the same line as the rows' own icons. */}
      {trailing ? <div className="-mr-2.5 flex shrink-0 items-center">{trailing}</div> : null}
    </header>
  );
}
