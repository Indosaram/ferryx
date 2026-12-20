import { THEME_CSS_HOOKS } from "../../lib/themeCss";

/**
 * The T3Code theme hooks a chat surface itself has to carry: the conversation, message and
 * composer selectors. Derived from `THEME_CSS_HOOKS`, so a hook added there is audited here too.
 */
const CHAT_HOOK_STYLES = new Set([
  "chat area, behind the messages",
  "messages scroll area",
  "timeline row",
  "user message row",
  "user message bubble",
  "assistant message row",
  "assistant markdown",
  "chat composer form",
  "composer surface",
  "composer editor",
]);

export const CHAT_THEME_HOOK_SELECTORS: readonly string[] = THEME_CSS_HOOKS.filter((hook) =>
  CHAT_HOOK_STYLES.has(hook.styles),
).map((hook) => hook.selector);

/** The chat hooks no element under `container` carries; empty when the surface is fully themable. */
export function assertChatThemeHooks(container: ParentNode, selectors: readonly string[] = CHAT_THEME_HOOK_SELECTORS): string[] {
  return selectors.filter((selector) => container.querySelector(selector) === null);
}
