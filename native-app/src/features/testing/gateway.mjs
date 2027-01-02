// A stand-in for the gateway of a computer, for checks of files, the dev preview and the browser on a
// simulator. It sits behind the test peer, so the app talks to it through the real encrypted tunnel:
//
//   bun gateway.mjs <folder with files> <port>
//   FERRYX_PEER_UPSTREAM=127.0.0.1:<port> ferryx-core-test-peer serve ...
//
// `curl 127.0.0.1:<port>/stage -d '{"screen":"FileViewer","params":{...}}'` opens a screen in an app
// built with EXPO_PUBLIC_FERRYX_STAGE. Every range that the app reads is logged.
import { statSync } from "node:fs";
import path from "node:path";

import { encodeFrame } from "../../../../ui/src/remote/browserProtocol";

const [folder, port] = process.argv.slice(2);
const TAB = { browserId: "headless-1", title: "Ferryx", url: "https://ferryx.dev/" };
const SECOND = { browserId: "headless-2", title: "Example Domain", url: "https://example.com/" };
const HANDOFF = { requestId: "r1", browserId: "headless-2", status: "pending", reason: "Please sign in to the test shop, then press Done.", title: SECOND.title };
const EPOCHS = { browserInstanceId: "i1", browserServiceEpoch: "1", desktopEpoch: "1" };
const COMMANDS = ["click", "scroll", "insertText", "keypress", "navigate", "back", "forward", "reload", "fill", "show"];
const TYPES = { ".png": ["image", "image/png"], ".jpg": ["image", "image/jpeg"], ".mp4": ["video", "video/mp4"], ".wav": ["audio", "audio/wav"], ".pdf": ["pdf", "application/pdf"] };

const ASSETS = { ".css": "text/css", ".js": "text/javascript" };

const log = (...words) => console.log(new Date().toISOString(), ...words);
const json = (body, status = 200) => Response.json(body, { status });
const refuse = (code, status) => json({ error: { code, message: code } }, status);
const streams = new Map();
let handoff = HANDOFF;
let tabs = [TAB, SECOND];
let orders = [];
let waiting = null;

function locate(name) {
  const file = path.resolve(folder, name);
  if (!file.startsWith(path.resolve(folder) + path.sep)) return null;
  const size = statSync(file, { throwIfNoEntry: false })?.size;
  return size === undefined ? null : { file, size, type: TYPES[path.extname(file).toLowerCase()] };
}

async function readFile({ path: document, line, assetRefs }) {
  // A linked file is named by the chain of references that leads from the document to it.
  const name = (assetRefs ?? []).reduce((from, reference) => path.posix.join(path.posix.dirname(from), reference), document);
  const found = locate(name);
  if (!found) return refuse("FILE_NOT_FOUND", 404);
  const data = Bun.file(found.file);
  const meta = { relPath: name, size: found.size, eof: true, offset: 0, version: "1" };
  if (assetRefs && !found.type) {
    const mediaType = ASSETS[path.extname(name)];
    return mediaType ? json({ ...meta, text: "", kind: "asset", mediaType, dataBase64: Buffer.from(await data.arrayBuffer()).toString("base64") }) : refuse("FILE_NOT_FOUND", 404);
  }
  if (!found.type) return json({ ...meta, text: await data.text(), language: path.extname(name).slice(1) || null, line: line ?? null });
  return json({ ...meta, text: "", kind: found.type[0], mediaType: found.type[1], dataBase64: Buffer.from(await data.arrayBuffer()).toString("base64") });
}

function openStream({ path: name }) {
  const found = locate(name);
  if (!found) return refuse("FILE_NOT_FOUND", 404);
  const streamToken = crypto.randomUUID().replaceAll("-", "");
  streams.set(streamToken, found);
  log("OPEN", name, found.size);
  return json({ streamToken, relPath: name, kind: found.type[0], mediaType: found.type[1], size: found.size, version: "1" });
}

