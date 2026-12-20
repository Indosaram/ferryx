import { listen } from "@tauri-apps/api/event";
import { switchDebug } from "./switchDebug";
import { currentWindowLabel } from "./windowIdentity";
import type { PaneAttachTuple } from "./types";
import { createAttemptBudget, matchesAttachTuple, type AttemptBudget } from "./localSplitContract";

const durableBindings = new Map<string, { tuple: PaneAttachTuple; budget: AttemptBudget | null }>();

/**
 * Exits already settled for a backend session, retained after `settleNativeTerminalExit`
 * drops the durable binding. A duplicate exit receipt carries the identical tuple, so it
 * must stay idempotent (`true`) instead of reading as an unknown session and inviting a
 * retry. Registering a binding for the backend retires the record.
 */
type SettledNativeTerminalExit = {
  readonly frontendSessionId: string;
  readonly incarnation: PaneAttachTuple["incarnation"];
  readonly daemonEpoch: string;
  readonly bindingKey: string;
  readonly attemptGeneration: number;
};
const settledNativeTerminalExits = new Map<string, SettledNativeTerminalExit>();
// Bounded so a long-lived UI does not retain one record per backend ever spawned.
// Eviction only costs idempotency for exits far older than any live retry.
const SETTLED_NATIVE_TERMINAL_EXIT_LIMIT = 64;

function rememberSettledNativeTerminalExit(
  backendSessionId: string,
  settled: SettledNativeTerminalExit,
): void {
  settledNativeTerminalExits.delete(backendSessionId);
  settledNativeTerminalExits.set(backendSessionId, settled);
  while (settledNativeTerminalExits.size > SETTLED_NATIVE_TERMINAL_EXIT_LIMIT) {
    const oldest = settledNativeTerminalExits.keys().next();
    if (oldest.done) break;
    settledNativeTerminalExits.delete(oldest.value);
  }
}

// Set once the native renderer reports NATIVE_RENDERER_UNAVAILABLE (no GPU adapter or device).
// Held for this launch only: panes then mount the DOM compatibility renderer, and a restart
// retries the GPU path.
let nativeRendererUnavailable = false;
const nativeRendererListeners = new Set<() => void>();

export const NATIVE_RENDERER_UNAVAILABLE = "NATIVE_RENDERER_UNAVAILABLE";

export function markNativeRendererUnavailable(): void {
  if (nativeRendererUnavailable) return;
  nativeRendererUnavailable = true;
  switchDebug("terminal.renderer.native_unavailable", {});
  for (const listener of [...nativeRendererListeners]) listener();
}

export function isNativeRendererUnavailable(): boolean {
  return nativeRendererUnavailable;
}

export function subscribeNativeRendererAvailability(listener: () => void): () => void {
  nativeRendererListeners.add(listener);
  return () => nativeRendererListeners.delete(listener);
}

export function registerDurableNativeBinding(tuple: PaneAttachTuple, startTimeMs = performance.now(), expectedPrevious?: PaneAttachTuple): boolean {
  const current = durableBindings.get(tuple.backendSessionId);
  if (expectedPrevious && (!current || !matchesAttachTuple(current.tuple, expectedPrevious) ||
      tuple.frontendSessionId !== current.tuple.frontendSessionId ||
      tuple.paneIdentity !== current.tuple.paneIdentity ||
      tuple.attemptGeneration <= current.tuple.attemptGeneration)) return false;
  if (current && matchesAttachTuple(current.tuple, tuple)) return true;
  if (current && !expectedPrevious && (!matchesAttachTuple(
    { ...current.tuple, attemptGeneration: tuple.attemptGeneration }, tuple,
  ) || tuple.attemptGeneration <= current.tuple.attemptGeneration)) return false;
  durableBindings.set(tuple.backendSessionId, { tuple: { ...tuple }, budget: createAttemptBudget(startTimeMs) });
  // A fresh binding is a new incarnation to settle; a duplicate of an already settled
  // exit must no longer short-circuit as idempotent.
  settledNativeTerminalExits.delete(tuple.backendSessionId);
  return true;
}

export function getDurableNativeBinding(sessionId: string): PaneAttachTuple | undefined {
  const binding = durableBindings.get(sessionId);
  return binding ? { ...binding.tuple } : undefined;
}

