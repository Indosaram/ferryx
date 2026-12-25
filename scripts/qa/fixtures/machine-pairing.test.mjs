import { afterAll, beforeAll, expect, test } from 'bun:test';
import { confirmLink } from './machine-pairing.mjs';

let site;
beforeAll(() => {
  site = Bun.serve({
    port: 0, hostname: '127.0.0.1',
    async fetch(request) {
      if (request.method !== 'POST') return new Response('only the confirmation page', { status: 405 });
      const url = new URL(request.url);
      return Response.json({ target: url.pathname + url.search, type: request.headers.get('content-type'), form: Object.fromEntries(new URLSearchParams(await request.text())) });
    },
  });
});
afterAll(() => site?.stop(true));

test('a mailed link is approved by submitting its code as the confirmation form does', async () => {
  const approved = await confirmLink(`http://127.0.0.1:${site.port}/device/approve?code=AB-1&token=x%2By`);
  expect(approved.status).toBe(200);
  expect(await approved.json()).toEqual({ target: '/device/approve', type: 'application/x-www-form-urlencoded', form: { code: 'AB-1', token: 'x+y' } });
});
