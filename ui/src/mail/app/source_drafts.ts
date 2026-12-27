// An open composition belongs to the mail source it was written in. Switching sources, or leaving
// the screen that hosts Mail, unmounts the view; the composition waits here (in memory only, never
// on disk) and reopens when that source is shown again. A composition being sent is not kept here:
// it comes back through `returnDraft` only when the send fails or is undone.
import type { ComposeStateSnapshot } from "./types";

const drafts = new Map<string, ComposeStateSnapshot>();
const returned = new Map<string, ComposeStateSnapshot[]>();
const returnListeners = new Set<() => void>();

function isWritten(composition: ComposeStateSnapshot): boolean {
  const written = [composition.to, composition.cc, composition.bcc, composition.subject, composition.body]
    .some((value) => Boolean(value?.trim()));
  return written || Boolean(composition.attachments?.length);
}

/** Keeps the composition on screen; replaces what the same open form stashed before. */
export function stashDraft(source: string, composition: ComposeStateSnapshot): void {
  if (isWritten(composition)) drafts.set(source, composition);
  else drafts.delete(source);
}

/** A send from a view that is gone did not happen: queued, so a newer draft never overwrites it. */
export function returnDraft(source: string, composition: ComposeStateSnapshot): void {
  if (!isWritten(composition)) return;
  returned.set(source, [...(returned.get(source) ?? []), composition]);
  for (const listener of returnListeners) listener();
}

export function subscribeReturnedDrafts(listener: () => void): () => void {
  returnListeners.add(listener);
  return () => {
    returnListeners.delete(listener);
  };
}

export function hasStashedDraft(source: string): boolean {
  return drafts.has(source) || Boolean(returned.get(source)?.length);
}

export function takeStashedDraft(source: string): ComposeStateSnapshot | null {
  const composition = drafts.get(source);
  if (composition) {
    drafts.delete(source);
    return composition;
  }
  return returned.get(source)?.shift() ?? null;
}

/** Forgets the open form's composition; returned ones stay until shown. */
export function clearStashedDraft(source: string): void {
  drafts.delete(source);
}