export function nativeBindingRemainingMs(sessionId: string, stageCapMs: number): number {
  const stageCap = Math.max(0, stageCapMs);
  const binding = durableBindings.get(sessionId);
  if (!binding) return 0;
  // A presented binding uses a fresh bounded deadline per operation, not the
  // completed startup deadline. Unready bindings retain their original budget.
  if (binding.budget === null) return stageCap;
  // An expired startup budget must not send `remainingMs: 0`: the backend would time the
  // operation out before dispatching it, so every retry of a slow pane failed instantly.
  // Fall back to the stage cap; the expired budget still refuses late startup receipts.
  const remaining = binding.budget.stageBudget(stageCapMs);
  return remaining > 0 ? remaining : stageCap;
}

/** True while a binding is still unready and its startup deadline has passed. */
export function nativeBindingStartupExpired(sessionId: string): boolean {
  return durableBindings.get(sessionId)?.budget?.isExpired() ?? false;
}

type NativeTerminalLifecycleOperation<T> = () => Promise<T>;
/** An attach operation resolves `false` when it bailed out without attaching anything. */
type NativeTerminalAttachOperation = NativeTerminalLifecycleOperation<void | false>;

const lifecycleTails = new Map<string, Promise<void>>();
const attachedSessionIds = new Set<string>();
const attachments = new Map<string, Promise<void>>();
// Attach IPCs that a cancelled lifecycle operation stopped awaiting but that are still in
// flight. Only the next attach for the same backend ID waits on them; detach does not.
const inFlightAttachIpcs = new Map<string, Promise<void>>();

export function holdNativeTerminalAttachIpc(sessionId: string, ipc: Promise<unknown>): void {
  const settled = ipc.then(() => undefined, () => undefined);
  inFlightAttachIpcs.set(sessionId, settled);
  void settled.finally(() => {
    if (inFlightAttachIpcs.get(sessionId) === settled) inFlightAttachIpcs.delete(sessionId);
  });
}

export function nativeTerminalAttachIpcSettled(sessionId: string): Promise<void> {
  return inFlightAttachIpcs.get(sessionId) ?? Promise.resolve();
}
const queuedAttachments = new Map<string, { operation: NativeTerminalAttachOperation }>();
const sessionGenerations = new Map<string, number>();

type PendingDetachment = {
  readonly sessionId: string;
  readonly generation: number;
  replacementBindingKey?: string | null;
  presentationWaitTimeout?: ReturnType<typeof setTimeout>;
  readonly operation: NativeTerminalLifecycleOperation<void>;
  readonly resolve: (detached: boolean) => void;
  readonly reject: (error: unknown) => void;
};

const PRESENTATION_WAIT_SAFETY_TIMEOUT_MS = 2_000;

const pendingDetachments = new Map<string, PendingDetachment>();
const detachmentsWaitingForPresentation = new Map<string, PendingDetachment[]>();

function bumpSessionGeneration(sessionId: string): number {
  const next = (sessionGenerations.get(sessionId) ?? 0) + 1;
  sessionGenerations.set(sessionId, next);
  return next;
}

function getSessionGeneration(sessionId: string): number {
  return sessionGenerations.get(sessionId) ?? 0;
}

function clearPresentationWaitTimeout(pending: PendingDetachment): void {
  clearTimeout(pending.presentationWaitTimeout);
  pending.presentationWaitTimeout = undefined;
}

function executeDetachment(pending: PendingDetachment): void {
  clearPresentationWaitTimeout(pending);
  if (sessionGenerations.get(pending.sessionId) !== pending.generation) {
    switchDebug("terminal.lifecycle.detach.skipped.stale", {
      backendSessionId: pending.sessionId,
      scheduledGeneration: pending.generation,
      currentGeneration: sessionGenerations.get(pending.sessionId),
    });
    pending.resolve(false);
    return;
  }

  switchDebug("terminal.lifecycle.detach.execute", {
    backendSessionId: pending.sessionId,
    generation: pending.generation,
  });

  const runDetachment = async (): Promise<void> => {
    if (sessionGenerations.get(pending.sessionId) !== pending.generation) {
      switchDebug("terminal.lifecycle.detach.skipped.stale", {
        backendSessionId: pending.sessionId,
        scheduledGeneration: pending.generation,
        currentGeneration: sessionGenerations.get(pending.sessionId),
      });
      return;
    }
    attachedSessionIds.delete(pending.sessionId);
    attachments.delete(pending.sessionId);
    await pending.operation();
  };

  void enqueueNativeTerminalLifecycle(pending.sessionId, runDetachment).then(
    () => {
      const isCurrent = sessionGenerations.get(pending.sessionId) === pending.generation;
      if (isCurrent) {
        attachedSessionIds.delete(pending.sessionId);
        switchDebug("terminal.lifecycle.detach.executed", {
          backendSessionId: pending.sessionId,
          generation: pending.generation,
        });
        pending.resolve(true);
      } else {
        pending.resolve(false);
      }
    },
    (error: unknown) => {
      const isCurrent = sessionGenerations.get(pending.sessionId) === pending.generation;
      if (isCurrent) {
        attachedSessionIds.delete(pending.sessionId);
      }
      switchDebug("terminal.lifecycle.detach.execute.error", {
        backendSessionId: pending.sessionId,
        generation: pending.generation,
        error: String(error),
      });
      pending.reject(error);
    },
  );
}

