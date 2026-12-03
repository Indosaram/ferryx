import {describe, expect, it} from 'vitest';

import appSource from '../app.tsx?raw';

describe('Mail settings routing', () => {
  it('asks the Ferryx shell to open the Mail settings pane instead of navigating away', () => {
    expect(appSource).toContain('"mail-accounts"');
    expect(appSource).toContain('new CustomEvent("ferryx:mail-open-settings", { detail: { pane } })');
    expect(appSource).not.toContain('chrome://maho-settings');
  });
});
