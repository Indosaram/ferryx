import React from "react";
import { cn } from "../../../lib/cn";
import { chatDensityClasses, useChatDensity } from "../ChatDensityContext";
import type { ReferenceComposerCapabilities } from "../referenceTypes";
import type { ChipItem } from "./chipTypes";
import type { ChipTrigger } from "./chips";
import { slashCommandText } from "./composerText";

import { tr } from "../../../mail/app/i18n/language";
type SlashCommand = ReferenceComposerCapabilities["slashCommands"][number];

/** The `/command` list and the `@` / `#` / `$` chip list, drawn at the top of the message card. */
export const ComposerSuggestionMenus: React.FC<{
  readonly slashVisible: boolean;
  readonly slashOptions: readonly SlashCommand[];
  readonly slashIndex: number;
  readonly insertSlash: (name: string) => void;
  readonly chipMenu: { readonly trigger: ChipTrigger; readonly items: readonly ChipItem[]; readonly index: number } | null;
  readonly insertChip: (item: ChipItem) => void;
}> = ({ slashVisible, slashOptions, slashIndex, insertSlash, chipMenu, insertChip }) => {
  const dc = chatDensityClasses(useChatDensity());
  return (
  <>
          {slashVisible && (
            <div
              id="composer-slash-list"
              data-testid="composer-slash-list"
              role="listbox"
              aria-label={tr("Slash commands", "슬래시 명령어")}
              className="flex flex-col gap-1 px-2 pt-2"
            >
              {slashOptions.map((command, index) => (
                <button
                  key={command.name}
                  type="button"
                  role="option"
                  data-testid={`composer-slash-option-${command.name.replace(/^\/+/, "")}`}
                  aria-selected={index === slashIndex}
                  onMouseDown={(event) => event.preventDefault()}
                  onClick={() => insertSlash(command.name)}
                  className={cn(
                    "flex items-center gap-2 rounded-md px-2 text-left text-chat-foreground hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                    dc.suggestionRow,
                  )}
                >
                  <span className="font-medium">{slashCommandText(command.name).trim()}</span>
                  {command.description ? (
                    <span className="truncate text-chat-foreground-secondary">{command.description}</span>
                  ) : null}
                </button>
              ))}
            </div>
          )}
          {chipMenu !== null && chipMenu.items.length > 0 && (
            <div
              id="composer-chip-menu"
              data-testid="composer-chip-menu"
              role="listbox"
              aria-label={tr("Context to attach", "첨부할 컨텍스트")}
              className="flex flex-col gap-1 px-2 pt-2"
            >
              {chipMenu.items.map((item, index) => (
                <button
                  key={`${item.kind}:${item.id}`}
                  type="button"
                  role="option"
                  data-testid={`composer-chip-option-${chipMenu.trigger}-${index}`}
                  data-chip-kind={item.kind}
                  aria-selected={index === chipMenu.index}
                  aria-label={item.detail ? `${item.label}, ${item.detail}` : item.label}
                  onMouseDown={(event) => event.preventDefault()}
                  onClick={() => insertChip(item)}
                  className={cn(
                    "flex items-center gap-2 rounded-md px-2 text-left text-chat-foreground hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                    dc.suggestionRow,
                  )}
                >
                  <span className="min-w-0 truncate font-medium">{item.label}</span>
                  {item.detail ? <span className="truncate text-chat-foreground-secondary">{item.detail}</span> : null}
                  {chipMenu.trigger === "@" ? (
                    <span className="ml-auto shrink-0 rounded border border-chat-border px-1 text-[10px] uppercase tracking-wide text-chat-foreground-tertiary">
                      {item.kind}
                    </span>
                  ) : null}
                </button>
              ))}
            </div>
          )}
  </>
  );
};
