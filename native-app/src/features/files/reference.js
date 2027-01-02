// The file protocol, which this app shares with the phone build of the desktop app. This file is
// JavaScript with a separate reference.d.ts because that code is checked by its own, looser tsconfig.
export { errorCode, openWorktreeFileStream, pipeRawStreamRanges, readWholeFile, remoteAssetReader, WORKTREE_FILE_STREAM_OPEN_ROUTE, WORKTREE_FILE_STREAM_PREFIX } from "../../../../ui/src/remote/remoteFileRead";
export { isStreamableRemoteMediaPath } from "../../../../ui/src/lib/filePreviewTypes";
export { classifyAssetReference, toBase64 } from "../../../../ui/src/lib/previewAssets";
export { resolveMarkdownDocumentPath } from "../../../../ui/src/lib/markdownDocLink";
