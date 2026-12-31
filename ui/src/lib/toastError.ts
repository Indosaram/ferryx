import { toast } from "sonner";

import { copyTextToClipboard } from "./clipboard";
import { plainError } from "./userFacingError";

/** Tells a failed action as one plain sentence; the original error is only behind "Copy details". */
export function toastError(error: unknown, lead: string): void {
  const { text, detail } = plainError(error, lead);
  toast.error(text, detail
    ? { action: { label: "Copy details", onClick: () => void copyTextToClipboard(detail) } }
    : undefined);
}