function releasePresentationWaiters(sessionId: string, bindingKey?: string | null): void {
  const pending = detachmentsWaitingForPresentation.get(sessionId);
  if (!pending) return;
  const matchesBinding = (detachment: PendingDetachment) => bindingKey === undefined ||
    detachment.replacementBindingKey === null || detachment.replacementBindingKey === bindingKey;
  const released = pending.filter(matchesBinding);
  const remaining = pending.filter((detachment) => !matchesBinding(detachment));
  if (released.length === 0) return;
  switchDebug("terminal.lifecycle.presentation.release", {
    backendSessionId: sessionId,
    detachmentCount: released.length,
    detachedSessionIds: released.map((detachment) => detachment.sessionId),
  });
  if (remaining.length) detachmentsWaitingForPresentation.set(sessionId, remaining);
  else detachmentsWaitingForPresentation.delete(sessionId);
  for (const detachment of released) executeDetachment(detachment);
}

/**
 * Cancels a held detachment for a session that is attaching again.
 *
 * A detachment parked under another session's presentation is no longer in
 * `pendingDetachments`, so the cancellation scan in `attachNativeTerminalLifecycle`
 * cannot see it. Without this, re-attaching that same surface would still let the
 * parked teardown fire once the other session presents.
 */
function cancelHeldDetachmentsFor(sessionId: string): boolean {
  let cancelled = false;
  for (const [replacementSessionId, waiting] of detachmentsWaitingForPresentation) {
    const remaining = waiting.filter((detachment) => {
      if (detachment.sessionId !== sessionId) return true;
      clearPresentationWaitTimeout(detachment);
      detachment.resolve(false);
      cancelled = true;
      return false;
    });
    if (remaining.length === waiting.length) continue;
    if (remaining.length === 0) {
      detachmentsWaitingForPresentation.delete(replacementSessionId);
    } else {
      detachmentsWaitingForPresentation.set(replacementSessionId, remaining);
    }
  }
  return cancelled;
}

function holdDetachmentForPresentation(
  pending: PendingDetachment,
  replacementSessionId: string,
  replacementBindingKey: string | null,
): void {
  pendingDetachments.delete(pending.sessionId);
  const inherited = detachmentsWaitingForPresentation.get(pending.sessionId) ?? [];
  if (inherited.length > 0) {
    detachmentsWaitingForPresentation.delete(pending.sessionId);
  }
  const waiting = detachmentsWaitingForPresentation.get(replacementSessionId) ?? [];
  pending.replacementBindingKey = replacementBindingKey;
  for (const detachment of inherited) detachment.replacementBindingKey = replacementBindingKey;
  detachmentsWaitingForPresentation.set(replacementSessionId, [...waiting, ...inherited, pending]);
  // Inherited waiters keep their original deadline even across rapid replacements.
  pending.presentationWaitTimeout = setTimeout(() => {
    for (const [waiterId, waiters] of detachmentsWaitingForPresentation) {
      if (!waiters.includes(pending)) continue;
      const retained = waiters.filter((waiter) => waiter !== pending);
      if (retained.length) detachmentsWaitingForPresentation.set(waiterId, retained);
      else detachmentsWaitingForPresentation.delete(waiterId);
      executeDetachment(pending);
      break;
    }
  }, PRESENTATION_WAIT_SAFETY_TIMEOUT_MS);
  switchDebug("terminal.lifecycle.detach.held", {
    outgoingBackendSessionId: pending.sessionId,
    replacementBackendSessionId: replacementSessionId,
    inheritedCount: inherited.length,
  });
}

function startLifecycleOperation<T>(
  sessionId: string,
  operation: NativeTerminalLifecycleOperation<T>,
): Promise<T> {
  let result: Promise<T>;
  try {
    result = Promise.resolve(operation());
  } catch (error) {
    result = Promise.reject(error);
  }

  const tail = result.then(
    () => undefined,
    () => undefined,
  );
  lifecycleTails.set(sessionId, tail);
  void tail.finally(() => {
    if (lifecycleTails.get(sessionId) === tail) {
      lifecycleTails.delete(sessionId);
    }
  });
  return result;
}

