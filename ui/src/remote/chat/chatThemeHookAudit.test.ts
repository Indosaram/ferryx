import { describe, expect, it } from "vitest";
import { THEME_CSS_HOOKS } from "../../lib/themeCss";
import { assertChatThemeHooks, CHAT_THEME_HOOK_SELECTORS } from "./chatThemeHookAudit";

describe("chatThemeHookAudit", () => {
  it("audits every conversation, message and composer hook the theme guide names", () => {
    const known = new Set<string>(THEME_CSS_HOOKS.map((hook) => hook.selector));
    expect(CHAT_THEME_HOOK_SELECTORS.length).toBe(10);
    for (const selector of CHAT_THEME_HOOK_SELECTORS) expect(known.has(selector)).toBe(true);
    expect(CHAT_THEME_HOOK_SELECTORS).toContain("[data-user-message-bubble]");
    expect(CHAT_THEME_HOOK_SELECTORS).not.toContain('[data-slot="sidebar"]');
  });

  it("names exactly the hooks a container lacks", () => {
    const root = document.createElement("div");
    root.innerHTML = '<div data-workspace-area="conversation"><div class="chat-markdown"></div></div>';
    const missing = assertChatThemeHooks(root);
    expect(missing).not.toContain('[data-workspace-area="conversation"]');
    expect(missing).not.toContain(".chat-markdown");
    expect(missing).toContain("[data-user-message-bubble]");
  });
});
