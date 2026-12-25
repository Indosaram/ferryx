// The computer behind the Remote Desktop screen: a small Windows-style desktop drawn on a canvas and
// sent to the app's viewer as the same frames a real host sends. It answers clicks and typing.
import type { Channel } from "@tauri-apps/api/core";
import { RD_FRAME_KIND_META, RD_FRAME_KIND_STATUS, RD_FRAME_KIND_VIDEO, RD_MOD_SHIFT, RD_VIDEO_HEADER_BYTES, type RdInputEvent } from "@ui/lib/remoteDesktop";
import { remoteHostStore, type HostEndpoint } from "@ui/state/remoteHostStore";
import { pricingPage } from "./script";

export const WINDOWS_PC = "windows-pc";
const host = (hostId: string, name: string, address: string, online: boolean, latencyMs?: number): HostEndpoint => ({
  hostId, machineId: hostId, name, displayName: name, address, transport: "relay", authStatus: "paired", online, grantScope: "machine", generation: "1",
  ...(online ? { latencyMs } : { lastSeenAt: Date.now() - 3 * 60 * 60 * 1000 }),
});
remoteHostStore.setHosts([
  host(WINDOWS_PC, "Windows PC", "relay.ferryx.dev", true, 18),
  host("build-server", "Build server", "relay.ferryx.dev", false),
]);

const W = 1280, H = 720;
const SESSION = "demo-rd";
const FONT = "'Segoe UI', system-ui, sans-serif";
type Box = readonly [x: number, y: number, w: number, h: number];
const inside = ([x, y, w, h]: Box, px: number, py: number) => px >= x && px <= x + w && py >= y && py <= y + h;
const BROWSER: Box = [150, 46, 760, 520], NOTES: Box = [760, 300, 400, 300];
const TASK_BROWSER: Box = [596, 674, 40, 40], TASK_NOTES: Box = [644, 674, 40, 40];
const MONTHLY: Box = [442, 218, 86, 34], YEARLY: Box = [532, 218, 86, 34];
const closeOf = ([x, y, w]: Box): Box => [x + w - 44, y, 44, 32];

let frames: Channel<Uint8Array> | null = null;
let frameId = 0, sending = false, dirty = false;
let pointer = { x: 0, y: 0 };
const open = { browser: true, notes: true };
let front: "browser" | "notes" = "notes";
let yearly = false;
let note = "Check on Windows:\n- pricing page\n- installer\n";

const send = (kind: number, body: Uint8Array) => {
  const bytes = new Uint8Array(body.byteLength + 1);
  bytes[0] = kind;
  bytes.set(body, 1);
  frames?.send(bytes);
};
const sendJson = (kind: number, value: unknown) => send(kind, new TextEncoder().encode(JSON.stringify(value)));

const canvas = document.createElement("canvas");
canvas.width = W;
canvas.height = H;

function drawWindow(c: CanvasRenderingContext2D, box: Box, title: string) {
  const [x, y, w, h] = box;
  c.save();
  c.shadowColor = "rgba(0,0,0,.45)"; c.shadowBlur = 28; c.shadowOffsetY = 10;
  c.fillStyle = "#fff"; c.beginPath(); c.roundRect(x, y, w, h, 8); c.fill();
  c.restore();
  c.fillStyle = "#eef1f6"; c.beginPath(); c.roundRect(x, y, w, 32, [8, 8, 0, 0]); c.fill();
  c.fillStyle = "#1c1917"; c.font = `13px ${FONT}`; c.textAlign = "left"; c.fillText(title, x + 14, y + 21);
  c.strokeStyle = "#444"; c.lineWidth = 1.2; c.beginPath();
  c.moveTo(x + w - 27, y + 11); c.lineTo(x + w - 17, y + 21); c.moveTo(x + w - 17, y + 11); c.lineTo(x + w - 27, y + 21); c.stroke();
}

