/** Window event App dispatches to scroll the pane owning `detail.sessionId` to another shell prompt. */
export const TERMINAL_PROMPT_JUMP_EVENT = "ferryx:terminal-prompt-jump";

/** `delta` counts prompts; negative is towards older ones. */
export type TerminalPromptJumpEventDetail = { readonly sessionId: string; readonly delta: number };
