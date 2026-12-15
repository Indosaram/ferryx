import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { MailBackendEvent } from "../../mail/shellTransport";

const { remoteFetchMock, remoteFetchE2EMock, remoteOpenSocketMock } = vi.hoisted(() => ({
  remoteFetchMock: vi.fn(),
  remoteFetchE2EMock: vi.fn(),
  remoteOpenSocketMock: vi.fn(),
}));

vi.mock("../relayE2E", () => ({
  remoteFetch: remoteFetchMock,
  remoteFetchE2E: remoteFetchE2EMock,
  remoteOpenSocket: remoteOpenSocketMock,
}));

vi.mock("../supervisorPanel/PhoneSupervisorHome", () => ({
  PhoneSupervisorHome: () => <div data-testid="mock-supervisor-home">Supervisor</div>,
}));

import { createRemoteMailTransport } from "../remoteMailTransport";
import { PhoneHomeView } from "../home/PhoneHomeView";

describe("createRemoteMailTransport", () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  afterEach(() => {
    cleanup();
  });

  it("routes relay calls exclusively through remoteFetchE2E and serializes bigint args", async () => {
    remoteFetchE2EMock.mockResolvedValue(
      new Response(JSON.stringify({ ok: true, value: { total: 4, accounts: [] } }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      }),
    );

    const transport = createRemoteMailTransport({
      baseUrl: "https://relay.example.com/host/m1",
      token: "tok-owner",
      requireE2E: true,
    });

    const result = await transport.call("GetEmails", ["acc-1", BigInt(42)]);
    expect(result).toEqual({
      ok: true,
      resultJson: JSON.stringify({ total: 4, accounts: [] }),
    });
    expect(remoteFetchMock).not.toHaveBeenCalled();
    expect(remoteFetchE2EMock).toHaveBeenCalledTimes(1);
    const [baseUrl, path, init] = remoteFetchE2EMock.mock.calls[0];
    expect(baseUrl).toBe("https://relay.example.com/host/m1");
    expect(path).toBe("/api/v1/mail/call");
    expect(init.method).toBe("POST");
    expect(init.headers).toEqual({
      Authorization: "Bearer tok-owner",
      "Content-Type": "application/json",
    });
    expect(JSON.parse(init.body)).toEqual({
      method: "GetEmails",
      args: ["acc-1", "42"],
    });
  });

  it("maps 403 MAIL_OWNER_ONLY refusals to structured MailErrorInfo", async () => {
    remoteFetchMock.mockResolvedValue(
      new Response(
        JSON.stringify({
          code: "MAIL_OWNER_ONLY",
          message: "Mail access is restricted to the owner's paired devices.",
          details: { scope: "mirror" },
        }),
        { status: 403, headers: { "Content-Type": "application/json" } },
      ),
    );

    const transport = createRemoteMailTransport({
      baseUrl: "http://127.0.0.1:4193",
      token: "tok-mirror",
      requireE2E: false,
    });

    const result = await transport.call("GetAccounts", []);
    expect(result.ok).toBe(false);
    expect(result.error).toEqual({
      code: "MAIL_OWNER_ONLY",
      message: "Mail access is restricted to the owner's paired devices.",
      details: { scope: "mirror" },
    });
    expect(remoteFetchE2EMock).not.toHaveBeenCalled();
  });

  it("reads /api/v1/mail/status and falls back cleanly on error", async () => {
    remoteFetchMock
      .mockResolvedValueOnce(
        new Response(JSON.stringify({ configured: true, opened: true }), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        }),
      )
      .mockResolvedValueOnce(new Response("forbidden", { status: 403 }));

    const transport = createRemoteMailTransport({
      baseUrl: "http://127.0.0.1:4193",
      token: "tok-owner",
      requireE2E: false,
    });

    expect(await transport.status()).toEqual({ configured: true, opened: true });
    expect(await transport.status()).toEqual({ configured: false, opened: false });
  });

  it("downloads attachment bytes through /api/v1/mail/attachments/download", async () => {
    remoteFetchE2EMock.mockResolvedValue(
      new Response(new Uint8Array([0x89, 0x50, 0x4e, 0x47]), {
        status: 200,
        headers: { "Content-Type": "image/png" },
      }),
    );

    const transport = createRemoteMailTransport({
      baseUrl: "https://relay.example.com/host/m1",
      token: "tok-owner",
      requireE2E: true,
    });

    const blob = await transport.downloadAttachmentBlob?.("cached-token-1");
    expect(blob).toBeDefined();
    expect(blob?.size).toBe(4);
    expect(Array.from(new Uint8Array(await blob!.arrayBuffer()))).toEqual([0x89, 0x50, 0x4e, 0x47]);
    const [, path] = remoteFetchE2EMock.mock.calls[0];
    expect(path).toBe("/api/v1/mail/attachments/download?token=cached-token-1");
  });

  it("subscribes to /api/v1/mail/events (including passive mode) and closes on unsubscribe", async () => {
    const close = vi.fn();
    const fakeSocket: {
      onmessage: ((ev: { data: string }) => void) | null;
      onclose: (() => void) | null;
      onerror: (() => void) | null;
      readyState: number;
      close: () => void;
    } = {
      onmessage: null,
      onclose: null,
      onerror: null,
      readyState: 1,
      close,
    };
    remoteOpenSocketMock.mockResolvedValue(fakeSocket);

    const transport = createRemoteMailTransport({
      baseUrl: "https://relay.example.com/host/m1",
      token: "tok-owner",
      requireE2E: true,
    });

    const received: MailBackendEvent[] = [];
    const unsubscribe = transport.subscribe((event) => received.push(event), { passive: true });
    await Promise.resolve();
    await Promise.resolve();

    expect(remoteOpenSocketMock).toHaveBeenCalledWith(
      "https://relay.example.com/host/m1",
      "/api/v1/mail/events?passive=true",
      "tok-owner",
      expect.any(AbortSignal),
    );

    fakeSocket.onmessage?.({
      data: JSON.stringify({ kind: "unreadChanged", accountId: "acc-1" }),
    });
    expect(received).toEqual([{ kind: "unreadChanged", accountId: "acc-1" }]);

    unsubscribe();
    expect(close).toHaveBeenCalledTimes(1);
  });
});