function drawBrowser(c: CanvasRenderingContext2D) {
  const [x, y, w] = BROWSER;
  drawWindow(c, BROWSER, "Pricing - Browser");
  c.fillStyle = "#f7f8fa"; c.fillRect(x, y + 32, w, 36);
  c.fillStyle = "#fff"; c.beginPath(); c.roundRect(x + 14, y + 38, w - 28, 24, 12); c.fill();
  c.fillStyle = "#57534e"; c.font = `13px ${FONT}`; c.fillText("localhost:3000/pricing", x + 28, y + 55);
  c.textAlign = "center"; c.fillStyle = "#1c1917"; c.font = `700 32px ${FONT}`; c.fillText("Pick a plan", x + w / 2, y + 122);
  c.fillStyle = "#57534e"; c.font = `15px ${FONT}`; c.fillText("Change or cancel at any time.", x + w / 2, y + 150);
  const page = pricingPage.get();
  if (page.toggle) {
    c.fillStyle = "#f0efee"; c.beginPath(); c.roundRect(438, 214, 184, 42, 10); c.fill();
    c.fillStyle = "#fff"; c.beginPath(); c.roundRect(...(yearly ? YEARLY : MONTHLY), 7); c.fill();
    c.fillStyle = "#1c1917"; c.fillText("Monthly", 485, 240); c.fillText("Yearly", 575, 240);
  }
  const byYear = page.toggle && yearly;
  const plans = [["Starter", 0, "1 site"], ["Pro", page.pro, "10 sites"], ["Team", 25, "Unlimited sites"]] as const;
  plans.forEach(([name, monthly, line], i) => {
    const cx = x + 40 + i * 232, cy = y + 240;
    c.strokeStyle = name === "Pro" ? "#0f766e" : "#e7e5e4"; c.lineWidth = name === "Pro" ? 2 : 1;
    c.beginPath(); c.roundRect(cx, cy, 214, 214, 12); c.stroke();
    c.textAlign = "left"; c.fillStyle = "#1c1917"; c.font = `16px ${FONT}`; c.fillText(name, cx + 18, cy + 34);
    c.font = `700 34px ${FONT}`; c.fillText(`$${byYear ? Math.round(monthly * 9.6) : monthly}`, cx + 18, cy + 78);
    c.fillStyle = "#57534e"; c.font = `14px ${FONT}`; c.fillText(byYear ? "per year" : "per month", cx + 18, cy + 100); c.fillText(line, cx + 18, cy + 134);
    c.fillStyle = name === "Pro" ? "#0f766e" : "#f5f5f4"; c.beginPath(); c.roundRect(cx + 18, cy + 160, 178, 36, 8); c.fill();
    c.textAlign = "center"; c.fillStyle = name === "Pro" ? "#fff" : "#1c1917"; c.fillText(`Choose ${name}`, cx + 107, cy + 183);
  });
}

function drawNotes(c: CanvasRenderingContext2D) {
  const [x, y] = NOTES;
  drawWindow(c, NOTES, "notes.txt - Notepad");
  c.fillStyle = "#1c1917"; c.font = "16px Consolas, ui-monospace, monospace"; c.textAlign = "left";
  const lines = note.split("\n").flatMap((line) => line.match(/.{1,40}/g) ?? [""]).slice(-10);
  lines.forEach((line, i) => c.fillText(i === lines.length - 1 && front === "notes" ? `${line}|` : line, x + 16, y + 62 + i * 23));
}

