import { invoke } from "@tauri-apps/api/core";

import { fromBase64, type ReadAsset } from "./previewAssets";

/** Assets of the desktop preview behind `parentHandle`; the backend parses that document. */
export function desktopAssetReader(parentHandle: string): ReadAsset {
  return async (chain) => {
    const asset = await invoke<{ mediaType: string; dataBase64: string }>("cmd_file_preview_open_asset", {
      parentHandle,
      chain,
    });
    return { mediaType: asset.mediaType, bytes: fromBase64(asset.dataBase64) };
  };
}
