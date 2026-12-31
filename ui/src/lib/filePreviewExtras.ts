import { invoke, isTauri } from "@tauri-apps/api/core";

import type { RemotePreviewOrigin } from "./filePreviewTypes";

export type FilePreviewSliceMode = "head" | "tail" | "offset";

export type FilePreviewSliceResponse = {
  readonly displayName: string;
  readonly resolvedPath: string;
  readonly text: string;
  readonly byteOffset: number;
  readonly byteLength: number;
  readonly totalBytes: number;
  readonly hasMoreBefore: boolean;
  readonly hasMoreAfter: boolean;
  readonly lineCount: number;
  readonly modifiedMs: number | null;
};

export type ArchiveEntry = {
  readonly path: string;
  readonly size: number;
  readonly compressedSize: number | null;
  readonly isDir: boolean;
};

export type ArchiveEntryPreview = {
  readonly path: string;
  readonly text: string;
  readonly byteLength: number;
  readonly truncated: boolean;
};

export type OfficeSheet = {
  readonly name: string;
  readonly rows: readonly (readonly string[])[];
  readonly truncated: boolean;
};

export type OfficeDocBlock =
  | { readonly kind: "heading"; readonly level: number; readonly text: string }
  | { readonly kind: "paragraph"; readonly text: string }
  | { readonly kind: "listItem"; readonly text: string }
  | { readonly kind: "table"; readonly rows: readonly (readonly string[])[] };

export type OfficeSlide = {
  readonly index: number;
  readonly title: string | null;
  readonly paragraphs: readonly string[];
};

export type FilePreviewStructuredPayload =
  | {
      readonly kind: "archive";
      readonly displayName: string;
      readonly resolvedPath: string;
      readonly byteLength: number;
      readonly format: string;
      readonly entries: readonly ArchiveEntry[];
      readonly totalEntries: number;
      readonly truncated: boolean;
      readonly entryPreview: ArchiveEntryPreview | null;
    }
  | {
      readonly kind: "spreadsheet";
      readonly displayName: string;
      readonly resolvedPath: string;
      readonly byteLength: number;
      readonly sheets: readonly OfficeSheet[];
    }
  | {
      readonly kind: "document";
      readonly displayName: string;
      readonly resolvedPath: string;
      readonly byteLength: number;
      readonly blocks: readonly OfficeDocBlock[];
      readonly truncated: boolean;
    }
  | {
      readonly kind: "presentation";
      readonly displayName: string;
      readonly resolvedPath: string;
      readonly byteLength: number;
      readonly slides: readonly OfficeSlide[];
      readonly truncated: boolean;
    };

const STRUCTURED_SUFFIXES = [".tar.gz", ".tgz", ".zip", ".tar", ".gz", ".xlsx", ".docx", ".pptx"] as const;

export function isStructuredPreviewPath(path: string | null | undefined): boolean {
  if (!path) return false;
  const lower = path.trim().toLowerCase();
  return STRUCTURED_SUFFIXES.some((suffix) => lower.endsWith(suffix));
}

export function formatPreviewBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes < 0) return "0 B";
  if (bytes < 1024) return `${Math.round(bytes)} B`;
  const units = ["KB", "MB", "GB", "TB"];
  let value = bytes / 1024;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return `${value >= 10 ? Math.round(value) : value.toFixed(1)} ${units[unit]}`;
}

export async function readFilePreviewSlice(args: {
  path: string;
  backendSessionId?: string | null;
  workspaceId?: string | null;
  remote?: RemotePreviewOrigin;
  mode: FilePreviewSliceMode;
  offset?: number | null;
  maxBytes?: number;
}): Promise<FilePreviewSliceResponse> {
  if (args.remote) {
    return invoke<FilePreviewSliceResponse>("cmd_remote_file_preview_read_slice", {
      workspaceId: args.remote.workspaceId,
      path: args.remote.path,
      cwd: args.remote.cwd ?? null,
      sessionId: args.remote.sessionId ?? null,
      mode: args.mode,
      offset: args.offset ?? null,
      maxBytes: args.maxBytes ?? null,
    });
  }
  return invoke<FilePreviewSliceResponse>("cmd_file_preview_read_slice", {
    path: args.path,
    backendSessionId: args.backendSessionId ?? null,
    workspaceId: args.workspaceId ?? null,
    mode: args.mode,
    offset: args.offset ?? null,
    maxBytes: args.maxBytes ?? null,
  });
}

