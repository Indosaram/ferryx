// The browser protocol, which this app shares with the phone build of the desktop app. JavaScript
// with a separate reference.d.ts because that code is checked by its own, looser tsconfig.
export { BrowserClient } from "../../../../ui/src/remote/browserClient";
export { buildPointClickParams, reconcileMapRevision } from "../../../../ui/src/remote/browserProtocol";
export { doneBrowserHandoff, getBrowserHandoffStatus, parseBrowserHandoffFrame, supportsBrowserHandoff } from "../../../../ui/src/remote/browserHandoff";
export {
  BrowserRouteError,
  canOpenBrowserView,
  closeHeadlessTab,
  getEngineInstallStatus,
  installBrowserEngine,
  isHeadlessBrowserId,
  normalizeTabUrl,
  openHeadlessTab,
  parseEngineInstallFrame,
} from "../../../../ui/src/remote/headlessBrowserApi";
export { createRemoteInputQueue } from "../../../../ui/src/remote/remoteInputQueue";
export { useRemoteBrowserDriver } from "../../../../ui/src/remote/useRemoteBrowserDriver";
