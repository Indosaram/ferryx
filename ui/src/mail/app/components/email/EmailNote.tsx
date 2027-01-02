import { useEffect, useRef, useState } from "react";
import { StickyNote } from "lucide-react";
import { useTranslation } from "react-i18next";
import { ErrorNote } from "../../../../components/ui/ErrorNote";
import type { PlainError } from "../../../../lib/userFacingError";
import * as api from "../../api";
import { mailPlainError } from "../../mail_errors";

/**
 * The owner's private note on a message. Saved on blur; a blank note is removed. Notes stay in
 * this device's mail store and never reach the mail server.
 */
export function EmailNote({ emailId }: { emailId: string }) {
  const { t } = useTranslation();
  const [note, setNote] = useState<string | null>(null);
  const [open, setOpen] = useState(false);
  const [error, setError] = useState<PlainError | null>(null);
  const saved = useRef("");

  useEffect(() => {
    let current = true;
    setNote(null);
    setOpen(false);
    setError(null);
    api.getEmailNote(emailId).then(
      (loaded) => {
        if (!current) return;
        saved.current = loaded?.body ?? "";
        setNote(saved.current);
        setOpen(saved.current !== "");
      },
      (err: unknown) => {
        if (current) setError(mailPlainError(err, t("email.note.loadFailed")));
      },
    );
    return () => {
      current = false;
    };
  }, [emailId, t]);

  const save = async (body: string) => {
    if (body.trim() === saved.current.trim()) return;
    try {
      const stored = await api.setEmailNote(emailId, body);
      saved.current = stored?.body ?? "";
      setError(null);
      if (!stored) setOpen(false);
    } catch (err) {
      setError(mailPlainError(err, t("email.note.saveFailed")));
    }
  };

  if (note === null && !error) return null;

  return (
    <div className="px-6 pt-3" data-email-note>
      {open ? (
        <label className="block">
          <span className="mb-1 flex items-center gap-1.5 text-xs font-medium text-muted-foreground">
            <StickyNote size={12} aria-hidden="true" />
            {t("email.note.label")}
          </span>
        <textarea
          className="w-full resize-y rounded-md border border-status-warning-border/30 bg-status-warning-container px-3 py-2 text-sm text-foreground placeholder:text-muted-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-status-warning-border/40"
          rows={2}
          placeholder={t("email.note.placeholder")}
          value={note ?? ""}
          autoFocus={saved.current === ""}
          onChange={(event) => setNote(event.target.value)}
          onBlur={(event) => void save(event.target.value)}
        />
        </label>
      ) : (
        <button
          type="button"
          className="inline-flex items-center gap-1.5 rounded-md px-2 py-1 text-xs text-muted-foreground hover:bg-surface-hover hover:text-foreground pointer-coarse:min-h-11"
          onClick={() => setOpen(true)}
        >
          <StickyNote size={13} aria-hidden="true" />
          {t("email.note.add")}
        </button>
      )}
      <ErrorNote error={error} className="mt-1" />
    </div>
  );
}
