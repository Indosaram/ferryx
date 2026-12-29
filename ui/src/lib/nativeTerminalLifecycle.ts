import { switchDebug } from "./switchDebug";
import type { PaneAttachTuple, TerminalSession } from "./types";
import { createAttemptBudget, matchesAttachTuple, type AttemptBudget } from "./localSplitContract";
import { isPairedProxySessionId, isPairedWorkspaceId } from "./remoteProject";

/**
 * Builds the compositor binding key for a native terminal surface.
 *
 * `remoteConnectionState` never changes the local daemon PTY or output hub, and
 * paired daemon proxies (`daemon:` workspaces / `daemon-session:` backends) keep
 * the same local output hub live across controller generation changes during
 * make-before-break route upgrades and recoveries. Omitting those transient
 * fields prevents tearing down and blanking the native compositor view on
 * transport flaps.
 */
export function nativeTerminalBindingKey(
  backendSessionId: string,
  identity?: {
    readonly workspaceId?: string | null;
    readonly daemonEpoch?: string | null;
    readonly remoteGeneration?: number | null;
    readonly incarnation?: string | null;
    /** Callers pass it with the session; it never feeds the key. */
    readonly remoteConnectionState?: TerminalSession["remoteConnectionState"];
  } | null,
): string {
  const isPaired =
    isPairedWorkspaceId(identity?.workspaceId) || isPairedProxySessionId(backendSessionId);
  const generation = isPaired ? 0 : (identity?.remoteGeneration ?? 0);
  return `${backendSessionId}:${identity?.daemonEpoch ?? ""}:${generation}:${identity?.incarnation != null ? `:${identity.incarnation}` : ""}`;
}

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
// flight. The next attach for the same backend ID waits on them. A detach runs at once, and once more
// when they settle: an attach that finishes after its pane left shows the surface again.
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
    const lateAttach = inFlightAttachIpcs.get(pending.sessionId);
    if (!lateAttach) {
      await pending.operation();
      return;
    }
    const refused = await pending.operation().then(() => false, () => true);
    await lateAttach;
    if (sessionGenerations.get(pending.sessionId) !== pending.generation) return;
    await pending.operation().catch((error: unknown) => {
      // The first one took effect and the attach then failed, so nothing is left to detach.
      if (refused) throw error;
    });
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
}
