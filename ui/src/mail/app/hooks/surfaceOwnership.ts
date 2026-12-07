// Copyright 2026 Maho Browser. All rights reserved.

import { useCallback, useEffect, useState } from "react";

/**
 * One window can mount mail twice at once (full-screen tab plus a split pane),
 * and both mounts run the same sync hooks. Automatic work — foreground IMAP
 * sync, arrival sound, OS notification — must therefore be raised by one surface
 * only. Ownership is the oldest live claim, resolved at call time so a survivor
 * takes over when the owner unmounts. User-initiated actions skip this gate:
 * a manual sync click belongs to whichever surface the user is looking at.
 */
const claims: symbol[] = [];

export function useOwnsMailSurface(): () => boolean {
  const [claim] = useState(() => Symbol("mail-surface"));

  useEffect(() => {
    claims.push(claim);
    return () => {
      const index = claims.indexOf(claim);
      if (index !== -1) claims.splice(index, 1);
    };
  }, [claim]);

  return useCallback(() => claims[0] === claim, [claim]);
}

export function resetMailSurfaceOwnershipForTests(): void {
  claims.length = 0;
}