/**
 * Serializes lifecycle mutations for each desktop native compositor surface.
 *
 * React StrictMode intentionally replays effects (setup -> cleanup -> setup), and a
 * tab switch can clean up one backend session while mounting another. Tauri invokes
 * are asynchronous, so issuing attach/detach directly lets an older cleanup overtake
 * a newer attach and tear down that session's daemon output pump. A queue per backend
 * session preserves lifecycle order without blocking independent split-pane surfaces.
 *
 * When the compositor is idle the operation is started synchronously, preserving the
 * pre-existing React/IPC boundary. Only operations that overlap an in-flight lifecycle
 * mutation are deferred.
 */
export function attachNativeTerminalLifecycle(
  sessionId: string,
  operation: NativeTerminalAttachOperation,
  bindingKey?: string | null,
): Promise<void> {
  switchDebug("terminal.lifecycle.attach.requested", {
    backendSessionId: sessionId,
    pendingDetachmentCount: pendingDetachments.size,
    alreadyAttached: attachedSessionIds.has(sessionId),
  });
  for (const pending of pendingDetachments.values()) {
    if (pending.sessionId === sessionId) {
      pendingDetachments.delete(sessionId);
      pending.resolve(false);
      switchDebug("terminal.lifecycle.detach.cancelled", {
        backendSessionId: sessionId,
      });
    } else if (!attachedSessionIds.has(sessionId)) {
      // Only an attach that actually takes over the compositor can stand in for
      // an outgoing surface, so its detachment waits for this one to present.
      // A re-attach of a surface that is still attached (React replaying an
      // effect, a sibling pane re-mounting) replaces nothing: parking an
      // unrelated pane's detachment under it would tear that live pane down as
      // soon as this one presents, leaving a blank split pane.
      holdDetachmentForPresentation(pending, sessionId, bindingKey ?? getDurableNativeBinding(sessionId)?.bindingKey ?? null);
    }
  }
  if (cancelHeldDetachmentsFor(sessionId)) {
    switchDebug("terminal.lifecycle.detach.held.cancelled", {
      backendSessionId: sessionId,
    });
  }
  if (attachedSessionIds.has(sessionId)) {
    // A returning owner shares readiness, but a not-yet-started operation must
    // use its live lifetime/geometry rather than the departed owner's closure.
    const queued = queuedAttachments.get(sessionId);
    if (queued) queued.operation = operation;
    const generation = bumpSessionGeneration(sessionId);
    switchDebug("terminal.lifecycle.attach.reused", {
      backendSessionId: sessionId,
      generation,
    });
    return attachments.get(sessionId) ?? Promise.resolve();
  }

  const generation = bumpSessionGeneration(sessionId);
  attachedSessionIds.add(sessionId);
  switchDebug("terminal.lifecycle.attach.execute", {
    backendSessionId: sessionId,
    generation,
  });
  const queued = { operation };
  queuedAttachments.set(sessionId, queued);
  const attachment = enqueueNativeTerminalLifecycle(sessionId, () => {
    if (queuedAttachments.get(sessionId) === queued) queuedAttachments.delete(sessionId);
    return queued.operation();
  }).then((result) => {
    // An attach that bailed out (its owner moved on) will never present, so detachments
    // parked under it must not wait for a presentation that cannot come.
    if (result === false) {
      switchDebug("terminal.lifecycle.attach.noop", { backendSessionId: sessionId, generation });
      if (attachments.get(sessionId) === attachment) {
        attachedSessionIds.delete(sessionId);
        attachments.delete(sessionId);
        releasePresentationWaiters(sessionId);
      }
    }
  }, (error: unknown) => {
    if (attachments.get(sessionId) === attachment) {
      attachedSessionIds.delete(sessionId);
      attachments.delete(sessionId);
      releasePresentationWaiters(sessionId);
    }
    switchDebug("terminal.lifecycle.attach.error", {
      backendSessionId: sessionId,
      generation,
      error: String(error),
    });
    throw error;
  });
  attachments.set(sessionId, attachment);
  return attachment;
}

/**
 * Re-attaches a session by forcing a fresh attachment even if TS state
 * previously considered it attached.
 */
export function reattachNativeTerminalLifecycle(
  sessionId: string,
  operation: NativeTerminalAttachOperation,
  bindingKey?: string | null,
): Promise<void> {
  attachedSessionIds.delete(sessionId);
  return attachNativeTerminalLifecycle(sessionId, operation, bindingKey);
}

