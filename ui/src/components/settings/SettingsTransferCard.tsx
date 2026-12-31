import { useRef, useState } from "react";
import { ArrowLeftRight } from "lucide-react";

import { downloadText } from "../../lib/downloadText";
import {
  exportSettings,
  importSettings,
  SettingsFileError,
  type SettingsFileProblem,
} from "../../lib/settingsTransfer";
import { plainError, type PlainError } from "../../lib/userFacingError";
import { Button } from "../ui/button";
import { Card } from "../ui/card";
import { ErrorNote } from "../ui/ErrorNote";

const REFUSED_FILE: Record<SettingsFileProblem, string> = {
  damaged: "This settings file is damaged, so nothing was changed. Export it again on the other computer.",
  "not-settings": "This is not a Ferryx settings file, so nothing was changed.",
  "newer-version": "This settings file comes from a newer Ferryx, so nothing was changed. Update Ferryx and try again.",
};

/** Moves settings between computers as one JSON file. */
export function SettingsTransferCard({ onImported }: { onImported?: () => void }) {
  const fileInput = useRef<HTMLInputElement>(null);
  const [status, setStatus] = useState<string | null>(null);
  const [error, setError] = useState<PlainError | string | null>(null);
  const [busy, setBusy] = useState(false);

  const run = async (action: () => Promise<string>, failure: (err: unknown) => PlainError | string) => {
    setBusy(true);
    setStatus(null);
    setError(null);
    try {
      setStatus(await action());
    } catch (err) {
      setError(failure(err));
    } finally {
      setBusy(false);
    }
  };

  const handleExport = () =>
    run(
      async () => {
        const name = `ferryx-settings-${new Date().toISOString().slice(0, 10)}.json`;
        const path = await downloadText(name, await exportSettings(), "application/json");
        return `Saved to ${path ?? `your downloads as ${name}`}`;
      },
      (err) => plainError(err, "Couldn't export settings."),
    );

  const handleImport = (file: File) =>
    run(
      async () => {
        importSettings(await file.text());
        onImported?.();
        return "Settings imported. A few of them change only after you restart Ferryx.";
      },
      (err) =>
        err instanceof SettingsFileError ? REFUSED_FILE[err.problem] : plainError(err, "Couldn't import settings."),
    );

  return (
    <Card className="rounded-lg border border-border bg-card p-4">
      <div className="flex items-center gap-2">
        <ArrowLeftRight className="size-4 text-muted-foreground" />
        <h3 className="text-[15px] font-semibold leading-5 tracking-[-0.01em]">Move settings to another computer</h3>
      </div>
      <div className="mt-1 flex items-start justify-between gap-6">
        <p className="max-w-[540px] text-[13px] leading-5 text-muted-foreground">
          Save your settings and terminal profiles to one file, then import it on the other computer. Importing replaces
          the settings there. Accounts, projects, and theme background images are not included. Profile environment
          variables and agent arguments are saved as plain text, so keep the file private if they hold secrets, and
          import only files you trust.
        </p>
        <div className="flex shrink-0 gap-2">
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={() => void handleExport()}
            disabled={busy}
            className="h-7 px-2.5 text-[13px] font-medium"
          >
            Export settings
          </Button>
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={() => fileInput.current?.click()}
            disabled={busy}
            className="h-7 px-2.5 text-[13px] font-medium"
          >
            Import settings
          </Button>
          <input
            ref={fileInput}
            type="file"
            accept=".json,application/json"
            aria-label="Choose a settings file"
            tabIndex={-1}
            className="sr-only"
            onChange={(event) => {
              const file = event.target.files?.[0];
              if (file) void handleImport(file);
              event.target.value = "";
            }}
          />
        </div>
      </div>
      {error ? (
        <ErrorNote
          error={error}
          className="mt-3 rounded-md border border-destructive/20 bg-destructive/10 p-2.5 text-[13px]"
        />
      ) : null}
      {status ? (
        <div
          role="status"
          className="selectable mt-3 break-words border-t border-border pt-3 text-[13px] leading-5 text-muted-foreground"
        >
          {status}
        </div>
      ) : null}
    </Card>
  );
}