export async function inspectFilePreviewStructured(args: {
  path: string;
  backendSessionId?: string | null;
  workspaceId?: string | null;
  remote?: RemotePreviewOrigin;
  entryPath?: string | null;
}): Promise<FilePreviewStructuredPayload> {
  if (args.remote) {
    return invoke<FilePreviewStructuredPayload>("cmd_remote_file_preview_inspect", {
      workspaceId: args.remote.workspaceId,
      path: args.remote.path,
      cwd: args.remote.cwd ?? null,
      sessionId: args.remote.sessionId ?? null,
      entryPath: args.entryPath ?? null,
    });
  }
  return invoke<FilePreviewStructuredPayload>("cmd_file_preview_inspect", {
    path: args.path,
    backendSessionId: args.backendSessionId ?? null,
    workspaceId: args.workspaceId ?? null,
    entryPath: args.entryPath ?? null,
  });
}

export async function pickSaveAsPath(defaultFileName: string): Promise<string | null> {
  if (!isTauri()) return null;
  const dialog = await import("@tauri-apps/plugin-dialog");
  const chosen = await dialog.save({ defaultPath: defaultFileName });
  return typeof chosen === "string" && chosen.trim().length > 0 ? chosen : null;
}

/** Rasterizes an HTMLImageElement or HTMLVideoElement into PNG base64 (without data URL prefix). */
export function rasterizeElementToPngBase64(
  source: HTMLImageElement | HTMLVideoElement,
  rotationDeg = 0,
): string | null {
  const width =
    source instanceof HTMLVideoElement ? source.videoWidth : source.naturalWidth;
  const height =
    source instanceof HTMLVideoElement ? source.videoHeight : source.naturalHeight;
  if (!width || !height) return null;
  const normalizedRot = ((rotationDeg % 360) + 360) % 360;
  const swap = normalizedRot === 90 || normalizedRot === 270;
  const canvas = document.createElement("canvas");
  canvas.width = swap ? height : width;
  canvas.height = swap ? width : height;
  const ctx = canvas.getContext("2d");
  if (!ctx) return null;
  ctx.save();
  ctx.translate(canvas.width / 2, canvas.height / 2);
  if (normalizedRot !== 0) {
    ctx.rotate((normalizedRot * Math.PI) / 180);
  }
  ctx.drawImage(source, -width / 2, -height / 2, width, height);
  ctx.restore();
  const dataUrl = canvas.toDataURL("image/png");
  const comma = dataUrl.indexOf(",");
  return comma >= 0 ? dataUrl.slice(comma + 1) : null;
}

export async function copyPreviewImageToClipboard(options: {
  handle?: string | null;
  pngBase64?: string | null;
}): Promise<boolean> {
  if (isTauri()) {
    await invoke<void>("cmd_file_preview_copy_image", {
      handle: options.pngBase64 ? null : (options.handle ?? null),
      pngBase64: options.pngBase64 ?? null,
    });
    return true;
  }
  if (!options.pngBase64 || typeof navigator === "undefined" || !navigator.clipboard?.write || typeof ClipboardItem === "undefined") {
    return false;
  }
  const binary = atob(options.pngBase64);
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i += 1) bytes[i] = binary.charCodeAt(i);
  const blob = new Blob([bytes], { type: "image/png" });
  await navigator.clipboard.write([new ClipboardItem({ "image/png": blob })]);
  return true;
}
