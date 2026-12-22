import { describeBrowserError } from "../../../lib/browserErrorText";
import type { MahoBrowserShortcutAction } from "../../../lib/shortcuts";
import { toast } from "../../ui/sonner";

/**
 * A Browser-mode chord that arrived as a DOM event instead of a keydown: the shell's keydown
 * router lives in `App.tsx` (it owns the mode) while the surfaces live in `MahoBrowserShell`, so
 * the action travels as an event. The detail shape is the contract, not the event name alone.
 * It lives apart from the shell so `BrowserPane` can emit it without importing the shell.
 */
export const BROWSER_MODE_SHORTCUT_EVENT = "ferryx:browser-mode-shortcut";

export type BrowserModeShortcutDetail = {
  action: MahoBrowserShortcutAction;
  browserId?: string;
};

/**
 * The rejection handler for a browser action the user started from Maho chrome (navigate,
 * reload, close, back/forward, copy): the failure is shown as a toast naming the action, so
 * the user does not repeat a click that silently did nothing.
 */
export function reportMahoActionFailure(action: string): (error: unknown) => void {
  return (error) => {
    toast.error(`${action} failed`, { description: describeBrowserError(error) });
  };
}
