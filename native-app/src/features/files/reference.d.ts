export type FileReadResponse = { readonly status: number; readonly body: string };
export type FileReadSendOptions = { readonly signal?: AbortSignal; readonly machineId?: string | null };
export type FileReadSend = (body: string, options?: FileReadSendOptions) => Promise<FileReadResponse | null>;
export type BinaryKind = "image" | "audio" | "video" | "pdf" | "asset";

export type FileRead = {
  readonly relPath: string;
  readonly text: string;
  readonly language: string | null;
  readonly line: number | null;
  readonly kind: BinaryKind | null;
  readonly mediaType: string | null;
  readonly size: number | null;
  readonly bytes: Uint8Array | null;
};
export type FileReadOutcome =
  | { readonly ok: true; readonly file: FileRead }
  | { readonly ok: false; readonly response: FileReadResponse | null };
export type ReadWholeFileOptions = FileReadSendOptions & { readonly onProgress?: (loaded: number, total: number) => void };
/** Null when the answer could not be read. */
export function readWholeFile(send: FileReadSend, request: Readonly<Record<string, unknown>>, options: ReadWholeFileOptions): Promise<FileReadOutcome | null>;
export function errorCode(body: string): string | null;

export type OpenedStream = {
  readonly streamToken: string;
  readonly relPath: string;
  readonly kind: BinaryKind;
  readonly mediaType: string;
  readonly size: number;
  readonly version: string;
};
export type OpenStreamOutcome =
  | { readonly ok: true; readonly stream: OpenedStream }
  /** `unsupported`: the computer's Ferryx is older than streams. */
  | { readonly ok: false; readonly unsupported: boolean; readonly response: FileReadResponse | null };
export const WORKTREE_FILE_STREAM_OPEN_ROUTE: string;
export const WORKTREE_FILE_STREAM_PREFIX: string;
export function openWorktreeFileStream(send: FileReadSend, request: Readonly<Record<string, unknown>>, options: FileReadSendOptions): Promise<OpenStreamOutcome>;
export type FetchStreamRange = (streamToken: string, range: string, options?: FileReadSendOptions) => Promise<{ readonly status: number; readonly body: Uint8Array } | null>;
/** False when the computer stopped answering with the ranges that were asked for. */
export function pipeRawStreamRanges(
  fetchRange: FetchStreamRange,
  stream: OpenedStream,
  options: ReadWholeFileOptions & { readonly onChunk: (chunk: Uint8Array) => Promise<void> | void },
): Promise<boolean>;

export type ReadAsset = (chain: readonly string[], signal: AbortSignal) => Promise<{ readonly mediaType: string; readonly bytes: Uint8Array }>;
/** Reads files that a document names; the computer checks each step of the chain. */
export function remoteAssetReader(send: FileReadSend, request: Readonly<Record<string, unknown>>, machineId?: string | null): ReadAsset;

export function isStreamableRemoteMediaPath(path: string): boolean;
export type AssetReference = { readonly kind: "unsafe" | "remote" | "inline" | "local" } | { readonly kind: "fragment"; readonly id: string };
export function classifyAssetReference(reference: string): AssetReference;
export function toBase64(bytes: Uint8Array): string;
export function resolveMarkdownDocumentPath(resolvedPath: string, relativePath: string): string;