/**
 * Marks a replacement surface as rendered at its final bounds.
 *
 * React cleans up the outgoing pane before setting up its replacement. Keeping
 * that outgoing native surface alive until this signal prevents a blank
 * compositor frame without using timing delays. A real unmount with no
 * replacement still detaches in the next microtask.
 */
export function presentNativeTerminalLifecycle(sessionId: string, bindingKey = getDurableNativeBinding(sessionId)?.bindingKey ?? null): void {
  switchDebug("terminal.lifecycle.present", {
    backendSessionId: sessionId,
  });
  releasePresentationWaiters(sessionId, bindingKey);
}

/**
 * Positive, identity-matched native presentation receipt.
 *
 * Emitted only from a received `presented === true` set-bounds receipt whose
 * dispatch-captured identity still matches the pane's current pane identity,
 * backend surface and binding at resolution time. Missing (`undefined`),
 * `presented: false` and `renderDeferred` receipts never produce one, so a
 * consumer subscribing before attach/render can treat arrival as readiness
 * without a fallback timer of its own.
 *
 * This runs alongside the generic `presentNativeTerminalLifecycle` signal,
 * never instead of it: callers must validate positive current presentation
 * before generic present releases held detachments; it never notifies these
 * subscribers itself.
 */
export type NativeTerminalPresentationReceipt = {
  readonly frontendSessionId: string;
  readonly paneIdentity: string;
  readonly backendSessionId: string;
  readonly bindingKey: string | null;
  readonly attemptGeneration: number;
  readonly incarnation?: string | null;
  readonly daemonEpoch?: string;
};

/**
 * Per-field matcher for `subscribeNativeTerminalPresentation`. A field left
 * `undefined` matches anything; a provided field must be strictly equal. An
 * explicit `bindingKey: null` matches a null binding (retained/exited surface),
 * while an omitted `bindingKey` matches any binding.
 */
export type NativeTerminalPresentationSubscription = {
  readonly frontendSessionId?: string;
  readonly paneIdentity?: string;
  readonly backendSessionId?: string;
  readonly bindingKey?: string | null;
  readonly attemptGeneration?: number;
  readonly incarnation?: string | null;
  readonly daemonEpoch?: string;
};

type NativeTerminalPresentationListener = (
  receipt: NativeTerminalPresentationReceipt,
) => void;

type PresentationSubscriptionRecord = {
  readonly subscription: NativeTerminalPresentationSubscription;
  readonly listener: NativeTerminalPresentationListener;
};

const presentationSubscriptions = new Map<number, PresentationSubscriptionRecord>();
let nextPresentationSubscriptionId = 1;

function presentationMatches(
  subscription: NativeTerminalPresentationSubscription,
  receipt: NativeTerminalPresentationReceipt,
): boolean {
  if (subscription.incarnation !== undefined && subscription.incarnation !== receipt.incarnation) return false;
  if (subscription.daemonEpoch !== undefined && subscription.daemonEpoch !== receipt.daemonEpoch) return false;
  if (
    subscription.frontendSessionId !== undefined &&
    subscription.frontendSessionId !== receipt.frontendSessionId
  ) return false;
  if (
    subscription.paneIdentity !== undefined &&
    subscription.paneIdentity !== receipt.paneIdentity
  ) return false;
  if (
    subscription.backendSessionId !== undefined &&
    subscription.backendSessionId !== receipt.backendSessionId
  ) return false;
  if (
    subscription.bindingKey !== undefined &&
    subscription.bindingKey !== receipt.bindingKey
  ) return false;
  if (
    subscription.attemptGeneration !== undefined &&
    subscription.attemptGeneration !== receipt.attemptGeneration
  ) return false;
  return true;
}

/**
 * Subscribes to positive, identity/generation-matched presentation receipts.
 *
 * Subscribe before attach/render so the first positive receipt for the wanted
 * pane/binding/attempt generation is observed. Returns an unsubscribe function;
 * subscriptions are also cleared by `resetNativeTerminalLifecycleForTest`.
 */
export function subscribeNativeTerminalPresentation(
  subscription: NativeTerminalPresentationSubscription,
  listener: NativeTerminalPresentationListener,
): () => void {
  const subscriptionId = nextPresentationSubscriptionId++;
  presentationSubscriptions.set(subscriptionId, { subscription, listener });
  switchDebug("terminal.lifecycle.presentation.subscribed", {
    subscriptionId,
    frontendSessionId: subscription.frontendSessionId ?? null,
    paneIdentity: subscription.paneIdentity ?? null,
    backendSessionId: subscription.backendSessionId ?? null,
    bindingKey: subscription.bindingKey ?? null,
    attemptGeneration: subscription.attemptGeneration ?? null,
  });
  return () => {
    if (presentationSubscriptions.delete(subscriptionId)) {
      switchDebug("terminal.lifecycle.presentation.unsubscribed", {
        subscriptionId,
      });
    }
  };
}

