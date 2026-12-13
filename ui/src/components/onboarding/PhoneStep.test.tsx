import { cleanup, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { RemoteGatewayStatus } from "../../lib/tauri";
import { buildPairingQrPayload, PAIRING_QR_MAX_VERSION } from "../../lib/pairingQrPayload";
import { PhoneStep, phonePairingInvite, remoteAccessUrl } from "./PhoneStep";

const remoteCalls = vi.hoisted(() => ({
  getRemoteStatus: vi.fn(),
  listRemoteDevices: vi.fn(),
  enableRemoteGateway: vi.fn(),
}));

vi.mock("../../lib/tauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../lib/tauri")>()),
  ...remoteCalls,
}));

// A syntactically valid 32-byte base64url key - not a real machine key.
const ATTACH_KEY = "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_AbCdE";
const TOKEN = "TESTTOKEN0";

const relay = (relayUrl: string): RemoteGatewayStatus => ({
  enabled: true,
  mode: "relay",
  port: 43821,
  boundAddress: null,
  localIp: null,
  relayUrl,
});

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

describe("remoteAccessUrl", () => {
  it("turns a wss:// relay into the https pairing page a phone can open", () => {
    expect(remoteAccessUrl(relay("wss://relay.example.com/"))).toBe("https://relay.example.com/pair?relay=1");
  });

  it("turns a ws:// relay into an http pairing page", () => {
    expect(remoteAccessUrl(relay("ws://127.0.0.1:9000"))).toBe("http://127.0.0.1:9000/pair?relay=1");
  });

  it("keeps an https relay as is", () => {
    expect(remoteAccessUrl(relay("https://relay.example.com"))).toBe("https://relay.example.com/pair?relay=1");
  });
});

describe("phonePairingInvite", () => {
  it("needs the relay and the machine attach key", () => {
    expect(phonePairingInvite(relay("wss://relay.example.com"), undefined)).toBeNull();
    expect(phonePairingInvite({ ...relay("wss://relay.example.com"), mode: "localNetwork", localIp: "192.168.0.5" }, ATTACH_KEY)).toBeNull();
    expect(phonePairingInvite(null, ATTACH_KEY)).toBeNull();
  });

  it("builds a fragment-only invite that fits version 12", () => {
    const invite = phonePairingInvite(relay("wss://relay.example.com"), ATTACH_KEY, [
      { kind: "lan", origin: "http://192.168.0.5:43821" },
    ]);
    expect(invite).not.toBeNull();
    const result = buildPairingQrPayload({ ...invite!, pairingToken: TOKEN });
    expect(result.ok).toBe(true);
    if (!result.ok) return;
    const url = new URL(result.url);
    expect(url.origin + url.pathname + url.search).toBe("https://relay.example.com/pair?relay=1");
    expect(url.hash).toContain(`k=${ATTACH_KEY}`);
    expect(url.hash).toContain(`t=${TOKEN}`);
    expect(result.version).toBeLessThanOrEqual(PAIRING_QR_MAX_VERSION);
  });
});

describe("PhoneStep invite QR", () => {
  it("shows the invite QR without printing the invite URL", async () => {
    remoteCalls.getRemoteStatus.mockResolvedValue(relay("wss://relay.example.com"));
    remoteCalls.listRemoteDevices.mockResolvedValue([]);

    render(<PhoneStep paired={false} onPaired={() => {}} attachPublicKey={ATTACH_KEY} pairingToken={TOKEN} />);

    const qr = await screen.findByTestId("onboarding-phone-qr");
    expect(Number(qr.getAttribute("data-qr-version"))).toBeLessThanOrEqual(PAIRING_QR_MAX_VERSION);
    expect(screen.queryByTestId("onboarding-phone-url")).toBeNull();
    expect(document.body.textContent ?? "").not.toContain(TOKEN);
  });

  it("renders a visible error when the mandatory core does not fit version 12", async () => {
    remoteCalls.getRemoteStatus.mockResolvedValue(relay(`wss://relay.example.com/${"x".repeat(600)}`));
    remoteCalls.listRemoteDevices.mockResolvedValue([]);

    render(<PhoneStep paired={false} onPaired={() => {}} attachPublicKey={ATTACH_KEY} pairingToken={TOKEN} />);

    const error = await screen.findByTestId("onboarding-phone-qr-error");
    expect(error.getAttribute("data-code")).toBe("QR_PAYLOAD_TOO_LARGE");
    expect(error.getAttribute("role")).toBe("alert");
  });

  it("notes omitted route hints without naming them", async () => {
    const hints = [
      { kind: "lan" as const, origin: "http://192.168.0.5:43821" },
      { kind: "lan" as const, origin: "http://192.168.0.6:43821" },
      { kind: "lan" as const, origin: "http://192.168.0.7:43821" },
    ];
    remoteCalls.getRemoteStatus.mockResolvedValue(relay("wss://relay.example.com"));
    remoteCalls.listRemoteDevices.mockResolvedValue([]);

    render(
      <PhoneStep paired={false} onPaired={() => {}} attachPublicKey={ATTACH_KEY} pairingToken={TOKEN} routeHints={hints} />,
    );

    const note = await screen.findByTestId("onboarding-phone-qr-omitted");
    expect(note.textContent).not.toContain("192.168.0.7");
  });

  it("keeps the plain pairing address when no attach key is supplied", async () => {
    remoteCalls.getRemoteStatus.mockResolvedValue({ ...relay("wss://relay.example.com"), mode: "localNetwork", relayUrl: null, localIp: "192.168.0.5" });
    remoteCalls.listRemoteDevices.mockResolvedValue([]);

    render(<PhoneStep paired={false} onPaired={() => {}} />);

    expect((await screen.findByTestId("onboarding-phone-url")).textContent).toBe("http://192.168.0.5:43821/pair");
  });
});
