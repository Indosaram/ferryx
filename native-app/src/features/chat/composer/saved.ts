// Drafts put aside for later, for every chat of this phone.
import { readStashes, removeStash, saveStash, type StashedPrompt, stashableDraft } from "./shared";
import type { Stores } from "./stores";

export const savedDrafts = ({ texts }: Stores): readonly StashedPrompt[] => readStashes(texts.storage);

/** False when this phone could not store it: then the draft has to stay where it is. */
export async function saveDraft(stores: Stores, text: string, files: readonly string[], clear: () => void): Promise<boolean> {
  const entry = stashableDraft(text, files);
  if (!entry) return false;
  try {
    await stores.texts.together(() => {
      saveStash(stores.texts.storage, entry);
      clear();
    });
    stores.changed();
    return true;
  } catch {
    return false;
  }
}

export async function removeSaved(stores: Stores, { id }: StashedPrompt): Promise<void> {
  await stores.texts.together(() => void removeStash(stores.texts.storage, id)).catch(() => console.warn("A saved draft could not be removed"));
  stores.changed();
}