/**
 * Delivers a positive presentation receipt to every matching subscriber.
 *
 * Called only by `NativeTerminalPane` after a `presented === true` receipt
 * whose captured identity matched the pane's current binding. Returns the
 * number of subscribers notified. A throwing listener cannot starve the rest.
 */
export function emitNativeTerminalPresentation(
  receipt: NativeTerminalPresentationReceipt,
): number {
  const binding = durableBindings.get(receipt.backendSessionId);
  if (binding?.budget && !binding.budget.isExpired() &&
      receipt.bindingKey !== null && receipt.daemonEpoch !== undefined &&
      matchesAttachTuple(binding.tuple, {
        ...receipt, bindingKey: receipt.bindingKey, daemonEpoch: receipt.daemonEpoch,
      })) {
    // Only the exact current tuple's accepted presentation completes startup.
    // A late receipt cannot revive an expired attempt.
    binding.budget = null;
  }
  let delivered = 0;
  for (const [subscriptionId, record] of [...presentationSubscriptions]) {
    if (presentationSubscriptions.get(subscriptionId) !== record) continue;
    if (!presentationMatches(record.subscription, receipt)) continue;
    delivered += 1;
    try {
      record.listener(receipt);
    } catch (error) {
      switchDebug("terminal.lifecycle.presentation.listener.error", {
        subscriptionId,
        backendSessionId: receipt.backendSessionId,
        attemptGeneration: receipt.attemptGeneration,
        error: String(error),
      });
    }
  }
  // Stage log: identity/generation and delivery only. Never shell input or CWD.
  switchDebug("terminal.lifecycle.presentation.emitted", {
    frontendSessionId: receipt.frontendSessionId,
    paneIdentity: receipt.paneIdentity,
    backendSessionId: receipt.backendSessionId,
    bindingKey: receipt.bindingKey,
    attemptGeneration: receipt.attemptGeneration,
    delivered,
  });
  return delivered;
}

/**
 * Whether a positive presentation receipt for `tuple` would still change anything here: a
 * detachment held for this surface, an unfinished startup budget, or a matching subscriber.
 * A pane that already consumed the same tuple skips the receipt when none is left.
 */
export function nativeTerminalPresentationPending(tuple: PaneAttachTuple): boolean {
  if (detachmentsWaitingForPresentation.has(tuple.backendSessionId)) return true;
  const budget = durableBindings.get(tuple.backendSessionId)?.budget;
  if (budget && !budget.isExpired()) return true;
  for (const { subscription } of presentationSubscriptions.values()) {
    if (presentationMatches(subscription, tuple)) return true;
  }
  return false;
}

/** Mirrors `NATIVE_TERMINAL_HIBERNATED_EVENT` in `src-tauri/src/native_terminal/surface_host.rs`. */
const NATIVE_TERMINAL_HIBERNATED_EVENT = "native_terminal_hibernated";

/** Mirrors `NativeTerminalHibernatedPayload` (camelCase) in `surface_host.rs`. */
export type NativeTerminalHibernatedPayload = {
  readonly sessionId: string;
  readonly backendSessionId: string;
};

type NativeTerminalHibernationListener = (payload: NativeTerminalHibernatedPayload) => void;

const hibernationSubscribers = new Map<string, Set<NativeTerminalHibernationListener>>();
// One Tauri listener serves every subscribed pane. The epoch fences a registration that
// resolves after the last subscriber left (or a test reset), so it is disposed, not kept.
let hibernationListenerEpoch = 0;
let hibernationRegistration: Promise<void> | null = null;
let hibernationUnlisten: (() => void) | null = null;

function isNativeTerminalHibernatedPayload(payload: unknown): payload is NativeTerminalHibernatedPayload {
  if (typeof payload !== "object" || payload === null) return false;
  const { sessionId, backendSessionId } = payload as Record<string, unknown>;
  return typeof sessionId === "string" && sessionId.length > 0 &&
    typeof backendSessionId === "string" && backendSessionId.length > 0;
}

