import { useTranslation } from "react-i18next";
import {
  Dialog,
  DialogContent,
  DialogHeader,
  DialogTitle,
  DialogDescription,
} from "./dialog";

/** One row: the chord in the platform's notation and what it does, both already localized. */
export interface ShortcutCheatsheetEntry {
  readonly keys: string;
  readonly description: string;
}

interface ShortcutCheatsheetProps {
  isOpen: boolean;
  onClose: () => void;
  /** Built from the live bindings (including customized toolbar keys), never a fixed list. */
  entries: readonly ShortcutCheatsheetEntry[];
}

export function ShortcutCheatsheet({ isOpen, onClose, entries }: ShortcutCheatsheetProps) {
  const { t } = useTranslation();
  return (
    <Dialog open={isOpen} onOpenChange={(open) => { if (!open) onClose(); }}>
      <DialogContent className="max-w-lg">
        <DialogHeader>
          <DialogTitle>{t("app.keyboardShortcuts")}</DialogTitle>
          <DialogDescription className="sr-only">
            {t("app.shortcutsDescription")}
          </DialogDescription>
        </DialogHeader>
        <dl className="grid grid-cols-1 gap-2 sm:grid-cols-2">
          {entries.map((entry) => (
            <div key={`${entry.keys}:${entry.description}`} className="flex items-center justify-between rounded-lg px-3 py-2 text-sm">
              <dt className="text-muted-foreground">{entry.description}</dt>
              <dd>
                <kbd className="ml-3 rounded border border-border bg-muted px-2 py-0.5 font-mono text-xs text-foreground">
                  {entry.keys}
                </kbd>
              </dd>
            </div>
          ))}
        </dl>
      </DialogContent>
    </Dialog>
  );
}
