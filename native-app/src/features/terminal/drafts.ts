/** Lines that were written but not sent, by session. They last as long as the app runs. */
const drafts = new Map<string, string>();

export const lineDraft = (sessionId: string): string => drafts.get(sessionId) ?? "";

export function keepLineDraft(sessionId: string, text: string): void {
  if (text) drafts.set(sessionId, text);
  else drafts.delete(sessionId);
}
