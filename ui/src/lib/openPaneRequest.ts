// A request to show a pane that the supervisor's computer opened, by its daemon session id. The
// desktop app focuses or adopts it as a tab; the phone app opens it once its computer lists it.
const OPEN_PANE_EVENT = "ferryx:open-pane";

export type OpenPaneRequest = {
  readonly sessionId: string;
  /** The pane's folder: the desktop opens the project that holds it when the open one cannot. */
  readonly cwd?: string;
};

export function requestOpenPane(request: OpenPaneRequest): void {
  window.dispatchEvent(new CustomEvent<OpenPaneRequest>(OPEN_PANE_EVENT, { detail: request }));
}

export function onOpenPaneRequest(handler: (request: OpenPaneRequest) => void): () => void {
  const listener = (event: Event) => handler((event as CustomEvent<OpenPaneRequest>).detail);
  window.addEventListener(OPEN_PANE_EVENT, listener);
  return () => window.removeEventListener(OPEN_PANE_EVENT, listener);
}
