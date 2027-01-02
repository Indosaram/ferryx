// The chat model of today's phone app, used as it is so that both apps read a computer's answers the
// same way. This file is JavaScript with a separate shared.d.ts because ui/ is checked by its own,
// looser tsconfig.
import { fetchAgentConversation } from "../../../../../ui/src/remote/agentConversation";

export { turnWithoutHubContext } from "../../../../../ui/src/lib/hubContext";
export {
  classifyReferenceHistoryBody,
  encodeReferenceHistoryAfter,
  formatWorkedDuration,
  mapAgentConversation,
  parseTimestamp,
  referenceHistoryErrorIsIdentity,
} from "../../../../../ui/src/remote/agentConversation";
export { AGENT_FAILURE_SOURCE, agentFailureLabel, collapseAgentFailures } from "../../../../../ui/src/remote/chat/agentFailure";
export { partExitCode, planPartMarkdown, tailLines } from "../../../../../ui/src/remote/chat/messages/partKinds";
export { referenceSentWords, referenceSplitStagedFiles } from "../../../../../ui/src/remote/chat/referenceFiles";
export { createReferenceHistorySync, referenceHistoryTurnFingerprints, referenceTurnIsOpen } from "../../../../../ui/src/remote/chat/referenceHistorySync";
export { loadReferencePayload } from "../../../../../ui/src/remote/chat/referencePayload";
export { canonicalReferenceRegistryId, referenceChatRoute, referenceHistoryDisclosure, referenceTargetKey } from "../../../../../ui/src/remote/chat/referenceTypes";
export { advanceVisit, EMPTY_VISIT } from "../../../../../ui/src/remote/chat/workspace/timelineWatermark";

/**
 * One page of the older kind of history. `read` gives the answer as text: React Native's Response
 * would read its bytes as Latin-1.
 */
export const readAgentConversation = (sessionId, cursor, read, signal) =>
  fetchAgentConversation({
    baseUrl: "",
    token: "",
    sessionId,
    cursor,
    signal,
    transport: {
      async fetchLike(path) {
        const { status, text } = await read(path);
        return { status, headers: {}, body: { slice: () => ({ buffer: text }) } };
      },
    },
  });
