// Copyright 2026 Maho Browser. All rights reserved.

import { openExternal } from "@/lib/externalLinks";

/**
 * Opens a link from mail outside the app through Ferryx's shared policy (`lib/externalLinks`):
 * only absolute https: and mailto: URLs are opened; anything else (http:, javascript:, file:,
 * custom schemes) is refused.
 */
export function openExternalUrl(url: string): void {
  void openExternal(url).catch((error: unknown) => {
    console.warn("[mail] failed to open external link", error instanceof Error ? error.message : String(error));
  });
}
