// Compose attachments state machine & async loader (Contract §4 + §8 defect fixes).
import type {
  AttachmentFileReader,
  AttachmentSanitizer,
  ComposeAttachment,
  SelectedFile,
} from "./ports";

export const MAX_FILE_SIZE = 25 * 1024 * 1024; // 25 MiB
export const MAX_TOTAL_SIZE = 50 * 1024 * 1024; // 50 MiB
export const MAX_FILE_COUNT = 10;

// CHECK: Contract §4 states "maps 21 extensions" but lists 20 extensions.
// Confirm whether an extra extension (e.g. `htm` or `json`) exists in the original map.
const EXTENSION_MIME_MAP: Readonly<Record<string, string>> = {
  pdf: "application/pdf",
  doc: "application/msword",
  docx: "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
  xls: "application/vnd.ms-excel",
  xlsx: "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
  ppt: "application/vnd.ms-powerpoint",
  pptx: "application/vnd.openxmlformats-officedocument.presentationml.presentation",
  png: "image/png",
  jpg: "image/jpeg",
  jpeg: "image/jpeg",
  gif: "image/gif",
  svg: "image/svg+xml",
  webp: "image/webp",
  txt: "text/plain",
  csv: "text/csv",
  html: "text/html",
  zip: "application/zip",
  gz: "application/gzip",
  mp3: "audio/mpeg",
  mp4: "video/mp4",
};

export function getMimeType(filename: string): string {
  const dot = filename.lastIndexOf(".");
  if (dot === -1 || dot === filename.length - 1) return "application/octet-stream";
  const ext = filename.slice(dot + 1).toLowerCase();
  return EXTENSION_MIME_MAP[ext] ?? "application/octet-stream";
}

/**
 * Exact decoded byte length of a base64 string (fixes Contract §8 defect where
 * `Math.ceil((len * 3) / 4)` overcounted padded base64 strings).
 */
export function estimateBase64Bytes(base64: string): number {
  const trimmed = base64.trim();
  const len = trimmed.length;
  if (len === 0) return 0;
  let padding = 0;
  if (trimmed.endsWith("==")) padding = 2;
  else if (trimmed.endsWith("=")) padding = 1;
  return Math.max(0, Math.floor((len * 3) / 4) - padding);
}

/** Strips an optional `data:<mime>;base64,` prefix if returned by a reader. */
export function stripDataUrlPrefix(value: string): string {
  const comma = value.indexOf(",");
  if (value.startsWith("data:") && comma !== -1) {
    return value.slice(comma + 1);
  }
  return value;
}

export interface AttachmentLimits {
  readonly maxFileSize: number;
  readonly maxTotalSize: number;
  readonly maxFileCount: number;
}

export interface AttachmentLimitsInput {
  readonly sizeLimit?: number | null;
  readonly maxFileSize?: number;
  readonly maxTotalSize?: number;
  readonly maxFileCount?: number;
}

/**
 * Computes effective attachment limits.
 * Fixes Contract §8 defect: clamps provider `sizeLimit` to `MAX_TOTAL_SIZE` just like `MAX_FILE_SIZE`.
 * CHECK: Confirm whether a provider `sizeLimit` larger than 50 MiB should ever be permitted.
 */
export function resolveAttachmentLimits(input: AttachmentLimitsInput = {}): AttachmentLimits {
  const providerLimit =
    typeof input.sizeLimit === "number" && Number.isFinite(input.sizeLimit) && input.sizeLimit > 0
      ? input.sizeLimit
      : null;

  const maxFileSize =
    input.maxFileSize ?? Math.min(providerLimit ?? MAX_FILE_SIZE, MAX_FILE_SIZE);
  const maxTotalSize =
    input.maxTotalSize ?? Math.min(providerLimit ?? MAX_TOTAL_SIZE, MAX_TOTAL_SIZE);
  const maxFileCount = input.maxFileCount ?? MAX_FILE_COUNT;

  return { maxFileSize, maxTotalSize, maxFileCount };
}

export type AttachmentNotice =
  | { readonly kind: "stillLoading" }
  | { readonly kind: "tooMany"; readonly max: number }
  | { readonly kind: "exceedsFileSize"; readonly name: string }
  | { readonly kind: "totalTooLarge"; readonly maxMb: number }
  | { readonly kind: "readFailed"; readonly name: string }
  | { readonly kind: "encodeFailed"; readonly name: string };

// CHECK: Contract §4 includes browser drag-and-drop state (`isDragActive`, `dragDepthRef`).
// Omitted here because native Expo has no DOM `dataTransfer` drag-and-drop.
export interface AttachmentsState {
  readonly attachments: readonly ComposeAttachment[];
  readonly isReading: boolean;
  readonly version: number;
}

export type AttachmentsAction =
  | { readonly type: "reset" }
  | { readonly type: "clear" }
  | { readonly type: "startReading" }
  | { readonly type: "finishReading"; readonly added: readonly ComposeAttachment[] }
  | { readonly type: "remove"; readonly target: number | string };

export const INITIAL_ATTACHMENTS_STATE: AttachmentsState = {
  attachments: [],
  isReading: false,
  version: 0,
};

