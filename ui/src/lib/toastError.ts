import { toast } from "sonner";

import { tr } from "../mail/app/i18n/language";
import { copyTextToClipboard } from "./clipboard";
import { plainError } from "./userFacingError";

/** Tells a failed action as one plain sentence; the original error is only behind "Copy details". */
export function toastError(error: unknown, lead: string): void {
  const { text, detail } = plainError(error, lead);
  toast.error(text, detail
    ? { action: { label: tr("Copy details", "자세히 복사"), onClick: () => void copyTextToClipboard(detail) } }
    : undefined);
}
