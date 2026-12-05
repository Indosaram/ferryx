import { createContext, useContext } from "react";

/**
 * The mail pane's own width. The pane is one split among others in Ferryx, so layout follows this
 * rather than the window. `null` outside a mail pane (tests, popout windows) means "use the window".
 */
export const MailPaneWidthContext = createContext<number | null>(null);

export function useMailPaneWidth(): number | null {
  return useContext(MailPaneWidthContext);
}

/** Width steps the mail layout changes at; matched by `[data-mail-width]` rules in theme/app.css. */
export function paneWidthStep(width: number): "narrow" | "compact" | "medium" | "wide" {
  if (width < 768) return "narrow";
  if (width < 851) return "compact";
  if (width < 1101) return "medium";
  return "wide";
}
