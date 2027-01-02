// The rules of today's phone app for what is written in a chat, used as they are so that both apps
// store drafts, limit files and read a typed answer the same way. This file is JavaScript with a
// separate shared.d.ts because ui/ is checked by its own, looser tsconfig.
export { chipMarkdown, chipTriggerAt, citationMarkdown } from "../../../../../ui/src/remote/chat/composer/chips";
export { LARGE_PASTE_BYTES, isPromptTooLong, promptLengthMessage } from "../../../../../ui/src/remote/chat/composer/composerLimits";
export { formatFileSize, slashCommandText, slashNameMatches, slashTokenAt, STOP_ARM_MS } from "../../../../../ui/src/remote/chat/composer/composerText";
export { readStashes, removeStash, saveStash, stashableDraft } from "../../../../../ui/src/remote/chat/composer/promptStash";
export { INITIAL_RECALL, stepRecall } from "../../../../../ui/src/remote/chat/composer/recallHistory";
export { ReferenceDraftStore } from "../../../../../ui/src/remote/chat/referenceDraft";
export {
  referenceFileLimitMessage,
  referenceMentionInsertion,
  referenceMentionPathOf,
  referenceSentWords,
  stageReferenceChatFile,
} from "../../../../../ui/src/remote/chat/referenceFiles";
export { ReferenceQueueStore } from "../../../../../ui/src/remote/chat/referenceQueue";
export {
  canonicalReferenceRegistryId,
  REFERENCE_SUBMIT_MAX_CHARS,
  REFERENCE_WORKSPACE_FILES_V1,
  referenceChatRoute,
  referenceDraftKey,
  referenceNativeKindFromRegistryId,
  referenceNativeKindIsNative,
  referenceTargetKey,
} from "../../../../../ui/src/remote/chat/referenceTypes";
export { migrateLegacyFollowUpQueue, parseSendQueueRows, queuedNothing, SEND_QUEUE_CAPABILITY } from "../../../../../ui/src/remote/chat/scheduledSendQueue";
