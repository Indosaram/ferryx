import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const { invokeMock, fetchMock, channels } = vi.hoisted(() => ({
  invokeMock: vi.fn(),
  fetchMock: vi.fn(),
  channels: [] as { onmessage: (event: unknown) => void }[],
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: invokeMock,
  convertFileSrc: (path: string, scheme: string) => `${scheme}://localhost/${path}`,
  Channel: class {
    onmessage: (event: unknown) => void = () => {};
    constructor() {
      channels.push(this);
    }
  },
}));

import { createMobileMailTransport } from "../mobileMailTransport";
import { handler } from "../app/mojo_client";
import { getMailTransport, pinMailApi, setMailTransport, type MailBackendEvent, type MailTransport } from "../shellTransport";

const changed = (accountId: string): MailBackendEvent => ({ kind: "accountsChanged", accountId });

function invoked(): string[] {
  return invokeMock.mock.calls.map((call) => call[0] as string);
}

describe("pinMailApi", () => {
  it("keeps calls on the transport bound when pinned, over a frozen module namespace", () => {
    const api = Object.freeze({ kind: () => getMailTransport().kind });
    setMailTransport({ kind: "mobile" } as unknown as MailTransport);
    const pinned = pinMailApi(api);
    setMailTransport({ kind: "remote" } as unknown as MailTransport);

    expect(pinned.kind()).toBe("mobile");
    expect(api.kind()).toBe("remote");
    setMailTransport(null);
  });
});

