import QRCode from "qrcode";
import { afterEach, describe, expect, it, vi } from "vitest";

import {
  buildPairingQrPayload,
  measurePairingQrVersion,
  PAIRING_QR_DROP_ORDER,
  PAIRING_QR_MAX_VERSION,
  parsePairingQrFragment,
  type PairingQrInput,
  type PairingRouteHint,
} from "./pairingQrPayload";

// A syntactically valid 32-byte key in base64 (with padding and '+' / '/') - not a real key.
const ATTACH_KEY_BASE64 = "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789+/AbCdE=";
const ATTACH_KEY_URL = "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_AbCdE";
const TOKEN = "TESTTOKEN0";

const BASE: PairingQrInput = {
  pageUrl: "https://relay.example.com/pair?relay=1",
  relayUrl: "wss://relay.example.com/",
  attachPublicKey: ATTACH_KEY_BASE64,
  pairingToken: TOKEN,
};

const TAILNET: PairingRouteHint = { kind: "tailnet", origin: "http://100.101.102.103:43821" };
const MDNS: PairingRouteHint = { kind: "mdns", origin: "http://maho-mac.local:43821" };
const LAN_A: PairingRouteHint = { kind: "lan", origin: "http://192.168.1.20:43821" };
const LAN_B: PairingRouteHint = { kind: "lan", origin: "http://10.0.0.5:43821" };

/** Replaces the encoder's version pick with "fits while the URL is at most `limit` chars". */
function fakeEncoderLimit(limit: number) {
  return vi.spyOn(QRCode, "create").mockImplementation((text) => ({
    version: String(text).length <= limit ? PAIRING_QR_MAX_VERSION : PAIRING_QR_MAX_VERSION + 1,
  }) as unknown as ReturnType<typeof QRCode.create>);
}

function urlLength(hints: PairingRouteHint[]): number {
  const result = buildPairingQrPayload({ ...BASE, hints });
  if (!result.ok) throw new Error(`unexpected ${result.code}`);
  return result.url.length;
}

afterEach(() => {
  vi.restoreAllMocks();
});

describe("buildPairingQrPayload with the real encoder", () => {
  it("keeps every field in the fragment and fits version 12 at level M", () => {
    const result = buildPairingQrPayload({ ...BASE, hints: [TAILNET, MDNS, LAN_A, LAN_B] });
    expect(result.ok).toBe(true);
    if (!result.ok) return;
    const url = new URL(result.url);
    expect(url.search).toBe("?relay=1");
    expect(url.hash.startsWith("#v=2&")).toBe(true);
    expect(result.url).not.toContain(`?t=`);
    expect(result.version).toBeLessThanOrEqual(PAIRING_QR_MAX_VERSION);
    expect(QRCode.create(result.url, { errorCorrectionLevel: "M" }).version).toBe(result.version);
    expect(result.hints).toEqual({ tailnet: TAILNET.origin, mdns: MDNS.origin, lan: [LAN_A.origin, LAN_B.origin] });
    expect(result.omittedHintCount).toBe(0);
  });

  it("refuses an oversized mandatory core instead of raising the version or dropping k", () => {
    const relayUrl = `https://relay.example.com/${"x".repeat(600)}`;
    const result = buildPairingQrPayload({ ...BASE, relayUrl, hints: [TAILNET, LAN_A] });
    expect(result.ok).toBe(false);
    if (result.ok || result.code !== "QR_PAYLOAD_TOO_LARGE") throw new Error("expected QR_PAYLOAD_TOO_LARGE");
    expect(result.version).toBeGreaterThan(PAIRING_QR_MAX_VERSION);
  });

  it("measures the encoder's own version pick", () => {
    expect(measurePairingQrVersion("https://relay.example.com/pair")).toBeLessThanOrEqual(PAIRING_QR_MAX_VERSION);
    expect(measurePairingQrVersion("x".repeat(4000))).toBeGreaterThan(40);
  });
});

