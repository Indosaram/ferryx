import { invoke } from "@tauri-apps/api/core";

import type { RemotePreviewOrigin } from "./filePreviewTypes";
import { fromBase64, type ReadAsset } from "./previewAssets";

/**
 * Assets of the desktop preview behind `parentHandle`; for local files the backend parses the
 * retained handle, and for remote files it fetches relative assets over SSH or the paired host.
 */
export function desktopAssetReader(parentHandle: string, remote?: RemotePreviewOrigin): ReadAsset {
  return async (chain) => {
    const asset = remote
      ? await invoke<{ mediaType: string; dataBase64: string }>("cmd_remote_file_preview_open_asset", {
          parentHandle,
          workspaceId: remote.workspaceId,
          documentPath: remote.path,
          cwd: remote.cwd ?? null,
          sessionId: remote.sessionId ?? null,
          chain,
        })
      : await invoke<{ mediaType: string; dataBase64: string }>("cmd_file_preview_open_asset", {
          parentHandle,
          chain,
        });
    return { mediaType: asset.mediaType, bytes: fromBase64(asset.dataBase64) };
  };
}
