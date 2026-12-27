import { createContext, useContext } from "react";

/**
 * The mail client lives in one Ferryx pane among others. These contexts keep its keys, dialogs
 * and toasts inside that pane instead of the whole window: a window-wide backdrop would claim to
 * cover terminal and browser panes whose native surfaces draw above the webview anyway.
 */

/** False while the pane's tab is hidden (the client stays mounted); true outside a pane. */
export const MailPaneVisibleContext = createContext<boolean>(true);

export function useMailPaneVisible(): boolean {
  return useContext(MailPaneVisibleContext);
}

/**
 * The `.mail-root` element dialogs portal into. `null` outside a pane (popout windows, tests),
 * where portals fall back to `document.body`.
 */
export const MailPortalContainerContext = createContext<HTMLElement | null>(null);

export function useMailPortalContainer(): HTMLElement | undefined {
  return useContext(MailPortalContainerContext) ?? undefined;
}

/** The sonner toaster of this mail client, so its toasts never show in the app's own toaster or another mail pane. */
export const MailToasterIdContext = createContext<string>("ferryx-mail");

export function useMailToasterId(): string {
  return useContext(MailToasterIdContext);
}

/** Which store this mail client shows (`local`, or one paired computer); null on a single-source host. */
export const MailSourceContext = createContext<string | null>(null);

/**
 * Host surface hosting this mail client. Controls titlebar drag-region ownership and compact/touch affordances.
 */
export type MailHostKind =
  | "desktop-mode"
  | "desktop-split"
  | "popout"
  | "remote-phone"
  | "remote-web";

export const MailHostContext = createContext<MailHostKind>("desktop-mode");

export function useMailHost(): MailHostKind {
  return useContext(MailHostContext);
}
