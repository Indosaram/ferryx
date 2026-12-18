import { useEffect, useRef, useState, type ReactNode } from "react";
import { listen } from "@tauri-apps/api/event";

import {
  deliverDesignFeedback,
  extractBrowserErrorCode,
  finishBrowserElementPick,
  focusBrowser,
  getBrowserSnapshotCapability,
  injectBrowserElementPicker,
  onBrowserElementPicked,
  removeBrowserElementPicker,
  type BrowserDesignSnapshot,
  type BrowserSnapshotCapability,
  type DesignFeedbackTarget,
} from "../../lib/browserTauri";
import { BrowserDesignFeedbackPopover } from "../BrowserDesignFeedbackPopover";

/** A failed pick step names the action; `null` clears an earlier failure. */
export type ElementPickFailure = { action: string; error: unknown } | null;

type ElementPickOptions = {
  browserId: string;
  designFeedbackTargets: DesignFeedbackTarget[];
  onFailure: (failure: ElementPickFailure) => void;
  /** A parent that drives the armed state (the toolbar's `elementPicking` prop). */
  picking?: boolean;
  onToggle?: () => void;
  /**
   * Hand the page keyboard focus once the picker is armed. A Chromium engine tab needs it: on
   * macOS its page is a window of the engine app, and Chromium drops mouse-moved events for a
   * window that is neither key nor main, so while Ferryx (where the user just chose "Select
   * element") stays active the page never sees `mouseover` and draws no hover outline.
   */
  focusPageOnArm?: boolean;
};

export type ElementPick = {
  picking: boolean;
  supported: boolean;
  toggle: () => void;
  popover: ReactNode;
};

/**
 * The element-pick -> design-feedback flow for one browser tab: capability, armed state, the
 * pick listener and the feedback popover. The Ferryx toolbar and a Chromium tab's pane tools
 * (whose engine hides that toolbar) share it.
 */
export function useBrowserElementPick({ browserId, designFeedbackTargets, onFailure, picking: pickingProp, onToggle, focusPageOnArm = false }: ElementPickOptions): ElementPick {
  const [snapshotCapability, setSnapshotCapability] = useState<BrowserSnapshotCapability | null>(null);
  const [picking, setPicking] = useState(pickingProp ?? false);
  const [designSnapshot, setDesignSnapshot] = useState<BrowserDesignSnapshot | null>(null);
  const [designSending, setDesignSending] = useState(false);
  const [designError, setDesignError] = useState<string | null>(null);
  const onFailureRef = useRef(onFailure);
  onFailureRef.current = onFailure;

  // Picking needs native snapshot capture AND this tab's isolated-world bridge, which the
  // backend reports as `pick`. An unknown capability (an older backend without the command)
  // keeps the control as-is; a reported capability enables picking only when `pick` is true.
  const supported = snapshotCapability === null || snapshotCapability.pick === true;

  useEffect(() => {
    if (pickingProp !== undefined) setPicking(pickingProp);
  }, [pickingProp]);

  const pickBrowserIdRef = useRef(browserId);
  useEffect(() => {
    // A picker armed for one browser must not stay pressed for another reusing this host.
    if (pickBrowserIdRef.current === browserId) return;
    pickBrowserIdRef.current = browserId;
    setPicking(false);
    setDesignSnapshot(null);
    setDesignError(null);
  }, [browserId]);

  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    let lastTrustedBridge: unknown;
    // The IPC binding may be unavailable or partial, and rendering must never break over it:
    // deferring the call into the promise chain routes any such failure into the catch below.
    const refreshCapability = () => {
      void Promise.resolve()
        .then(() => getBrowserSnapshotCapability(browserId))
        .then((capability) => {
          if (!disposed) setSnapshotCapability(capability ?? null);
        })
        .catch(() => {
          // Older backends do not expose the capability command; leave the control untouched.
        });
    };
    refreshCapability();
    // `pick` depends on the tab's trusted bridge, which the backend records after creation
    // (and on Windows upgrades later still). Re-read the capability when it changes.
    void Promise.resolve()
      .then(() =>
        listen<{ browserId?: string; trustedBridge?: unknown }>("browser_state_changed", (event) => {
          const { browserId: changedId, trustedBridge } = event.payload ?? {};
          if (changedId !== browserId || trustedBridge === undefined) return;
          if (trustedBridge === lastTrustedBridge) return;
          lastTrustedBridge = trustedBridge;
          refreshCapability();
        }),
      )
      .then((cleanup) => {
        if (disposed) cleanup();
        else unlisten = cleanup;
      })
      .catch(() => {
        // Without the event the capability stays as first read; the control still renders.
      });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [browserId]);

  useEffect(() => {
    if (!picking) return;
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void onBrowserElementPicked((payload) => {
      if (payload.browserId !== browserId) return;
      // The backend disarms the picker as part of finishing the pick.
      setPicking(false);
      void finishBrowserElementPick(browserId)
        .then((snapshot) => {
          onFailureRef.current(null);
          setDesignSnapshot(snapshot);
        })
        .catch((error: unknown) => onFailureRef.current({ action: "Element pick", error }));
    }).then((cleanup) => {
      if (disposed) cleanup();
      else unlisten = cleanup;
    }).catch((error: unknown) => {
      // A missing subscription means a pick could never complete; say so instead of leaving the
      // picker armed and permanently silent.
      if (!disposed) onFailureRef.current({ action: "Element pick listener", error });
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [picking, browserId]);

  const toggle = () => {
    // Arming the picker is the user's action; a rejection here would otherwise leave the
    // control pressed with nothing listening for a pick.
    const nextPicking = !picking;
    const request = picking ? removeBrowserElementPicker(browserId) : injectBrowserElementPicker(browserId);
    setPicking(nextPicking);
    void request
      .then(() => {
        onFailureRef.current(null);
        if (!nextPicking || !focusPageOnArm) return;
        return focusBrowser(browserId).catch((error: unknown) => {
          onFailureRef.current({ action: "Element picker focus", error });
        });
      })
      .catch((error: unknown) => {
        // The page kept its previous picker state, so the control does too.
        setPicking(!nextPicking);
        onFailureRef.current({ action: "Element picker", error });
      });
    onToggle?.();
  };

  const popover = designSnapshot ? (
    <BrowserDesignFeedbackPopover
      snapshot={designSnapshot}
      targets={designFeedbackTargets}
      sending={designSending}
      error={designError}
      onSend={(request) => {
        const snapshot = designSnapshot;
        if (!snapshot) return;
        setDesignSending(true);
        setDesignError(null);
        void deliverDesignFeedback({ sessionId: request.sessionId, memo: request.memo, snapshot, workspaceId: request.workspaceId })
          .then(() => { setDesignSnapshot(null); setDesignSending(false); })
          .catch((error: unknown) => {
            setDesignError(`Design feedback failed: ${extractBrowserErrorCode(error)}`);
            setDesignSending(false);
          });
      }}
      onCancel={() => { setDesignSnapshot(null); setDesignError(null); setPicking(false); }}
    />
  ) : null;

  return { picking, supported, toggle, popover };
}