export function attachmentsReducer(
  state: AttachmentsState,
  action: AttachmentsAction,
): AttachmentsState {
  switch (action.type) {
    case "reset":
    case "clear":
      return {
        attachments: [],
        isReading: false,
        version: state.version + 1,
      };
    case "startReading":
      return { ...state, isReading: true };
    case "finishReading":
      if (action.added.length === 0) {
        return { ...state, isReading: false };
      }
      return {
        attachments: [...state.attachments, ...action.added],
        isReading: false,
        version: state.version + 1,
      };
    case "remove": {
      // CHECK: Contract §4 allows removing by index OR first matching `filename`.
      // Removing by index is unambiguous when duplicate filenames exist.
      const index =
        typeof action.target === "number"
          ? action.target
          : state.attachments.findIndex((item) => item.filename === action.target);
      if (index < 0 || index >= state.attachments.length) return state;
      const next = [
        ...state.attachments.slice(0, index),
        ...state.attachments.slice(index + 1),
      ];
      return {
        ...state,
        attachments: next,
        version: state.version + 1,
      };
    }
  }
}

export interface AttachmentsControllerPorts {
  readonly reader: AttachmentFileReader;
  readonly sanitizer: AttachmentSanitizer;
  readonly limits?: AttachmentLimitsInput;
  readonly onNotice?: (notice: AttachmentNotice) => void;
}

export interface AttachmentsController {
  get(): AttachmentsState;
  subscribe(listener: () => void): () => void;
  addFiles(files: readonly SelectedFile[]): Promise<readonly AttachmentNotice[]>;
  removeAttachment(target: number | string): void;
  clearAttachments(): void;
  /** Call when compose opens/closes to cancel in-flight reads and clear state. */
  reset(): void;
}

export function createAttachmentsController(
  ports: AttachmentsControllerPorts,
): AttachmentsController {
  const limits = resolveAttachmentLimits(ports.limits);
  const listeners = new Set<() => void>();
  let state: AttachmentsState = INITIAL_ATTACHMENTS_STATE;
  // Monotonic session token invalidates in-flight reads when compose resets/closes (fixes §8 defect).
  let sessionId = 0;

  const notify = () => {
    for (const listener of [...listeners]) listener();
  };

  const dispatch = (action: AttachmentsAction) => {
    const next = attachmentsReducer(state, action);
    if (next !== state) {
      state = next;
      notify();
    }
  };

  const emitNotice = (notice: AttachmentNotice, bucket: AttachmentNotice[]) => {
    bucket.push(notice);
    ports.onNotice?.(notice);
  };

  return {
    get: () => state,
    subscribe(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },

    async addFiles(files: readonly SelectedFile[]): Promise<readonly AttachmentNotice[]> {
      const notices: AttachmentNotice[] = [];
      if (files.length === 0) return notices;

      // Synchronous double-tap guard (Contract §4).
      if (state.isReading) {
        emitNotice({ kind: "stillLoading" }, notices);
        return notices;
      }

      if (state.attachments.length + files.length > limits.maxFileCount) {
        emitNotice({ kind: "tooMany", max: limits.maxFileCount }, notices);
        return notices;
      }

      let runningTotal = state.attachments.reduce(
        (sum, item) => sum + estimateBase64Bytes(item.data),
        0,
      );
      const accepted: SelectedFile[] = [];

      for (const file of files) {
        if (file.size > limits.maxFileSize) {
          emitNotice({ kind: "exceedsFileSize", name: file.name }, notices);
          continue;
        }
        if (runningTotal + file.size > limits.maxTotalSize) {
          emitNotice(
            { kind: "totalTooLarge", maxMb: Math.floor(limits.maxTotalSize / (1024 * 1024)) },
            notices,
          );
          continue;
        }
        runningTotal += file.size;
        accepted.push(file);
      }

      if (accepted.length === 0) return notices;

      const activeSession = sessionId;
      dispatch({ type: "startReading" });

      // Non-atomic read: valid files are kept even if one file fails (fixes Contract §8 defect).
      const results = await Promise.allSettled(
        accepted.map(async (file): Promise<ComposeAttachment> => {
          const raw = await ports.reader.readAsBase64(file.uri);
          const base64 = stripDataUrlPrefix(raw).trim();
          if (base64.length === 0 && file.size > 0) {
            throw Object.assign(new Error("Empty base64 payload"), { encodeError: true });
          }
          const safeName = ports.sanitizer.safeAttachmentName(file.name);
          return {
            filename: safeName,
            mime_type: file.mimeType && file.mimeType.trim().length > 0
              ? file.mimeType.trim()
              : getMimeType(file.name),
            data: base64,
          };
        }),
      );

      // Discard results if compose was reset/closed while reading (fixes Contract §8 defect).
      if (activeSession !== sessionId) return notices;

      const added: ComposeAttachment[] = [];
      for (let i = 0; i < results.length; i += 1) {
        const result = results[i]!;
        const file = accepted[i]!;
        if (result.status === "fulfilled") {
          added.push(result.value);
        } else {
          const isEncode =
            typeof result.reason === "object" &&
            result.reason !== null &&
            "encodeError" in result.reason &&
            (result.reason as { encodeError?: unknown }).encodeError === true;
          emitNotice(
            { kind: isEncode ? "encodeFailed" : "readFailed", name: file.name },
            notices,
          );
        }
      }

      // Append onto current state (preserving any concurrent `removeAttachment` calls).
      dispatch({ type: "finishReading", added });
      return notices;
    },

    removeAttachment(target) {
      dispatch({ type: "remove", target });
    },

    clearAttachments() {
      sessionId += 1;
      dispatch({ type: "clear" });
    },

    reset() {
      sessionId += 1;
      dispatch({ type: "reset" });
    },
  };
}
