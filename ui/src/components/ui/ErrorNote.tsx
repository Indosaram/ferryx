import { cn } from "../../lib/cn";
import type { PlainError } from "../../lib/userFacingError";
import { tr } from "../../mail/app/i18n/language";

/** A failure as one plain sentence; the original error is there only for whoever opens "Details". */
export function ErrorNote({ error, className, "data-testid": testId }: {
  /** A string is a sentence written for people (validation), never a caught error's message. */
  readonly error: PlainError | string | null;
  readonly className?: string;
  readonly "data-testid"?: string;
}) {
  if (error === null) return null;
  const { text, detail } = typeof error === "string" ? { text: error, detail: null } : error;
  return (
    <div role="alert" data-testid={testId} className={cn("min-w-0 break-words text-[12px] text-destructive", className)}>
      <span>{text}</span>
      {detail ? (
        <details className="mt-1 text-[11px] text-muted-foreground">
          <summary className="w-fit cursor-pointer select-none">{tr("Details", "자세히")}</summary>
          <p data-testid="error-detail" className="mt-1 whitespace-pre-wrap break-all font-mono">{detail}</p>
        </details>
      ) : null}
    </div>
  );
}