function readRange(request, token) {
  const found = streams.get(token);
  if (!found) return refuse("FILE_NOT_FOUND", 404);
  if (request.method === "DELETE") {
    streams.delete(token);
    log("CLOSE", path.basename(found.file));
    return new Response(null, { status: 204 });
  }
  const wanted = /^bytes=(\d+)-(\d*)$/.exec(request.headers.get("range") ?? "");
  const from = wanted ? Number(wanted[1]) : 0;
  const to = Math.min(wanted?.[2] ? Number(wanted[2]) : found.size - 1, found.size - 1);
  log("RANGE", path.basename(found.file), `${from}-${to}/${found.size}`, "percent", Math.round((from / found.size) * 100));
  if (from >= found.size) return new Response(null, { status: 416, headers: { "Content-Range": `bytes */${found.size}` } });
  const headers = { "Content-Type": found.type[1], "Accept-Ranges": "bytes", "Content-Range": `bytes ${from}-${to}/${found.size}` };
  return new Response(request.method === "HEAD" ? null : Bun.file(found.file).slice(from, to + 1), { status: wanted ? 206 : 200, headers });
}

/**
 * The phone's browser view. The first tab has a caret that blinks, so that pictures come back that were
 * there before; the second is a still page, which a phone that comes back gets once more as it was.
 */
const browser = {
  open(ws) {
    ws.seq = 0;
    ws.sendText(JSON.stringify({ type: "browserHello", browserId: ws.data.id, ...EPOCHS, protocolVersion: 1, supportedCommands: COMMANDS }));
  },
  async frame(ws) {
    const caret = ws.data.id === TAB.browserId && Math.floor(ws.seq / 2) % 2 === 1;
    const imageBytes = new Uint8Array(await Bun.file(path.join(folder, caret ? "caret.jpg" : "page.jpg")).arrayBuffer());
    const size = { deviceWidth: 1280, deviceHeight: 800, imageWidth: 1280, imageHeight: 800, captureRect: { x: 0, y: 0, width: 1280, height: 800 } };
    ws.seq += 1;
    const metadata = { offsetTop: 0, pageScaleFactor: 1, ...size, scrollOffsetX: 0, scrollOffsetY: 0, timestamp: Date.now(), streamId: 1, ...EPOCHS, documentGeneration: "1", viewportRevision: "1", geometrySource: "wkSnapshot" };
    ws.sendBinary(encodeFrame({ format: "jpeg", seq: ws.seq, metadata, imageBytes }));
  },
  async message(ws, text) {
    const message = JSON.parse(text);
    const { type, requestId } = message;
    const reply = (body) => ws.sendText(JSON.stringify({ requestId, ...body }));
    if (type !== "browserHeartbeat" && type !== "browserFrameAck") log("BROWSER", type, message.command ?? "", JSON.stringify(message.params ?? {}));
    if (type === "browserFrameAck") {
      log("DRAWN", ws.data.id, message.seq);
      if (ws.data.id === TAB.browserId) setTimeout(() => ws.readyState === 1 && browser.frame(ws), 400);
    }
    if (type === "browserResume") return browser.frame(ws);
    if (type === "browserSubscribe") {
      const tab = tabs.find(({ browserId }) => browserId === ws.data.id) ?? TAB;
      reply({ type: "browserSubscribed", subscriptionId: "s1", streamId: 1, browserId: ws.data.id, ...EPOCHS, documentGeneration: "1", options: { format: "jpeg", quality: 70 } });
      ws.sendText(JSON.stringify({ type: "browserState", browserId: ws.data.id, url: tab.url, title: tab.title, documentGeneration: "1", viewportRevision: "1", loading: false, paused: false }));
      return browser.frame(ws);
    }
    if (type === "browserDriverClaim") return reply({ type: "browserDriverClaimed", leaseEpoch: "1", expiresAt: Date.now() + 15_000 });
    if (type === "browserDriverRelease") return reply({ type: "browserDriverReleased" });
    if (type === "browserHeartbeat") return reply({ type: "browserPong" });
    if (type === "browserCommand") {
      reply({ type: "browserResult" });
      return browser.frame(ws);
    }
  },
};