function ensureHibernationListener(): void {
  if (hibernationRegistration) return;
  const epoch = hibernationListenerEpoch;
  // Owner-routed (emit_to): listen on this window only, see listenToThisWindow in tauri.ts.
  // Wrapped so a bridge that throws synchronously is handled like a rejected registration.
  hibernationRegistration = new Promise<() => void>((resolve) => {
    resolve(listen<unknown>(
      NATIVE_TERMINAL_HIBERNATED_EVENT,
      (event) => { handleNativeTerminalHibernated(event.payload); },
      { target: currentWindowLabel() },
    ));
  }).then((unlisten) => {
    if (epoch !== hibernationListenerEpoch) {
      unlisten();
      return;
    }
    hibernationUnlisten = unlisten;
  }, (error: unknown) => {
    if (epoch === hibernationListenerEpoch) hibernationRegistration = null;
    switchDebug("terminal.lifecycle.hibernated.listen.error", { error: String(error) });
  });
}

function releaseHibernationListener(): void {
  hibernationListenerEpoch += 1;
  hibernationRegistration = null;
  const unlisten = hibernationUnlisten;
  hibernationUnlisten = null;
  unlisten?.();
}

/**
 * Applies a Tier-2 hibernation of a hidden local pane (`native_terminal_hibernated`).
 *
 * The backend dropped the session's GUI terminal, so nothing cached here may stand in for a
 * live attachment: the next attach must run `cmd_native_terminal_attach` and rebuild the
 * surface cold. Hibernation is not an exit. The durable binding, settled exits and session
 * generation stay untouched, and nothing here reports an error or a missing session.
 *
 * The backend only hibernates a surface it already detached, so a session this lifecycle
 * still holds attached (a visible pane, or an attach that started after that detach) is a
 * stale event and is ignored: tearing it down would blank a live surface. Returns whether
 * the event invalidated anything.
 */
export function handleNativeTerminalHibernated(payload: unknown): boolean {
  if (!isNativeTerminalHibernatedPayload(payload)) {
    switchDebug("terminal.lifecycle.hibernated.invalid", {});
    return false;
  }
  const { sessionId, backendSessionId } = payload;
  if (attachedSessionIds.has(sessionId)) {
    switchDebug("terminal.lifecycle.hibernated.stale", {
      backendSessionId: sessionId,
      generation: getSessionGeneration(sessionId),
    });
    return false;
  }
  // Not attached means no operation is queued or reusable either; drop whatever a settled
  // attachment left so no later attach can mistake it for a live one.
  attachments.delete(sessionId);
  queuedAttachments.delete(sessionId);
  switchDebug("terminal.lifecycle.hibernated", {
    backendSessionId: sessionId,
    reportedBackendSessionId: backendSessionId,
    generation: getSessionGeneration(sessionId),
  });
  for (const listener of [...(hibernationSubscribers.get(sessionId) ?? [])]) {
    try {
      listener(payload);
    } catch (error) {
      switchDebug("terminal.lifecycle.hibernated.listener.error", {
        backendSessionId: sessionId,
        error: String(error),
      });
    }
  }
  return true;
}

/**
 * Observes hibernation of one native session (keyed like every lifecycle call, by the
 * backend session ID the pane attaches). The Tauri event listener lives exactly as long as
 * at least one subscription does. Returns an unsubscribe function.
 */
export function subscribeNativeTerminalHibernation(
  sessionId: string,
  listener: NativeTerminalHibernationListener,
): () => void {
  let listeners = hibernationSubscribers.get(sessionId);
  if (!listeners) {
    listeners = new Set();
    hibernationSubscribers.set(sessionId, listeners);
  }
  // Each subscription owns its own entry, so one listener subscribed twice unsubscribes once each.
  const entry: NativeTerminalHibernationListener = (payload) => listener(payload);
  listeners.add(entry);
  ensureHibernationListener();
  return () => {
    const current = hibernationSubscribers.get(sessionId);
    if (!current?.delete(entry)) return;
    if (current.size === 0) hibernationSubscribers.delete(sessionId);
    if (hibernationSubscribers.size === 0) releaseHibernationListener();
  };
}

function matchesSettledNativeTerminalExit(
  frontendSessionId: string,
  expected: Pick<PaneAttachTuple, "backendSessionId" | "incarnation" | "daemonEpoch" | "bindingKey" | "attemptGeneration">,
): boolean {
  const settled = settledNativeTerminalExits.get(expected.backendSessionId);
  return Boolean(settled && settled.frontendSessionId === frontendSessionId &&
    settled.incarnation === expected.incarnation && settled.daemonEpoch === expected.daemonEpoch &&
    settled.bindingKey === expected.bindingKey && settled.attemptGeneration === expected.attemptGeneration);
}

/**
 * Settles the exit of one durable native incarnation.
 *
 * A stale tuple (different incarnation, epoch, binding or attempt) is refused so the caller
 * can retry. The matching tuple settles exactly once and stays idempotent afterwards: the
 * durable binding is dropped, but the settled tuple is remembered so a duplicate exit
 * receipt for the same incarnation still reports `true` rather than looking like an
 * unknown session.
 */
