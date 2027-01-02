/**
 * Owner-scoped drafts for the Herdr reference chat (task 8).
 *
 * Ported from `devswha/herdr-web-ui` @ `54e5a1f67090cb09552d182e7e30dd0ecc314918`
 * (`src/lib/composerDraft.ts`, MIT — see `docs/chat/HERDR_LICENSE`).
 *
 * The upstream store keys a draft by an opaque pane key. Ferryx keys it by the frozen
 * `referenceDraftKey(target)` from `referenceTypes.ts`, so a draft belongs to the owning
 * host + backend session + daemon incarnation, and a provider-session difference never
 * moves it to another pane.
 *
 * Port obligations (task 8 acceptance):
 *  - an acknowledgement clears the *sent prefix only*: text the user typed after dispatch,
 *    and an edit inside the sent text, both survive;
 *  - a draft belonging to another target is never touched by this target's traffic;
 *  - a storage failure is *visible* (`isUnsaved`) and never discards the in-memory draft.
 *
 * Pure state plus a `Storage` shim: no fetch, no DOM beyond the optional `storage`
 * listener that lets another tab's write reconcile before an acknowledgement lands.
 */
import { isHeldDeliveryState, OPERATION_OUTCOME_UNKNOWN, unknownDeliveryState } from "../../lib/canonicalOutcome";
import type { CanonicalDeliveryState } from "../../lib/scopedContracts";
import { deliveryStateOfRefusal } from "../../lib/supervisorPanel/model";
import { legacyReferenceStorageKeys, referenceDraftKey, type ReferenceTargetRef } from "./referenceTypes";

/** Canonical `ferryx.*` prefix; the frozen target key is appended verbatim. */
export const REFERENCE_DRAFT_STORAGE_PREFIX = "ferryx.referenceChat.draft:";

type DraftStorage = Pick<Storage, "getItem" | "setItem" | "removeItem"> & Partial<Pick<Storage, "key" | "length">>;

/**
 * Where the sent text ends inside the draft, or null when the draft no longer extends it.
 * The composer sends the trimmed draft, so leading whitespace before the sent text is
 * part of what was sent and is cleared with it.
 */
function sentPrefixEnd(draft: string, sent: string): number | null {
  if (draft.startsWith(sent)) return sent.length;
  const lead = draft.length - draft.trimStart().length;
  return draft.startsWith(sent, lead) ? lead + sent.length : null;
}

/** How one send settled: delivered under `requestId`, or refused / unconfirmed with a code. */
export type ReferenceSendOutcome =
  | { readonly ok: true; readonly requestId: string }
  | { readonly ok: false; readonly code: string; readonly message: string };

/**
 * A settled send in the canonical delivery vocabulary: offline, throttled, busy and draft-held are
 * `queued(reason)` (never failed) and `OPERATION_OUTCOME_UNKNOWN` is `unknown`, held.
 */
export function referenceDeliveryState(outcome: ReferenceSendOutcome): CanonicalDeliveryState {
  return outcome.ok ? { state: "sent", receipt: { requestId: outcome.requestId } } : deliveryStateOfRefusal(outcome.code, outcome.message);
}

/** The draft for one pane, plus whether a send is currently in flight for it. */
export interface ReferenceDraft {
  readonly text: string;
  readonly sending: boolean;
}

export class ReferenceDraftStore {
  private drafts = new Map<string, ReferenceDraft>();
  private saved = new Map<string, string | null>();
  private unsaved = new Set<string>();
  /** the text each pending send carries, and whether the draft stopped extending it meanwhile */
  private pending = new Map<string, { sent: string; edited: boolean }>();
  /** sends whose `begin` was refused because another send was in flight: no pending record */
  private overlapped = new Map<string, string[]>();
  /**
   * Durable-key sends whose outcome is unknown. The draft stays sending and read-only; a later
   * begin is refused so reconnect or owner/epoch handover cannot replay them.
   */
  private unknownHeld = new Set<string>();
  /** The last settled send per durable draft key, in the canonical delivery vocabulary. */
  private delivery = new Map<string, CanonicalDeliveryState>();
  private listeners = new Set<() => void>();

  constructor(private storage: () => DraftStorage = () => window.localStorage) {}

  subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  };

  private notify(): void {
    for (const listener of this.listeners) listener();
  }

  targetKey(target: ReferenceTargetRef): string {
    return referenceDraftKey(target);
  }

  storageKey(target: ReferenceTargetRef): string {
    return REFERENCE_DRAFT_STORAGE_PREFIX + referenceDraftKey(target);
  }

  /** Did this target's last edit fail to persist? The draft is still in memory. */
  isUnsaved(target: ReferenceTargetRef): boolean {
    return this.unsaved.has(referenceDraftKey(target));
  }

  read(target: ReferenceTargetRef): ReferenceDraft {
    return this.readKey(referenceDraftKey(target));
  }

  refresh(target: ReferenceTargetRef): void {
    this.refreshKey(referenceDraftKey(target));
  }

  set(target: ReferenceTargetRef, value: string | ((previous: string) => string)): void {
    this.setKey(referenceDraftKey(target), value);
  }

  /**
   * The pane moved to the session that replaced its own: unsent text goes with it, and so does a
   * send still in flight or held as outcome-unknown, which must stay just as blocked there.
   */
  move(from: ReferenceTargetRef, to: ReferenceTargetRef): void {
    const { text, sending } = this.read(from);
    if (text) {
      // Both were typed for this pane: the older text first.
      const newer = this.read(to).text;
      this.set(to, newer ? `${text}\n\n${newer}` : text);
      this.set(from, "");
    }
    const fromKey = referenceDraftKey(from);
    const toKey = referenceDraftKey(to);
    for (const records of [this.pending, this.overlapped, this.delivery] as Map<string, unknown>[]) {
      if (!records.has(fromKey)) continue;
      records.set(toKey, records.get(fromKey));
      records.delete(fromKey);
    }
    if (this.unknownHeld.delete(fromKey)) this.unknownHeld.add(toKey);
    if (sending) {
      this.drafts.set(toKey, { ...this.readKey(toKey), sending: true });
      this.drafts.set(fromKey, { ...this.readKey(fromKey), sending: false });
    }
    this.notify();
  }

  /**
   * Begin one send. False means another send is already in flight, or this draft is held because
   * an earlier send's outcome is unknown: the caller must not allocate a request id or POST.
   */
  begin(target: ReferenceTargetRef, sent?: string): boolean {
    return this.beginKey(referenceDraftKey(target), sent);
  }

  end(target: ReferenceTargetRef, sent?: string): void {
    this.endKey(referenceDraftKey(target), sent);
  }

  /**
   * The send settled as outcome-unknown. Keep it held on the durable draft key (owner and epoch
   * are not part of that key) so a handover cannot turn it into a new operation.
   */
  holdUnknown(target: ReferenceTargetRef): void {
    this.unknownHeld.add(referenceDraftKey(target));
    this.notify();
  }

  /** True while an outcome-unknown send for this draft must stay read-only and unreplayed. */
  isUnknownHeld(target: ReferenceTargetRef): boolean {
    return this.unknownHeld.has(referenceDraftKey(target));
  }

  /**
   * Records how this draft's send settled. An `unknown` state holds the draft exactly as
   * `holdUnknown` does, so the resend stays blocked until the owner clears it with `end`.
   */
  recordDelivery(target: ReferenceTargetRef, state: CanonicalDeliveryState): void {
    const key = referenceDraftKey(target);
    this.delivery.set(key, state);
    if (isHeldDeliveryState(state)) this.unknownHeld.add(key);
    this.notify();
  }

  /** The draft's last settled send (held unknown after `holdUnknown`), or null before any. */
  deliveryState(target: ReferenceTargetRef): CanonicalDeliveryState | null {
    const key = referenceDraftKey(target);
    const recorded = this.delivery.get(key);
    if (recorded) return recorded;
    return this.unknownHeld.has(key) ? unknownDeliveryState(OPERATION_OUTCOME_UNKNOWN, "") : null;
  }

  /** Resend is offered only while no send for this draft is held with an unknown outcome. */
  canResend(target: ReferenceTargetRef): boolean {
    return !this.unknownHeld.has(referenceDraftKey(target));
  }

  /** Remove only the acknowledged prefix; edits within the sent text stay unsent. */
  settle(target: ReferenceTargetRef, sent: string): { text: string; edited: boolean } {
    return this.settleKey(referenceDraftKey(target), sent);
  }

  refreshStorageKey(storageKey: string): void {
    if (!storageKey.startsWith(REFERENCE_DRAFT_STORAGE_PREFIX)) return;
    this.refreshKey(storageKey.slice(REFERENCE_DRAFT_STORAGE_PREFIX.length));
  }

  private readKey(key: string): ReferenceDraft {
    let draft = this.drafts.get(key);
    if (!draft) {
      let text: string | null = null;
      try {
        text = this.storage().getItem(REFERENCE_DRAFT_STORAGE_PREFIX + key);
        if (text === null) text = this.migrateLegacy(key);
      } catch {
        /* private mode: the draft lives only in memory */
      }
      this.saved.set(key, text);
      draft = { text: text ?? "", sending: false };
      this.drafts.set(key, draft);
    }
    return draft;
  }

  /** Move drafts saved under every older owner-bearing key to the durable key, once. */
  private migrateLegacy(key: string): string | null {
    const storage = this.storage();
    const legacy = legacyReferenceStorageKeys(storage, REFERENCE_DRAFT_STORAGE_PREFIX, key);
    const texts = legacy.map((candidate) => storage.getItem(candidate)).filter((text): text is string => !!text);
    if (!texts.length) return null;
    const text = texts.join("\n");
    try {
      storage.setItem(REFERENCE_DRAFT_STORAGE_PREFIX + key, text);
      for (const candidate of legacy) storage.removeItem(candidate);
    } catch {
      // the move could not be written: show the draft from memory and say it is unsaved
      this.unsaved.add(key);
    }
    return text;
  }

  private refreshKey(key: string): void {
    if (this.unsaved.has(key)) return;
    const draft = this.readKey(key);
    try {
      const text = this.storage().getItem(REFERENCE_DRAFT_STORAGE_PREFIX + key);
      if (text === this.saved.get(key)) return;
      // another tab changed it while a send was on its way: the same rule as a local edit
      const pending = this.pending.get(key);
      if (pending && sentPrefixEnd(text ?? "", pending.sent) === null) pending.edited = true;
      this.saved.set(key, text);
      this.drafts.set(key, { ...draft, text: text ?? "" });
      this.notify();
    } catch {
      /* retain the in-memory draft */
    }
  }

  private setKey(key: string, value: string | ((previous: string) => string)): void {
    const draft = this.readKey(key);
    const text = typeof value === "string" ? value : value(draft.text);
    // cleared and retyped while on its way, a draft can end up starting with the sent text
    // again: once it stopped extending it, the whole of it is the user's own
    const pending = this.pending.get(key);
    if (pending && sentPrefixEnd(text, pending.sent) === null) pending.edited = true;
    this.drafts.set(key, { ...draft, text });
    try {
      if (text) this.storage().setItem(REFERENCE_DRAFT_STORAGE_PREFIX + key, text);
      else this.storage().removeItem(REFERENCE_DRAFT_STORAGE_PREFIX + key);
      this.saved.set(key, text || null);
      this.unsaved.delete(key);
    } catch {
      // storage refused the write: the draft is still editable and readable in memory,
      // and the failure stays observable so the composer can warn instead of pretending.
      this.unsaved.add(key);
    }
    this.notify();
  }

  private beginKey(key: string, sent?: string): boolean {
    if (this.unknownHeld.has(key)) return false;
    const draft = this.readKey(key);
    if (draft.sending) {
      if (sent !== undefined) this.overlapped.set(key, [...(this.overlapped.get(key) ?? []), sent]);
      return false;
    }
    if (sent !== undefined) this.pending.set(key, { sent, edited: false });
    this.drafts.set(key, { ...draft, sending: true });
    this.notify();
    return true;
  }

  private endKey(key: string, sent?: string): void {
    // the pending record of a newer send in flight is not this send's to end: its
    // acknowledgement still needs it, and the box stays sending until it lands
    const pending = this.pending.get(key);
    if (sent !== undefined && pending !== undefined && pending.sent !== sent) return;
    this.pending.delete(key);
    this.unknownHeld.delete(key);
    if (this.delivery.get(key)?.state === "unknown") this.delivery.delete(key);
    this.drafts.set(key, { ...this.readKey(key), sending: false });
    this.notify();
  }

  private settleKey(key: string, sent: string): { text: string; edited: boolean } {
    this.refreshKey(key);
    const current = this.readKey(key).text;
    const pending = this.pending.get(key);
    const own = pending?.sent === sent;
    // a send that began while another was in flight never had a pending record, so nothing
    // tracked whether the draft still extends it: keep the draft rather than strip a prefix
    const queued = own ? [] : (this.overlapped.get(key) ?? []);
    const overlapIndex = queued.indexOf(sent);
    if (overlapIndex >= 0) {
      const rest = queued.filter((_, index) => index !== overlapIndex);
      if (rest.length) this.overlapped.set(key, rest);
      else this.overlapped.delete(key);
    }
    const editedMeanwhile = (own && pending.edited) || overlapIndex >= 0;
    // the record of a later send in flight stays: its acknowledgement still needs it
    if (own) this.pending.delete(key);
    const prefixEnd = sentPrefixEnd(current, sent);
    const edited = editedMeanwhile || prefixEnd === null;
    const text = prefixEnd === null || edited ? current : current.slice(prefixEnd);
    this.setKey(key, text);
    return { text, edited };
  }
}

export const referenceDrafts = new ReferenceDraftStore();

// React Native has a `window` without events; its drafts live in one process.
if (typeof window !== "undefined" && typeof window.addEventListener === "function") {
  const onStorage = (event: StorageEvent) => {
    if (event.key) referenceDrafts.refreshStorageKey(event.key);
  };
  window.addEventListener("storage", onStorage);
  // A hot update re-evaluates this module: drop the old listener so they do not stack.
  import.meta.hot?.dispose(() => window.removeEventListener("storage", onStorage));
}