function draw() {
  const c = canvas.getContext("2d");
  if (!c) return;
  const sky = c.createLinearGradient(0, 0, W, H);
  sky.addColorStop(0, "#0b2a5b"); sky.addColorStop(0.55, "#2f6fd0"); sky.addColorStop(1, "#8fc1f5");
  c.fillStyle = sky; c.fillRect(0, 0, W, H);
  const windows = { browser: () => open.browser && drawBrowser(c), notes: () => open.notes && drawNotes(c) };
  windows[front === "browser" ? "notes" : "browser"]();
  windows[front]();
  c.fillStyle = "rgba(236,241,249,.94)"; c.fillRect(0, 668, W, 52);
  c.fillStyle = "#1f6fd6";
  for (const [dx, dy] of [[0, 0], [13, 0], [0, 13], [13, 13]]) c.fillRect(556 + dx, 682 + dy, 11, 11);
  for (const [box, on, letter, color] of [[TASK_BROWSER, open.browser, "B", "#0f766e"], [TASK_NOTES, open.notes, "N", "#5b6bd6"]] as const) {
    c.fillStyle = color; c.beginPath(); c.roundRect(box[0] + 6, box[1] + 5, 28, 28, 6); c.fill();
    c.fillStyle = "#fff"; c.font = `700 16px ${FONT}`; c.textAlign = "center"; c.fillText(letter, box[0] + 20, box[1] + 25);
    if (on) { c.fillStyle = "#1f6fd6"; c.fillRect(box[0] + 12, box[1] + 37, 16, 3); }
  }
  c.fillStyle = "#1c1917"; c.font = `13px ${FONT}`; c.textAlign = "right";
  c.fillText(new Date().toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" }), W - 18, 699);
}

/** One frame in flight at a time; a change while one is encoding sends another after it. */
function present() {
  if (!frames) return;
  if (sending) { dirty = true; return; }
  sending = true;
  dirty = false;
  draw();
  canvas.toBlob(async (blob) => {
    if (blob) {
      const jpeg = new Uint8Array(await blob.arrayBuffer());
      const body = new Uint8Array(RD_VIDEO_HEADER_BYTES - 1 + jpeg.byteLength);
      const view = new DataView(body.buffer);
      view.setUint32(0, W, true); view.setUint32(4, H, true); view.setBigUint64(8, BigInt(++frameId), true);
      body.set(jpeg, RD_VIDEO_HEADER_BYTES - 1);
      send(RD_FRAME_KIND_VIDEO, body);
    }
    sending = false;
    if (dirty) present();
  }, "image/jpeg", 0.92);
}

function click(x: number, y: number) {
  const toggle = (name: "browser" | "notes") => {
    if (open[name] && front === name) open[name] = false;
    else { open[name] = true; front = name; }
  };
  if (inside(TASK_BROWSER, x, y)) return toggle("browser");
  if (inside(TASK_NOTES, x, y)) return toggle("notes");
  const boxes = { browser: BROWSER, notes: NOTES };
  const hit = ([front, front === "browser" ? "notes" : "browser"] as const).find((name) => open[name] && inside(boxes[name], x, y));
  if (!hit) return;
  if (inside(closeOf(boxes[hit]), x, y)) { open[hit] = false; return; }
  front = hit;
  if (hit === "browser" && pricingPage.get().toggle) {
    if (inside(MONTHLY, x, y)) yearly = false;
    if (inside(YEARLY, x, y)) yearly = true;
  }
}

const KEY_TEXT: Record<string, readonly [string, string]> = {
  Space: [" ", " "], Enter: ["\n", "\n"], Minus: ["-", "_"], Equal: ["=", "+"], Comma: [",", "<"], Period: [".", ">"], Slash: ["/", "?"], Semicolon: [";", ":"], Quote: ["'", '"'],
};
const SHIFTED_DIGITS = ")!@#$%^&*(";
function key(code: string, down: boolean, shift: boolean) {
  if (!down || front !== "notes" || !open.notes) return;
  if (code === "Backspace") { note = note.slice(0, -1); return; }
  const letter = /^Key([A-Z])$/.exec(code)?.[1];
  const digit = /^Digit(\d)$/.exec(code)?.[1];
  note += letter ? (shift ? letter : letter.toLowerCase()) : digit ? (shift ? SHIFTED_DIGITS[Number(digit)] : digit) : (KEY_TEXT[code]?.[shift ? 1 : 0] ?? "");
}

pricingPage.subscribe(present);

export const remoteComputer = {
  connect(channel: Channel<Uint8Array>) {
    frames = channel;
    setTimeout(() => {
      sendJson(RD_FRAME_KIND_META, {
        route: "relay", hostName: "Windows PC", hostOs: "windows", displays: [{ index: 0, name: "Display 1", width: W, height: H, primary: true }], activeDisplay: 0,
        supportsStreamOptions: true, width: W, height: H, codec: "H.264", targetFps: 60, scalePermille: 1000, jpegQuality: 85, maxPresentFps: 60, fps: 60, rttMs: 18,
        packetLossRatio: 0, clipboardAllowed: true, audioAvailable: false, audioMuted: true, displayModes: [], displayModeError: null,
      });
      sendJson(RD_FRAME_KIND_STATUS, { state: "connected" });
      present();
    }, 700);
    return { rdSessionId: SESSION };
  },
  disconnect() { frames = null; },
  refresh: present,
  input(events: readonly RdInputEvent[]) {
    for (const event of events) {
      if (event.kind === "mouseMove") pointer = { x: event.x * W, y: event.y * H };
      else if (event.kind === "mouseButton" && event.button === 0 && event.down) click(pointer.x, pointer.y);
      else if (event.kind === "key") key(event.code, event.down, Boolean((event.modifiers ?? 0) & RD_MOD_SHIFT));
      else if (event.kind === "unicodeText" && front === "notes" && open.notes) note += event.text;
      else continue;
      if (event.kind !== "mouseMove") present();
    }
  },
};
