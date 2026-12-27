// The start screen of a phone with no paired computer: sign in, or use mail on its own.
import { ArrowLeft, Mail } from "lucide-react";
import type { ReactNode } from "react";
import { cn } from "../lib/cn";
import { MailSourcePane } from "./MailSourcePane";
import { MailUnreadBadge, remoteMailLabels } from "./RemoteMailSurface";
import type { LocalMail } from "./useLocalMail";

export function UnpairedMailStart({ local, open, onOpenChange, children }: {
  readonly local: LocalMail;
  readonly open: boolean;
  readonly onOpenChange: (open: boolean) => void;
  /** The sign-in screen. */
  readonly children: ReactNode;
}) {
  const labels = remoteMailLabels();
  if (!local.transport) return <>{children}</>;
  const tab = "relative flex min-h-11 min-w-0 flex-1 items-center justify-center gap-2 px-2 text-sm font-medium focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring";
  return (
    <div className="flex h-[100dvh] min-h-0 flex-col bg-chat-screen px-safe text-chat-foreground">
      {open ? (
        <div className="flex min-h-0 flex-1 flex-col pt-[env(safe-area-inset-top)]">
          {local.hasAccounts ? null : (
            <button type="button" data-testid="unpaired-mail-back" onClick={() => onOpenChange(false)} className="flex min-h-11 shrink-0 items-center gap-2 self-start px-3 text-sm">
              <ArrowLeft aria-hidden="true" className="size-4" />
              {labels.back}
            </button>
          )}
          <MailSourcePane local={local} paired={null} selected="local" onSelect={() => {}} host="remote-phone" />
        </div>
      ) : null}
      {/* Stays mounted while Mail is open, so a sign-in link being waited for is not forgotten. */}
      <div className={cn("min-h-0 flex-1 flex-col overflow-y-auto [&>.remote-app-root]:min-h-0 [&>.remote-app-root]:flex-1", open ? "hidden" : "flex")}>
        {children}
        <div className="shrink-0 px-4 pb-4">
          <button
            type="button"
            data-testid="unpaired-add-mail"
            onClick={() => onOpenChange(true)}
            className="mx-auto flex min-h-11 w-full max-w-sm items-center justify-center gap-2 rounded-lg border border-chat-border px-4 py-2 text-sm font-medium focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          >
            <Mail aria-hidden="true" className="size-4 shrink-0" />
            {local.hasAccounts ? labels.openLocal : labels.addAccount}
          </button>
        </div>
      </div>
      {local.hasAccounts ? (
        <nav aria-label="Primary tabs" className="flex shrink-0 border-t border-chat-border/45 pb-[max(0.5rem,env(safe-area-inset-bottom))] pt-1">
          <button type="button" data-testid="unpaired-nav-start" aria-current={open ? undefined : "page"} onClick={() => onOpenChange(false)} className={cn(tab, open && "text-chat-foreground-tertiary")}>
            {labels.signIn}
          </button>
          <button type="button" data-testid="unpaired-nav-mail" aria-current={open ? "page" : undefined} onClick={() => onOpenChange(true)} className={cn(tab, !open && "text-chat-foreground-tertiary")}>
            <Mail aria-hidden="true" className="size-5 shrink-0" />
            {labels.tab}
            <MailUnreadBadge count={local.unread} />
          </button>
        </nav>
      ) : null}
    </div>
  );
}
