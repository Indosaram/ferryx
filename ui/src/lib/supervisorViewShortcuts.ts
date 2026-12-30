// While the supervisor's terminal view is up, the user's tab is hidden behind it, so no shortcut or
// menu item may act on that tab or its panes. This is the one rule for that, whatever delivers the
// action: a key press, the native menu or the macOS key monitor. Terminal keys are not app actions
// and reach the shown pane as usual.
import type { ShortcutActionId, ShortcutHandlers } from "./shortcuts";

/** Actions that concern the window or the app, never a tab, pane or worktree behind the view. */
const APP_WIDE: ReadonlySet<ShortcutActionId> = new Set<ShortcutActionId>([
  "sidebar.left.toggle",
  "settings.toggle",
  "notifications.toggle",
  "window.new",
  "appearance.cycleTheme",
  "appearance.openSettings",
  "zoom.in",
  "zoom.out",
  "zoom.reset",
  "activity.mode1",
  "activity.mode2",
  "activity.mode3",
  "activity.mode4",
  "activity.mode5",
  "help.showShortcuts",
]);

/**
 * Takes `action` for the view when it is up: "close tab" closes only the view, anything else that
 * would act behind it does nothing. False when the caller should run the action itself.
 */
export function supervisorViewTakes(action: ShortcutActionId, closeView: (() => void) | null): boolean {
  if (!closeView || APP_WIDE.has(action)) return false;
  if (action === "tab.close") closeView();
  return true;
}

/**
 * The shortcut handlers to register while the view is up. Only actions that had a handler keep
 * one (and "close tab"), so a chord the app did not claim still reaches the terminal, and a chord
 * it did claim is consumed instead of being typed into the shown pane.
 */
export function supervisorViewHandlers(handlers: ShortcutHandlers, closeView: (() => void) | null): ShortcutHandlers {
  if (!closeView) return handlers;
  const ids = new Set<ShortcutActionId>(["tab.close"]);
  for (const [id, handler] of Object.entries(handlers)) {
    if (handler) ids.add(id as ShortcutActionId);
  }
  return Object.fromEntries(Array.from(ids, (id) => [
    id,
    APP_WIDE.has(id) ? handlers[id] : () => void supervisorViewTakes(id, closeView),
  ]));
}
