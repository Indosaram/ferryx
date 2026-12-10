import { useSyncExternalStore } from "react";

/**
 * Whether anyone can see this page. A minimized or fully hidden window reports `hidden`, and
 * periodic UI work (clocks, retry loops, CSS animations) should go quiet until it is shown again.
 */
export interface PageVisibility {
  isHidden(): boolean;
  subscribe(listener: () => void): () => void;
}

export const documentPageVisibility: PageVisibility = {
  isHidden: () => typeof document !== "undefined" && document.visibilityState === "hidden",
  subscribe: (listener) => {
    if (typeof document === "undefined") return () => undefined;
    document.addEventListener("visibilitychange", listener);
    return () => document.removeEventListener("visibilitychange", listener);
  },
};

export function usePageHidden(): boolean {
  return useSyncExternalStore(documentPageVisibility.subscribe, documentPageVisibility.isHidden, () => false);
}

export const PAGE_HIDDEN_ATTRIBUTE = "data-page-hidden";

/**
 * Mirrors page visibility onto `<html data-page-hidden>` so CSS can pause infinite animations
 * (spinners, pulses) that otherwise keep the web content process compositing while minimized.
 */
export function installPageHiddenAttribute(visibility: PageVisibility = documentPageVisibility): () => void {
  if (typeof document === "undefined") return () => undefined;
  const root = document.documentElement;
  const sync = () => {
    if (visibility.isHidden()) root.setAttribute(PAGE_HIDDEN_ATTRIBUTE, "");
    else root.removeAttribute(PAGE_HIDDEN_ATTRIBUTE);
  };
  sync();
  const unsubscribe = visibility.subscribe(sync);
  return () => {
    unsubscribe();
    root.removeAttribute(PAGE_HIDDEN_ATTRIBUTE);
  };
}