describe("buildPairingQrPayload drop order", () => {
  it("drops the second LAN, the first LAN, then mDNS before the tailnet", () => {
    const fits = urlLength([TAILNET]);
    fakeEncoderLimit(fits);
    const result = buildPairingQrPayload({ ...BASE, hints: [TAILNET, MDNS, LAN_A, LAN_B] });
    expect(result).toMatchObject({
      ok: true,
      hints: { tailnet: TAILNET.origin, lan: [] },
      droppedSteps: ["secondLan", "firstLan", "mdns"],
      omittedHintCount: 3,
    });
  });

  it("drops duplicates, then stale routes, before any fresh LAN hint", () => {
    const fits = urlLength([TAILNET, LAN_A]);
    fakeEncoderLimit(fits);
    const stale: PairingRouteHint = { ...MDNS, observedAtMs: 0 };
    const result = buildPairingQrPayload({
      ...BASE,
      hints: [TAILNET, stale, LAN_A, LAN_A],
      nowMs: 60 * 60_000,
    });
    expect(result).toMatchObject({
      ok: true,
      hints: { tailnet: TAILNET.origin, lan: [LAN_A.origin] },
      droppedSteps: ["duplicates", "stale"],
    });
  });

  it("drops the tailnet last and never drops r, k or t", () => {
    const coreOnly = urlLength([]);
    fakeEncoderLimit(coreOnly);
    const result = buildPairingQrPayload({ ...BASE, hints: [TAILNET, MDNS, LAN_A, LAN_B] });
    expect(result.ok).toBe(true);
    if (!result.ok) return;
    expect(result.droppedSteps).toEqual(["secondLan", "firstLan", "mdns", "tailnet"]);
    const parsed = parsePairingQrFragment(new URL(result.url).hash);
    expect(parsed).toMatchObject({
      ok: true,
      payload: { relayUrl: "wss://relay.example.com", attachPublicKey: ATTACH_KEY_URL, pairingToken: TOKEN, lanOrigins: [] },
    });
  });

  it("returns QR_PAYLOAD_TOO_LARGE after every optional step when the core alone is too large", () => {
    fakeEncoderLimit(urlLength([]) - 1);
    const result = buildPairingQrPayload({ ...BASE, hints: [TAILNET, LAN_A] });
    expect(result).toEqual({ ok: false, code: "QR_PAYLOAD_TOO_LARGE", version: PAIRING_QR_MAX_VERSION + 1 });
  });

  it("lists the steps in the documented order", () => {
    expect(PAIRING_QR_DROP_ORDER).toEqual(["duplicates", "stale", "secondLan", "firstLan", "mdns", "tailnet"]);
  });
});

describe("buildPairingQrPayload input validation", () => {
  it.each([
    [{ pageUrl: "https://relay.example.com/pair?t=leak" }, "pageUrl"],
    [{ pageUrl: "ftp://relay.example.com/pair" }, "pageUrl"],
    [{ relayUrl: "https://user:pw@relay.example.com" }, "relayUrl"],
    [{ relayUrl: "https://relay.example.com/?x=1" }, "relayUrl"],
    [{ attachPublicKey: "short" }, "attachPublicKey"],
    [{ pairingToken: "  " }, "pairingToken"],
  ])("refuses %o", (patch, field) => {
    expect(buildPairingQrPayload({ ...BASE, ...patch })).toEqual({ ok: false, code: "INVALID_PAIRING_INPUT", field });
  });

  it("omits unsafe or misfiled hints without encoding them", () => {
    const result = buildPairingQrPayload({
      ...BASE,
      hints: [
        { kind: "lan", origin: "https://evil.example" },
        { kind: "lan", origin: "http://0.0.0.0:43821" },
        { kind: "lan", origin: "http://127.0.0.1:43821" },
        { kind: "lan", origin: TAILNET.origin },
        { kind: "tailnet", origin: LAN_A.origin },
        { kind: "mdns", origin: "http://evil.example.local.attacker.com" },
        LAN_A,
      ],
    });
    expect(result).toMatchObject({ ok: true, hints: { lan: [LAN_A.origin] }, omittedHintCount: 6 });
    if (result.ok) expect(result.url).not.toContain("evil");
  });
});

describe("parsePairingQrFragment", () => {
  const valid = `#v=2&r=wss://relay.example.com&k=${ATTACH_KEY_URL}&t=${TOKEN}`;

  it("parses the mandatory core and validated hints", () => {
    const parsed = parsePairingQrFragment(`${valid}&ts=${TAILNET.origin}&m=${MDNS.origin}&l=${LAN_A.origin}&l=${LAN_B.origin}`);
    expect(parsed).toEqual({
      ok: true,
      payload: {
        relayUrl: "wss://relay.example.com",
        attachPublicKey: ATTACH_KEY_URL,
        pairingToken: TOKEN,
        tailnetOrigin: TAILNET.origin,
        mdnsOrigin: MDNS.origin,
        lanOrigins: [LAN_A.origin, LAN_B.origin],
        rejectedHintCount: 0,
      },
    });
  });

  it.each([
    ["", "empty"],
    [`${valid}?x=1`, "query-string"],
    [valid.replace("v=2", "v=1"), "version"],
    [valid.replace(`&t=${TOKEN}`, ""), "token"],
    [valid.replace(`&k=${ATTACH_KEY_URL}`, ""), "attach-key"],
    [valid.replace("wss://relay.example.com", "javascript:alert(1)"), "relay"],
    [`${valid}&t=OTHER`, "duplicate-t"],
  ])("refuses %s", (hash, reason) => {
    expect(parsePairingQrFragment(hash)).toEqual({ ok: false, code: "INVALID_PAIRING_FRAGMENT", reason });
  });

  it("drops unsafe route origins and counts them", () => {
    const parsed = parsePairingQrFragment(
      `${valid}&ts=https://evil.example&m=http://evil.example&l=http://8.8.8.8:1&l=${LAN_A.origin}&l=${LAN_B.origin}&l=http://10.9.9.9:1`,
    );
    expect(parsed).toMatchObject({
      ok: true,
      payload: { lanOrigins: [LAN_A.origin, LAN_B.origin], rejectedHintCount: 4 },
    });
    if (parsed.ok) {
      expect(parsed.payload.tailnetOrigin).toBeUndefined();
      expect(parsed.payload.mdnsOrigin).toBeUndefined();
    }
  });
});
