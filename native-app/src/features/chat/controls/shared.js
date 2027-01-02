// How today's phone app reads an agent's question, changes its settings and starts a chat, used as it
// is so that both apps do the same. This file is JavaScript with a separate shared.d.ts because ui/
// is checked by its own, looser tsconfig.
export { buildSessionAgentLaunchStartup, CHAT_LAUNCH_HARNESS_SPECS, getChatAgentLaunchCapabilities, LAUNCHABLE_CHAT_AGENTS } from "../../../../../ui/src/lib/chatLaunchTypes";
export { getContinuationAffordance } from "../../../../../ui/src/lib/agentResumeAffordance";
export { agentDisplayNameForType } from "../../../../../ui/src/lib/agentTitle";
export { buildRemoteSessionCreateRequest } from "../../../../../ui/src/remote/sessionCreateRequest";
export { applyReferenceControl, REFERENCE_CONTROL_EFFORT_ID, REFERENCE_CONTROL_MODEL_ID } from "../../../../../ui/src/remote/chat/referenceControl";
export {
  referenceAnswerFromText,
  referenceAnswerTextWithAttachments,
  referenceApprovalRows,
  referenceOptionRemembers,
  referencePromptErrorIsStale,
} from "../../../../../ui/src/remote/chat/referencePromptAnswer";
export {
  referenceAnswerIsSingleChoice,
  referencePromptNeedsConfirmation,
  referenceSelectableIndices,
  TERMINAL_CONTINUE_V1,
} from "../../../../../ui/src/remote/chat/referenceTypes";