/**
 * The bytes of one TCP connection to a dev server. As the real gateway does, it connects first and
 * answers 502 when nothing listens there.
 */
async function openPreview(server, request, url) {
  const [hostname, to] = [url.searchParams.get("host"), Number(url.searchParams.get("port"))];
  const data = { kind: "preview", early: [], ws: null };
  const socket = {
    data: (_tcp, bytes) => void (data.ws ? data.ws.sendBinary(bytes) : data.early.push(Buffer.from(bytes))),
    close: () => data.ws?.close(),
    error: () => data.ws?.close(),
  };
  try {
    data.tcp = await Bun.connect({ hostname, port: to, socket });
  } catch {
    log("PREVIEW refused", hostname, to);
    return new Response(null, { status: 502 });
  }
  log("PREVIEW", hostname, to);
  return upgrade(server, request, data);
}
const preview = {
  open(ws) {
    ws.data.ws = ws;
    for (const bytes of ws.data.early) ws.sendBinary(bytes);
  },
  message: (ws, bytes) => void ws.data.tcp.write(bytes),
  close: (ws) => void ws.data.tcp.end(),
};
const events = { open() {}, message() {} };
const kinds = { browser, preview, events };

const upgrade = (server, request, data) => (server.upgrade(request, { data }) ? undefined : new Response(null, { status: 426 }));

const server = Bun.serve({
  hostname: "127.0.0.1",
  port: Number(port),
  idleTimeout: 60,
  websocket: {
    open: (ws) => kinds[ws.data.kind].open(ws),
    message: (ws, data) => kinds[ws.data.kind].message(ws, data),
    close: (ws) => kinds[ws.data.kind].close?.(ws),
  },
  async fetch(request, self) {
    const url = new URL(request.url);
    const route = `${request.method} ${url.pathname}`;
    const body = request.method === "POST" ? await request.json().catch(() => ({})) : {};
    switch (route) {
      case "GET /api/v1/capabilities":
        return json({ capabilities: ["browserHeadlessV1", "browserHandoffV1"] });
      case "POST /api/v1/workspace/worktree-file-read":
        return readFile(body);
      case "POST /api/v1/workspace/worktree-file-stream-open":
        return openStream(body);
      case "POST /api/v1/socket-ticket":
        return json({ ticket: crypto.randomUUID() });
      case "GET /api/v1/tunnel/tcp":
        return openPreview(self, request, url);
      case "GET /api/v1/events":
        return upgrade(self, request, { kind: "events" });
      case "GET /api/v1/browser/sessions":
        return json(tabs);
      case "POST /stage":
        if (body.tabs) tabs = body.tabs;
        if (body.screen) waiting ? waiting(body) : orders.push(body);
        return json({});
      case "GET /stage/next": {
        // One answer per order; an empty one ends a long wait.
        const order = orders.shift() ?? (await new Promise((resolve) => {
          waiting = resolve;
          setTimeout(resolve, 10_000, null);
        }));
        waiting = null;
        return json(order);
      }
      case "POST /stage/said":
        log("APP", JSON.stringify(body));
        return json({});
    }
    const [, token] = /^\/api\/v1\/workspace\/worktree-file-stream\/([\w-]+)$/.exec(url.pathname) ?? [];
    if (token) return readRange(request, token);
    const [, id, action] = /^\/api\/v1\/browser\/([\w-]+)(?:\/([\w-]+))?$/.exec(url.pathname) ?? [];
    if (id && !action) return upgrade(self, request, { kind: "browser", id });
    if (action === "handoff-status") return json(id === handoff.browserId ? handoff : { requestId: "", browserId: id, status: "idle" });
    if (action === "done-handoff") {
      log("HANDOFF", body.outcome);
      handoff = { ...handoff, status: body.outcome === "cancel" ? "cancelled" : "completed" };
      return json(handoff);
    }
    log("UNKNOWN", route);
    return refuse("NOT_FOUND", 404);
  },
});
log("READY", server.port);
