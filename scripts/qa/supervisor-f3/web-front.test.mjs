import { afterAll, beforeAll, expect, test } from 'bun:test';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { serveFront } from './web-front.mjs';

let uiDist; let relay; let front;
const pinged = Promise.withResolvers();
beforeAll(() => {
  uiDist = mkdtempSync(join(tmpdir(), 'web-front-'));
  writeFileSync(join(uiDist, 'index.html'), 'the client');
  relay = Bun.serve({
    port: 0, hostname: '127.0.0.1',
    async fetch(request, server) {
      if (request.headers.get('upgrade')) {
        if (request.headers.get('authorization') !== 'Bearer t') return new Response('no', { status: 401 });
        return server.upgrade(request) ? undefined : new Response('no', { status: 400 });
      }
      const url = new URL(request.url);
      return Response.json({ path: url.pathname + url.search, auth: request.headers.get('authorization'), body: await request.text() }, { status: 404 });
    },
    websocket: { open(socket) { socket.send('hello'); }, message(socket, message) { socket.send(message); }, ping(_socket, data) { pinged.resolve(String(data)); } },
  });
  front = serveFront({ port: 0, relayPort: relay.port, uiDist, tls: null });
});
afterAll(() => { front?.stop(true); relay?.stop(true); rmSync(uiDist, { recursive: true, force: true }); });

test('the client comes from the build and every other request from the relay', async () => {
  const origin = `http://127.0.0.1:${front.port}`;
  expect(await (await fetch(origin)).text()).toBe('the client');
  const answer = await fetch(`${origin}/login?code=1`, { method: 'POST', headers: { authorization: 'Bearer t' }, body: 'b' });
  expect(answer.status).toBe(404);
  expect(await answer.json()).toEqual({ path: '/login?code=1', auth: 'Bearer t', body: 'b' });
});

test('sockets reach the relay with their credentials, first message and bytes included', async () => {
  const messages = [];
  const socket = new WebSocket(`ws://127.0.0.1:${front.port}/socket`, { headers: { authorization: 'Bearer t' } });
  socket.binaryType = 'arraybuffer';
  await new Promise((resolve, reject) => {
    socket.onerror = () => reject(new Error('the socket failed'));
    socket.onmessage = ({ data }) => {
      messages.push(typeof data === 'string' ? data : [...new Uint8Array(data)]);
      if (messages.length === 1) socket.send(new Uint8Array([0, 255])); else resolve();
    };
  });
  socket.close();
  expect(messages).toEqual(['hello', [0, 255]]);
});

test('a ping reaches the relay', async () => {
  const socket = new WebSocket(`ws://127.0.0.1:${front.port}/socket`, { headers: { authorization: 'Bearer t' } });
  socket.onopen = () => socket.ping('alive');
  expect(await pinged.promise).toBe('alive');
  socket.close();
});

test('a socket the relay refuses does not open', async () => {
  const socket = new WebSocket(`ws://127.0.0.1:${front.port}/socket`);
  const outcome = await new Promise((resolve) => { socket.onopen = () => resolve('open'); socket.onclose = () => resolve('closed'); });
  expect(outcome).toBe('closed');
});
