import { useState, useRef, useEffect, useCallback, useId, useMemo } from 'react';
import { useFocusTrap } from '../../hooks/useFocusTrap';
import { calculateScore, groupByCategory } from '../../hooks/useCommandRegistry';
import type { PaletteCommand, CommandCategory } from '../../hooks/useCommandRegistry';
import { useTranslation } from 'react-i18next';
import { cn } from '../../lib/utils';

interface CommandPaletteProps {
  open: boolean;
  onClose: () => void;
  commands: PaletteCommand[];
}

// i18n keys for each category header.
const CATEGORY_LABELS: Record<CommandCategory, string> = {
  mail: 'app.commandCategories.mail',
  compose: 'app.commandCategories.compose',
  navigate: 'app.commandCategories.navigate',
  search: 'app.commandCategories.search',
  view: 'app.commandCategories.view',
  settings: 'app.commandCategories.settings',
  ai: 'app.commandCategories.ai',
};

const isEnabled = (command: PaletteCommand) => command.enabled === undefined || command.enabled();

export function CommandPalette({ open, onClose, commands }: CommandPaletteProps) {
  const { t } = useTranslation();
  const [query, setQuery] = useState('');
  const [activeIndex, setActiveIndex] = useState(0);
  const inputRef = useRef<HTMLInputElement>(null);
  const containerRef = useRef<HTMLDivElement>(null);
  const listRef = useRef<HTMLDivElement>(null);
  const idPrefix = useId();
  const listboxId = `${idPrefix}-listbox`;
  const optionId = (index: number) => `${idPrefix}-option-${index}`;

  useFocusTrap(containerRef, open);

  const filteredCommands = useMemo(() => {
    const trimmedQuery = query.trim().toLowerCase();

    // Browsing lists only what can run now; a search also finds the rest, greyed with the reason.
    if (trimmedQuery.length === 0) {
      return groupByCategory(commands.filter(isEnabled));
    }

    const terms = trimmedQuery.split(/\s+/).filter((t) => t.length > 0);
    const scored: Array<{ command: PaletteCommand; score: number; enabled: boolean }> = [];

    for (const command of commands) {
      const score = calculateScore(command, terms);
      if (score > 0) {
        scored.push({ command, score, enabled: isEnabled(command) });
      }
    }

    scored.sort((a, b) => Number(b.enabled) - Number(a.enabled) || b.score - a.score);
    return scored.slice(0, 15).map((s) => s.command);
  }, [query, commands]);

  useEffect(() => {
    setActiveIndex(0);
  }, [query]);

  useEffect(() => {
    if (open) {
      setQuery('');
      setActiveIndex(0);
      requestAnimationFrame(() => {
        inputRef.current?.focus();
      });
    }
  }, [open]);

  useEffect(() => {
    const activeElement = listRef.current?.children[activeIndex] as HTMLElement | undefined;
    if (activeElement) {
      activeElement.scrollIntoView({ block: 'nearest' });
    }
  }, [activeIndex]);

  const runCommand = useCallback(
    (command: PaletteCommand | undefined) => {
      if (!command || !isEnabled(command)) return;
      command.handler();
      onClose();
    },
    [onClose]
  );

  const handleKeyDown = useCallback(
    (e: React.KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.preventDefault();
        onClose();
        return;
      }

      if (e.key === 'ArrowDown') {
        e.preventDefault();
        setActiveIndex((prev) => {
          return prev < filteredCommands.length - 1 ? prev + 1 : prev;
        });
        return;
      }

      if (e.key === 'ArrowUp') {
        e.preventDefault();
        setActiveIndex((prev) => {
          return prev > 0 ? prev - 1 : 0;
        });
        return;
      }

      if (e.key === 'Enter') {
        e.preventDefault();
        runCommand(filteredCommands[activeIndex]);
        return;
      }
    },
    [filteredCommands, activeIndex, onClose, runCommand]
  );

  const handleBackdropClick = useCallback(
    (e: React.MouseEvent) => {
      if (e.target === e.currentTarget) {
        onClose();
      }
    },
    [onClose]
  );

  if (!open) return null;

  let lastCategory: CommandCategory | null = null;
  const hasResults = filteredCommands.length > 0;

  return (
    <div
      className="fixed inset-0 z-50 flex items-start justify-center bg-black/50 pt-[20cqh] backdrop-blur-sm"
      onClick={handleBackdropClick}
      onKeyDown={handleKeyDown}
      role="dialog"
      aria-modal="true"
      aria-label={t('app.commandPalette.label')}
    >
      <div
        ref={containerRef}
        className="w-full max-w-lg overflow-hidden rounded-xl border border-border bg-card shadow-2xl"
      >
        <div className="border-b border-border">
          <input
            ref={inputRef}
            type="text"
            role="combobox"
            aria-expanded={hasResults}
            aria-controls={listboxId}
            aria-autocomplete="list"
            aria-activedescendant={hasResults ? optionId(activeIndex) : undefined}
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            placeholder={t('app.commandPalette.placeholder')}
            className="w-full bg-transparent px-4 py-3 text-sm text-foreground placeholder:text-muted-foreground focus:outline-none"
            aria-label={t('app.commandPalette.searchLabel')}
          />
        </div>

        <div
          ref={listRef}
          id={listboxId}
          className="max-h-80 overflow-y-auto py-2"
          role="listbox"
          aria-label={t('app.commandPalette.resultsLabel')}
        >
          {!hasResults ? (
            <div className="py-8 text-center text-sm text-muted-foreground">
              {t('app.commandPalette.empty')}
            </div>
          ) : (
            filteredCommands.map((command, index) => {
              const showCategoryHeader =
                query.trim().length === 0 && command.category !== lastCategory;
              if (showCategoryHeader) {
                lastCategory = command.category;
              }
              const enabled = isEnabled(command);
              const reason = enabled ? undefined : command.disabledReason ?? t('app.commandPalette.unavailable');

              return (
                <div key={command.id} role="group" aria-labelledby={showCategoryHeader ? `${idPrefix}-category-${command.category}` : undefined}>
                  {showCategoryHeader && (
                    <div
                      id={`${idPrefix}-category-${command.category}`}
                      className="px-3 py-1 text-[11px] uppercase tracking-wider text-muted-foreground"
                    >
                      {t(CATEGORY_LABELS[command.category])}
                    </div>
                  )}
                  {/* Focus stays in the input; the pointer moves the one highlight the keyboard uses. */}
                  <button
                    type="button"
                    id={optionId(index)}
                    tabIndex={-1}
                    onClick={() => runCommand(command)}
                    onMouseMove={() => { if (index !== activeIndex) setActiveIndex(index); }}
                    className={cn(
                      'mx-1 flex w-[calc(100%-8px)] items-center justify-between gap-3 rounded-md px-3 py-2 text-left transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring',
                      index === activeIndex && 'bg-muted',
                      !enabled && 'cursor-default',
                    )}
                    role="option"
                    aria-selected={index === activeIndex}
                    aria-disabled={enabled ? undefined : true}
                  >
                    <span className="flex min-w-0 flex-col">
                      <span className={cn('truncate text-sm', enabled ? 'text-foreground' : 'text-muted-foreground')}>{command.label}</span>
                      {reason && <span className="truncate text-xs text-muted-foreground">{reason}</span>}
                    </span>
                    {command.shortcut && (
                      <kbd className={cn('shrink-0 rounded bg-muted px-1.5 py-0.5 font-sans text-xs text-muted-foreground', !enabled && 'opacity-60')}>
                        {command.shortcut}
                      </kbd>
                    )}
                  </button>
                </div>
              );
            })
          )}
        </div>
      </div>
    </div>
  );
}
