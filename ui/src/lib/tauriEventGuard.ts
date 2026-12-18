interface TauriEventPluginInternals {
  unregisterListener?: (event: string, eventId: number) => void;
}

const GUARDED = Symbol.for("ferryx.tauriEventUnlistenGuarded");

type GuardedUnregisterListener = ((event: string, eventId: number) => void) & {
  [GUARDED]?: boolean;
};

function isMissingListenerHandlerError(error: unknown): boolean {
  if (!(error instanceof TypeError)) {
    return false;
  }
  const message = error.message;
  return (
    message.includes("handlerId") ||
    message.includes("listeners[eventId]")
  );
}

// Tauri 2.11's webview `unregisterListener` indexes `listeners[eventId].handlerId` without
// checking that the entry still exists, turning idempotent/raced unlisten calls into unhandled
// rejections; guarding it keeps live unregistration and Rust-side `plugin:event|unlisten` intact.
export function installTauriEventUnlistenGuard(
  targetWindow: { __TAURI_EVENT_PLUGIN_INTERNALS__?: TauriEventPluginInternals } | undefined =
    typeof window !== "undefined"
      ? (window as unknown as { __TAURI_EVENT_PLUGIN_INTERNALS__?: TauriEventPluginInternals })
      : undefined,
): boolean {
  const internals = targetWindow?.__TAURI_EVENT_PLUGIN_INTERNALS__;
  if (!internals || typeof internals.unregisterListener !== "function") {
    return false;
  }
  const original = internals.unregisterListener as GuardedUnregisterListener;
  if (original[GUARDED]) {
    return true;
  }
  const guarded: GuardedUnregisterListener = (event: string, eventId: number) => {
    try {
      return original.call(internals, event, eventId);
    } catch (error) {
      if (isMissingListenerHandlerError(error)) {
        return;
      }
      throw error;
    }
  };
  guarded[GUARDED] = true;
  try {
    internals.unregisterListener = guarded;
  } catch {
    return false;
  }
  return true;
}