describe("PhoneHomeView Mail destination", () => {
  const basePanel = {
    state: { kind: "loading" } as never,
    now: Date.now(),
    actions: {} as never,
    transcript: {} as never,
    prLane: {} as never,
    onRefresh: vi.fn(),
    onStartSession: vi.fn(),
  };

  afterEach(() => {
    cleanup();
  });

  it("omits the Mail tab when mail prop is not provided", () => {
    render(
      <PhoneHomeView
        panel={basePanel}
        destination="supervisor"
        onSelectTab={vi.fn()}
        worktrees={<div>Worktrees</div>}
      />,
    );
    expect(screen.queryByTestId("phone-home-nav-mail")).toBeNull();
  });

  it("renders the Mail tab with capped 99+ unread badge and switches to Mail destination", () => {
    const onSelectTab = vi.fn();
    const { rerender } = render(
      <PhoneHomeView
        panel={basePanel}
        destination="supervisor"
        onSelectTab={onSelectTab}
        worktrees={<div>Worktrees</div>}
        mail={<div data-testid="remote-mail-view">Mail Inbox</div>}
        mailUnreadCount={128}
      />,
    );

    const mailTab = screen.getByTestId("phone-home-nav-mail");
    expect(screen.getByTestId("phone-home-nav-mail-badge").textContent).toBe("99+");

    fireEvent.click(mailTab);
    expect(onSelectTab).toHaveBeenCalledWith("mail");

    rerender(
      <PhoneHomeView
        panel={basePanel}
        destination="mail"
        onSelectTab={onSelectTab}
        worktrees={<div>Worktrees</div>}
        mail={<div data-testid="remote-mail-view">Mail Inbox</div>}
        mailUnreadCount={7}
      />,
    );

    expect(screen.getByTestId("remote-mail-view")).toBeTruthy();
    expect(screen.getByTestId("phone-home-nav-mail-badge").textContent).toBe("7");
    expect(screen.getByTestId("mobile-home").getAttribute("data-home")).toBe("mail");
  });

  it("keeps Mail mounted but hidden across tab switches so its state survives", () => {
    const props = {
      panel: basePanel,
      onSelectTab: vi.fn(),
      worktrees: <div>Worktrees</div>,
      mail: <div data-testid="remote-mail-view">Mail Inbox</div>,
    };
    const { rerender } = render(<PhoneHomeView {...props} destination="supervisor" />);
    // Never visited: Mail is not mounted yet.
    expect(screen.queryByTestId("remote-mail-view")).toBeNull();

    rerender(<PhoneHomeView {...props} destination="mail" />);
    const mailNode = screen.getByTestId("remote-mail-view");
    expect(screen.getByTestId("phone-home-mail-slot").className).not.toContain("hidden");

    rerender(<PhoneHomeView {...props} destination="supervisor" />);
    expect(screen.getByTestId("remote-mail-view")).toBe(mailNode);
    expect(screen.getByTestId("phone-home-mail-slot").className).toContain("hidden");
    expect(screen.getByTestId("mock-supervisor-home")).toBeTruthy();
  });

  it("disables the Mail tab while reconnecting unless Mail is already open", () => {
    const props = {
      panel: basePanel,
      onSelectTab: vi.fn(),
      worktrees: <div>Worktrees</div>,
      mail: <div data-testid="remote-mail-view">Mail Inbox</div>,
      mailReconnecting: true,
    };
    const { rerender } = render(<PhoneHomeView {...props} destination="supervisor" />);
    expect((screen.getByTestId("phone-home-nav-mail") as HTMLButtonElement).disabled).toBe(true);

    rerender(<PhoneHomeView {...props} destination="mail" />);
    expect((screen.getByTestId("phone-home-nav-mail") as HTMLButtonElement).disabled).toBe(false);
    expect(screen.getByTestId("remote-mail-view")).toBeTruthy();
  });
});
