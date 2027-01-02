import { act, renderHook, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

const { invokeMock, emitMock, listenMock, closeMock, desktopRef, labelRef } = vi.hoisted(() => ({
  invokeMock: vi.fn(),
  emitMock: vi.fn(async (_event: string, _payload: unknown) => undefined),
  listenMock: vi.fn(async (_event: string, _cb: (ev: { payload: unknown }) => void) => () => {}),
  closeMock: vi.fn(async () => undefined),
  desktopRef: { current: true },
  labelRef: { current: "main" },
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => invokeMock(...args),
}));

vi.mock("@tauri-apps/api/event", () => ({
  emit: (event: string, payload: unknown) => emitMock(event, payload),
  listen: (event: string, cb: (ev: { payload: unknown }) => void) => listenMock(event, cb),
}));

vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({ close: closeMock }),
}));

vi.mock("@/lib/windowIdentity", () => ({
  isDesktopRuntime: () => desktopRef.current,
  currentWindowLabel: () => labelRef.current,
}));

vi.mock("../../components/ui/Toast", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../components/ui/Toast")>();
  return {
    ...actual,
    useToast: () => ({ toast: vi.fn() }),
  };
});

import {
  closePopout,
  closeSelf,
  emitMailUpdated,
  useComposeInitListener,
  useMailUpdatedListener,
  usePopoutWindow,
} from "../usePopoutWindow";

describe("usePopoutWindow (native Tauri desktop path)", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    desktopRef.current = true;
    labelRef.current = "main";
    invokeMock.mockResolvedValue(true);
  });

  it("opens native mail-* reader window via cmd_mail_popout_open", async () => {
    const { result } = renderHook(() => usePopoutWindow());
    await act(async () => {
      await result.current.openReader("email/123", "Quarterly Review");
    });

    expect(invokeMock).toHaveBeenCalledWith("cmd_mail_popout_open", {
      request: expect.objectContaining({
        label: "mail-reader-email_123",
        query: "emailId=email%2F123&popout=1",
        title: "Quarterly Review",
        width: 900,
        height: 700,
        initPayload: null,
      }),
    });
  });

  it("opens native mail-* compose window with staged initPayload and resolves without handshake polling", async () => {
    const { result } = renderHook(() => usePopoutWindow());
    const payload = {
      accountId: "acc-1",
      to: "alice@example.com",
      subject: "Follow up",
      forwardEmailUid: 42,
      forwardFolderId: "INBOX",
    };

    let ok = false;
    await act(async () => {
      ok = await result.current.openCompose(payload);
    });

    expect(ok).toBe(true);
    expect(invokeMock).toHaveBeenCalledWith("cmd_mail_popout_open", {
      request: expect.objectContaining({
        label: expect.stringMatching(/^mail-compose-/),
        query: "mode=compose&popout=1",
        title: "Follow up",
        initPayload: payload,
      }),
    });
  });

  it("pulls staged init payload via cmd_mail_popout_take_init in compose popout", async () => {
    labelRef.current = "mail-compose-999";
    const staged = { accountId: "acc-1", to: "bob@example.com", subject: "Staged" };
    invokeMock.mockResolvedValueOnce(staged);

    const onInit = vi.fn();
    renderHook(() => useComposeInitListener(onInit));

    await waitFor(() => expect(onInit).toHaveBeenCalledWith(staged));
    expect(invokeMock).toHaveBeenCalledWith("cmd_mail_popout_take_init", {
      label: "mail-compose-999",
    });
  });

  it("syncs mail updates across native windows via Tauri events and ignores self-originated updates", async () => {
    let listener: ((ev: { payload: unknown }) => void) | null = null;
    listenMock.mockImplementationOnce(async (_ev, cb) => {
      listener = cb;
      return () => {};
    });

    const onUpdate = vi.fn();
    renderHook(() => useMailUpdatedListener(onUpdate));

    await emitMailUpdated("em-1", "toggleStar");
    expect(emitMock).toHaveBeenCalledWith("mail://updated", {
      emailId: "em-1",
      action: "toggleStar",
      sourceLabel: "main",
    });

    await waitFor(() => expect(listener).not.toBeNull());
    listener!({ payload: { emailId: "em-1", action: "toggleStar", sourceLabel: "main" } });
    expect(onUpdate).not.toHaveBeenCalled();

    listener!({ payload: { emailId: "em-2", action: "delete", sourceLabel: "mail-reader-em-2" } });
    expect(onUpdate).toHaveBeenCalledWith({
      emailId: "em-2",
      action: "delete",
      sourceLabel: "mail-reader-em-2",
    });
  });

  it("closes native popouts via cmd_mail_popout_close and getCurrentWindow().close()", async () => {
    await closePopout("reader-abc");
    expect(invokeMock).toHaveBeenCalledWith("cmd_mail_popout_close", { label: "mail-reader-abc" });

    closeSelf();
    await waitFor(() => expect(closeMock).toHaveBeenCalledTimes(1));
  });
});
