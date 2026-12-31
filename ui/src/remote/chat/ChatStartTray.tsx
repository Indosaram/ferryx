import { ChevronDown, Laptop, Layers, Terminal } from "lucide-react";
import { cn } from "../../lib/cn";
import { tr } from "../../mail/app/i18n/language";
import { useChatDensity } from "./ChatDensityContext";

type ChatStartTrayProps = {
  readonly workspace?: string;
  readonly checkout?: string | null;
  readonly host?: string;
  readonly onOpenWorkspaces?: () => void;
  readonly onOpenTerminal?: () => void;
};

/** Under the message box of an empty chat: where its agent will work, and the way to its terminal. */
export function ChatStartTray({ workspace, checkout, host, onOpenWorkspaces, onOpenTerminal }: ChatStartTrayProps) {
  const desktop = useChatDensity() === "desktop";
  const place = [...new Set([workspace?.trim(), checkout?.trim()].filter(Boolean))].join(" · ");
  if (!place && !host && !onOpenTerminal) return null;
  const changeWorkspace = tr("Change workspace", "워크스페이스 바꾸기");
  const item = "flex h-7 min-w-0 items-center gap-1.5";
  const icon = cn("shrink-0", desktop ? "size-4" : "size-3.5");
  const button = cn(
    "rounded-md transition-colors hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
    // The row is short; the touch area still reaches 44px.
    !desktop && "relative after:absolute after:inset-x-0 after:-top-1.5 after:-bottom-2.5",
  );
  const placeBody = (
    <>
      <Layers aria-hidden="true" className={icon} />
      <span className="truncate">{place}</span>
    </>
  );
  return (
    <div data-testid="chat-start-tray" className={cn("mx-3 flex items-center rounded-b-2xl bg-chat-surface-raised/50 px-3 text-chat-foreground-secondary", desktop ? "gap-4 text-xs" : "gap-3 text-[11px]")}>
      {place ? (
        onOpenWorkspaces ? (
          <button type="button" data-testid="chat-start-workspace" aria-label={`${changeWorkspace}: ${place}`} title={changeWorkspace} onClick={onOpenWorkspaces} className={cn(item, button)}>
            {placeBody}
            <ChevronDown aria-hidden="true" className="size-3 shrink-0" />
          </button>
        ) : (
          <span className={item}>{placeBody}</span>
        )
      ) : null}
      {host ? (
        <span className={cn(item, "shrink-[99]")}>
          <Laptop aria-hidden="true" className={icon} />
          <span className="truncate">{host}</span>
        </span>
      ) : null}
      {onOpenTerminal ? (
        <button type="button" data-testid="chat-start-terminal" onClick={onOpenTerminal} className={cn(item, button, "ml-auto shrink-0")}>
          <Terminal aria-hidden="true" className={icon} />
          <span>{tr("Open terminal", "터미널 열기")}</span>
        </button>
      ) : null}
    </div>
  );
}
