import {describe, expect, it} from 'vitest';

import {signatureBodyText} from '../mail_signatures';

describe('signature payload (F9)', () => {
  it('derives the plain-text body the backend requires from sanitized HTML', () => {
    expect(signatureBodyText('<p>Jane Doe</p><p>ACME<br>Seoul</p>')).toBe('Jane Doe\nACME\nSeoul');
  });

  it('drops script content and handlers instead of copying them into the text body', () => {
    const text = signatureBodyText('<p onclick="x()">Hi</p><script>alert(1)</script>');
    expect(text).toBe('Hi');
  });
});