export function settleNativeTerminalExit(
  frontendSessionId: string,
  expected: Pick<PaneAttachTuple, "backendSessionId" | "incarnation" | "daemonEpoch" | "bindingKey" | "attemptGeneration">,
): boolean {
  const current = durableBindings.get(expected.backendSessionId)?.tuple;
  if (!current) {
    // The binding is already gone: either this exact exit settled earlier (idempotent
    // repeat) or the session was never bound here. Anything else stays retryable.
    return matchesSettledNativeTerminalExit(frontendSessionId, expected);
  }
  if (current.frontendSessionId !== frontendSessionId ||
      current.incarnation !== expected.incarnation || current.daemonEpoch !== expected.daemonEpoch ||
      current.bindingKey !== expected.bindingKey || current.attemptGeneration !== expected.attemptGeneration) return false;
  bumpSessionGeneration(expected.backendSessionId);
  attachedSessionIds.delete(expected.backendSessionId);
  attachments.delete(expected.backendSessionId);
  queuedAttachments.delete(expected.backendSessionId);
  const pending = pendingDetachments.get(expected.backendSessionId);
  if (pending) {
    pendingDetachments.delete(expected.backendSessionId);
    pending.resolve(false);
  }
  cancelHeldDetachmentsFor(expected.backendSessionId);
  releasePresentationWaiters(expected.backendSessionId);
  durableBindings.delete(expected.backendSessionId);
  rememberSettledNativeTerminalExit(expected.backendSessionId, {
    frontendSessionId,
    incarnation: expected.incarnation,
    daemonEpoch: expected.daemonEpoch,
    bindingKey: expected.bindingKey,
    attemptGeneration: expected.attemptGeneration,
  });
  // The exit already resolved the detachments it owned above, so the counter is dropped
  // with the binding; a later re-bind starts this session's generations from zero again.
  sessionGenerations.delete(expected.backendSessionId);
  return true;
}

export function detachNativeTerminalLifecycle(
  sessionId: string,
  operation: NativeTerminalLifecycleOperation<void>,
): Promise<boolean> {
  const generation = getSessionGeneration(sessionId);
  switchDebug("terminal.lifecycle.detach.requested", {
    backendSessionId: sessionId,
    generation,
  });
  return new Promise<boolean>((resolve, reject) => {
    const pending: PendingDetachment = {
      sessionId,
      generation,
      operation,
      resolve,
      reject,
    };
    const replaced = pendingDetachments.get(sessionId);
    if (replaced) replaced.resolve(false);
    pendingDetachments.set(sessionId, pending);
    switchDebug("terminal.lifecycle.detach.queued", {
      backendSessionId: sessionId,
      generation,
      pendingDetachmentCount: pendingDetachments.size,
    });
    queueMicrotask(() => {
      if (pendingDetachments.get(sessionId) !== pending) return;
      pendingDetachments.delete(sessionId);
      releasePresentationWaiters(sessionId);
      if (getSessionGeneration(sessionId) !== generation) {
        pending.resolve(false);
        return;
      }
      executeDetachment(pending);
    });
  });
}

function enqueueNativeTerminalLifecycle<T>(
  sessionId: string,
  operation: NativeTerminalLifecycleOperation<T>,
): Promise<T> {
  const previous = lifecycleTails.get(sessionId);
  if (!previous) {
    return startLifecycleOperation(sessionId, operation);
  }

  const result = previous.then(operation);
  const tail = result.then(
    () => undefined,
    () => undefined,
  );
  lifecycleTails.set(sessionId, tail);
  void tail.finally(() => {
    if (lifecycleTails.get(sessionId) === tail) {
      lifecycleTails.delete(sessionId);
    }
  });
  return result;
}

export function resetNativeTerminalLifecycleForTest(): void {
  nativeRendererUnavailable = false;
  nativeRendererListeners.clear();
  durableBindings.clear();
  settledNativeTerminalExits.clear();
  lifecycleTails.clear();
  inFlightAttachIpcs.clear();
  attachedSessionIds.clear();
  attachments.clear();
  queuedAttachments.clear();
  sessionGenerations.clear();
  pendingDetachments.clear();
  for (const waiters of detachmentsWaitingForPresentation.values()) {
    for (const waiter of waiters) clearPresentationWaitTimeout(waiter);
  }
  detachmentsWaitingForPresentation.clear();
  presentationSubscriptions.clear();
  hibernationSubscribers.clear();
  releaseHibernationListener();
}
