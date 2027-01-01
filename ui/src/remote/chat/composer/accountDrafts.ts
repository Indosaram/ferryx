import { sha256 } from "@noble/hashes/sha2.js";
import { REFERENCE_DRAFT_STORAGE_PREFIX } from "../referenceDraft";
import { REFERENCE_QUEUE_STORAGE_PREFIX } from "../referenceQueue";
import { LEGACY_FOLLOW_UP_STORAGE_PREFIX } from "../scheduledSendQueue";
import { revokeDrafts } from "./draftStorage";
import { COMPOSER_STASH_STORAGE_KEY } from "./promptStash";

/**
 * Whose unsent texts the phone holds. A session the server refuses ends without the user's doing, so
 * the texts stay and wait for the same account; signing out or another account removes them.
 */
const DRAFT_ACCOUNT_KEY = "ferryx.chatDrafts.account";
const REFERENCE_CHAT = [REFERENCE_DRAFT_STORAGE_PREFIX, REFERENCE_QUEUE_STORAGE_PREFIX, LEGACY_FOLLOW_UP_STORAGE_PREFIX];

const hashOf = (accountId: string) =>
  Array.from(sha256(new TextEncoder().encode(accountId)), (byte) => byte.toString(16).padStart(2, "0")).join("");

/** Removes all unsent texts: the user signed out or deleted the account. */
export function removeAccountDrafts(storage: Storage): void {
  revokeDrafts(storage);
  for (const key of Object.keys(storage)) {
    if (REFERENCE_CHAT.some((prefix) => key.startsWith(prefix))) storage.removeItem(key);
  }
  storage.removeItem(COMPOSER_STASH_STORAGE_KEY);
  storage.removeItem(DRAFT_ACCOUNT_KEY);
}

/**
 * `accountId` is signed in. Texts of another account are removed. Texts from before there was an owner
 * are this account's only when its session was already stored (`restored`).
 */
export function claimAccountDrafts(storage: Storage, accountId: string, restored: boolean): void {
  const hash = hashOf(accountId);
  const owner = storage.getItem(DRAFT_ACCOUNT_KEY);
  if (owner === hash) return;
  if (owner !== null || !restored) removeAccountDrafts(storage);
  try {
    storage.setItem(DRAFT_ACCOUNT_KEY, hash);
  } catch {
    // Without room the texts stay without an owner, and the next sign-in removes them.
    console.warn("The owner of the unsent texts could not be stored");
  }
}
