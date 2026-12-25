#!/usr/bin/env bun
// The run's public origin: the built web client from --ui-dist, everything else from the relay,
// which serves no client. The phone needs both on one origin.
//   bun web-front.mjs --port N --relay-port N --ui-dist DIR [--tls-cert PEM --tls-key PEM]
import { existsSync, statSync } from 'node:fs';
import { join } from 'node:path';
import { parseArgs } from 'node:util';

// Hop-by-hop and handshake headers belong to one connection; the rest is forwarded.
const OWN_HEADERS = new Set(['connection', 'upgrade', 'host', 'content-length', 'accept-encoding', 'transfer-encoding']);
const forwarded = (headers) => Object.fromEntries([...headers].filter(([name]) => !OWN_HEADERS.has(name) && !name.startsWith('sec-websocket-')));

export function serveFront({ port, relayPort, uiDist, tls }) {
  const relay = `127.0.0.1:${relayPort}`;
  const clientFile = (pathname) => {
    const file = join(uiDist, pathname === '/' ? 'index.html' : pathname);
    return existsSync(file) && statSync(file).isFile() ? file : null;
  };
  // The relay answers first, so a socket it refuses is refused here too.
  const upgrade = (request, server, target) => new Promise((resolve) => {
    const protocols = (request.headers.get('sec-websocket-protocol') ?? '').split(',').map((name) => name.trim()).filter(Boolean);
    const upstream = new WebSocket(`ws://${relay}${target}`, { headers: forwarded(request.headers), protocols });
    upstream.binaryType = 'arraybuffer';
    const data = { upstream, early: [], client: null };
    upstream.onmessage = ({ data: message }) => (data.client ? data.client.send(message) : data.early.push(message));
    upstream.onclose = ({ code, reason }) => {
      data.client?.close(code === 1000 || code >= 3000 ? code : 1011, reason);
      resolve(new Response('the relay refused the socket', { status: 502 }));
    };
    upstream.onopen = () => {
      const headers = upstream.protocol ? { 'sec-websocket-protocol': upstream.protocol } : {};
      if (!server.upgrade(request, { data, headers })) upstream.close();
      resolve(undefined);
    };
  });
  return Bun.serve({
    port, hostname: '0.0.0.0', idleTimeout: 0, ...(tls ? { tls } : {}),
    async fetch(request, server) {
      const url = new URL(request.url);
      const target = url.pathname + url.search;
      if (request.headers.get('upgrade')?.toLowerCase() === 'websocket') return upgrade(request, server, target);
      const file = request.method === 'GET' ? clientFile(url.pathname) : null;
      if (file) return new Response(Bun.file(file));
      const answer = await fetch(`http://${relay}${target}`, { method: request.method, headers: forwarded(request.headers), body: request.body, redirect: 'manual', decompress: false });
      return new Response(answer.body, { status: answer.status, headers: answer.headers });
    },
    websocket: {
      idleTimeout: 0, maxPayloadLength: 64 * 1024 * 1024,
      open(client) {
        client.data.client = client;
        for (const message of client.data.early.splice(0)) client.send(message);
        if (client.data.upstream.readyState !== WebSocket.OPEN) client.close(1011);
      },
      message(client, message) { client.data.upstream.send(message); },
      // The relay drops a control channel it hears nothing from, and an idle daemon only pings.
      ping(client, data) { client.data.upstream.ping(data); },
      close(client) { client.data.upstream.close(); },
    },
  });
}

if (import.meta.main) {
  const { values } = parseArgs({ options: { port: { type: 'string' }, 'relay-port': { type: 'string' }, 'ui-dist': { type: 'string' }, 'tls-cert': { type: 'string' }, 'tls-key': { type: 'string' } } });
  if (!existsSync(join(values['ui-dist'], 'index.html'))) throw new Error(`${values['ui-dist']} holds no index.html`);
  const tls = values['tls-cert'] ? { cert: Bun.file(values['tls-cert']), key: Bun.file(values['tls-key']) } : null;
  serveFront({ port: Number(values.port), relayPort: Number(values['relay-port']), uiDist: values['ui-dist'], tls });
  console.log('web-front listening');
}
