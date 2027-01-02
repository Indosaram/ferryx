// What the previous app and packages/remote-core already know about terminals. This file is JavaScript
// with a separate shared.d.ts for the same reason as src/connection/engine.js.
export { parseInputControlMessage } from "../../../../packages/remote-core/src/terminalInput";
export { parseSearchMessage } from "../../../../packages/remote-core/src/terminalGridProtocol";
export {
  addFavoriteKey,
  BUILTIN_AGENT_QA_KEYS,
  BUILTIN_KEY_PACKS,
  CORE_PACK_ID,
  DEFAULT_MOBILE_KEY_DOCK_CONFIG,
  loadMobileKeyDockConfig,
  parseKeySequenceInput,
  removeFavoriteKey,
  reorderFavoriteKey,
  validateCustomKeyInput,
} from "../../../../ui/src/components/mobileKeyDockConfig";
export { charIndexToGridCol, tokenAtCell } from "../../../../ui/src/lib/terminalLinkParser";
export { quoteRemotePath, terminalPaste } from "../../../../ui/src/lib/terminalPaste";