describe("createMobileMailTransport", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    channels.length = 0;
    fetchMock.mockImplementation(async () => new Response(JSON.stringify({ token: "launch-1" })));
    vi.stubGlobal("fetch", fetchMock);
  });

  afterEach(() => {
    setMailTransport(null);
    vi.unstubAllGlobals();
  });

  it("hands scheduled mail notices to the phone with the launch token", async () => {
    invokeMock.mockResolvedValue({ permission: false });
    const notices = [{ id: "s1", dueAtMs: 1, title: "t", body: "b" }];
    expect(await createMobileMailTransport().syncScheduleNotifications(notices)).toEqual({ permission: false });
    expect(invokeMock).toHaveBeenCalledWith("cmd_mail_notice_sync", { launch: "launch-1", notices });
  });

  it("takes a waiting share with the launch token", async () => {
    invokeMock.mockResolvedValue(null);
    expect(await createMobileMailTransport().takeInbound!()).toBeNull();
    expect(invokeMock).toHaveBeenCalledWith("cmd_mail_take_inbound", { launch: "launch-1" });
  });

  it("sends the launch token with every call and fetches it once", async () => {
    invokeMock.mockResolvedValue({ total: 1 });
    const transport = createMobileMailTransport();
    expect(await transport.call("ListEmails", ["a", BigInt(5)])).toEqual({ ok: true, resultJson: '{"total":1}' });
    await transport.call("ListAccounts", []);
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(fetchMock.mock.calls[0]?.[0]).toBe("ferryx-mail://localhost/token");
    expect(invokeMock).toHaveBeenNthCalledWith(1, "cmd_mail_call", {
      launch: "launch-1",
      method: "ListEmails",
      args: ["a", "5"],
    });
  });

  it("reports the backend's structured call error", async () => {
    invokeMock.mockRejectedValue({ code: "MAIL_UNAVAILABLE", message: "locked", details: { needsReset: false } });
    const result = await createMobileMailTransport().call("ListAccounts", []);
    expect(result).toEqual({
      ok: false,
      resultJson: "locked",
      error: { code: "MAIL_UNAVAILABLE", message: "locked", details: { needsReset: false } },
    });
  });

  it("calls nothing without a token and retries the fetch next time", async () => {
    fetchMock.mockImplementationOnce(async () => new Response("", { status: 403 }));
    invokeMock.mockResolvedValue(null);
    const transport = createMobileMailTransport();
    expect((await transport.call("ListAccounts", [])).ok).toBe(false);
    expect(invokeMock).not.toHaveBeenCalled();
    expect((await transport.call("ListAccounts", [])).ok).toBe(true);
  });

  it("delivers events in order and unsubscribes once", async () => {
    invokeMock.mockResolvedValue(7);
    const seen: MailBackendEvent[] = [];
    const stop = createMobileMailTransport().subscribe((event) => seen.push(event));
    await vi.waitFor(() => expect(invoked()).toContain("cmd_mail_subscribe"));
    channels[0]?.onmessage(changed("a"));
    channels[0]?.onmessage(changed("b"));
    stop();
    stop();
    channels[0]?.onmessage(changed("c"));
    expect(seen).toEqual([changed("a"), changed("b")]);
    await vi.waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("cmd_mail_unsubscribe", { launch: "launch-1", subscription: 7 }),
    );
    expect(invoked().filter((name) => name === "cmd_mail_unsubscribe")).toHaveLength(1);
  });

  it("releases a subscription that was stopped before it was made", async () => {
    invokeMock.mockResolvedValue(9);
    createMobileMailTransport().subscribe(() => {})();
    await vi.waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("cmd_mail_unsubscribe", { launch: "launch-1", subscription: 9 }),
    );
  });

  it("reads attachment bytes in both IPC response shapes", async () => {
    const transport = createMobileMailTransport();
    for (const response of [new Uint8Array([1, 2, 3]).buffer, [1, 2, 3]]) {
      invokeMock.mockResolvedValueOnce(response);
      expect((await transport.downloadAttachmentBlob("/c/file")).size).toBe(3);
    }
  });

  it("answers the optional methods itself, never through desktop commands", async () => {
    invokeMock.mockResolvedValue(true);
    setMailTransport(createMobileMailTransport());
    await expect(handler.getDownloadDir()).rejects.toMatchObject({ code: "MAIL_UNSUPPORTED" });
    await handler.openAttachment("/c/file");
    await handler.saveAttachment("/c/file");
    expect(invoked()).toEqual(["cmd_mail_open_attachment", "cmd_mail_save_attachment"]);
  });

  it("signs in through the phone command and announces the account after returning", async () => {
    invokeMock.mockImplementation(async (name: string) =>
      name === "cmd_mail_oauth_start" ? { state: "s1" } : 7,
    );
    const transport = createMobileMailTransport();
    const seen: MailBackendEvent[] = [];
    transport.subscribe((event) => seen.push(event));
    expect(await transport.beginOAuth("outlook", "")).toEqual({ ok: true, errorJson: "", state: "s1" });
    expect(seen).toEqual([]);
    await vi.waitFor(() => expect(seen).toEqual([{ kind: "accountsChanged", accountId: "" }]));
    expect(invokeMock).toHaveBeenCalledWith("cmd_mail_oauth_start", {
      launch: "launch-1",
      provider: "outlook",
      reauthorizeAccountId: "",
    });
  });

  it("reports a sign-in that failed with nothing waiting", async () => {
    invokeMock.mockResolvedValue("OAUTH_DENIED");
    const failures: string[] = [];
    createMobileMailTransport().watchSignIn((code) => failures.push(code))();
    await vi.waitFor(() => expect(failures).toEqual(["OAUTH_DENIED"]));
    expect(invokeMock).toHaveBeenCalledWith("cmd_mail_oauth_take_failure", { launch: "launch-1" });
  });

  it("returns a refused sign-in as its message", async () => {
    invokeMock.mockRejectedValue({ code: "OAUTH_DENIED", message: "access was not granted", details: {} });
    expect(await createMobileMailTransport().beginOAuth("gmail", "")).toEqual({
      ok: false,
      errorJson: "access was not granted",
      state: "",
      error: { code: "OAUTH_DENIED", message: "access was not granted", details: {} },
    });
  });

  it("does not fall back to desktop commands for a method a transport lacks", async () => {
    setMailTransport({ kind: "remote" } as unknown as MailTransport);
    expect((await handler.beginOAuth("gmail", "")).ok).toBe(false);
    expect((await handler.openAttachment("t")).ok).toBe(false);
    await expect(handler.getDownloadDir()).rejects.toThrow("not supported");
    expect(invokeMock).not.toHaveBeenCalled();
  });
});
