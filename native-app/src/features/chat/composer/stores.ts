// What every message box of this phone shares: a chat that is closed and opened again finds its
// draft, its held messages, its files and the message that is still on its way.
import { AppState } from "react-native";

import type { PhoneData } from "../../../../modules/ferryx-migration";
import type { Clock } from "../../../connection/types";
import type { ReferenceTargetRef } from "../transcript/contract";
import { createOutbox } from "./outbox";
import { type FileReceipt, ReferenceDraftStore, referenceDraftKey, ReferenceQueueStore } from "./shared";
import { createTexts, type Texts } from "./texts";

export type Stores = ReturnType<typeof createStores>;

const flushes = new Set<WeakRef<Texts>>();
let watchingAppState = false;

function watchAppState(texts: Texts): void {
  flushes.add(new WeakRef(texts));
  if (watchingAppState) return;
  watchingAppState = true;
  AppState.addEventListener("change", (state) => {
    if (state === "active") return;
    for (const ref of flushes) {
      const live = ref.deref();
      if (live) live.flush();
      else flushes.delete(ref);
    }
  });
}

function createStores(data: PhoneData, clock: Clock) {
  const texts = createTexts(data.chatTexts, clock);
  const drafts = new ReferenceDraftStore(() => texts.storage);
  const held = new ReferenceQueueStore(() => texts.storage);
  const flying = new Set<string>();
  const files = new Map<string, readonly FileReceipt[]>();
  const listeners = new Set<() => void>();
  let version = 0;
  const changed = () => {
    version += 1;
    for (const listener of [...listeners]) listener();
  };
  drafts.subscribe(changed);
  held.subscribe(changed);
  texts.subscribe(changed);
  let signedIn = data.session() !== null;
  data.subscribe(() => {
    const now = data.session() !== null;
    if (signedIn && !now) {
      // A session that the service ended leaves the unsent texts to the same account.
      if (data.sessionExpired()) texts.flush();
      else texts.forget();
      files.clear();
    }
    if (signedIn !== now) {
      // The next account must not see what these two remember of this one.
      for (const key of texts.asked()) {
        drafts.refreshStorageKey(key);
        held.refreshStorageKey(key);
      }
      changed();
    }
    signedIn = now;
  });
  watchAppState(texts);
  return {
    texts,
    drafts,
    held,
    outbox: createOutbox(texts.storage),
    /** Requests whose answer this run of the app still waits for. */
    isFlying: (id: string) => flying.has(id),
    setFlying(id: string, on: boolean) {
      if (on) flying.add(id);
      else flying.delete(id);
      changed();
    },
    /** Uploaded, and named by the message that is being written. */
    files: (target: ReferenceTargetRef) => files.get(referenceDraftKey(target)) ?? NO_FILES,
    setFiles(target: ReferenceTargetRef, next: readonly FileReceipt[]) {
      files.set(referenceDraftKey(target), next);
      changed();
    },
    changed,
    version: () => version,
    subscribe(listener: () => void): () => void {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
  };
}
const NO_FILES: readonly FileReceipt[] = [];

const known = new WeakMap<PhoneData, Stores>();

export function storesOf(data: PhoneData, clock: Clock): Stores {
  const stores = known.get(data) ?? createStores(data, clock);
  known.set(data, stores);
  return stores;
}
