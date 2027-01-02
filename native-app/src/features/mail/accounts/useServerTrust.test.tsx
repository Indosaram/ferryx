import { act, renderHook } from "@testing-library/react-native";

import type { MailSource } from "../data";
import { NO_SERVERS, type ServerForm } from "./servers";
import { useServerTrust } from "./useServerTrust";

describe("useServerTrust", () => {
  function mount(servers: ServerForm) {
    const source = { kind: "phone", call: jest.fn() } as unknown as MailSource;
    return renderHook(() =>
      useServerTrust({
        source,
        email: "user@example.com",
        servers,
        touched: true,
        apply: () => {},
      }),
    );
  }

  it("requires a certificate pin when only one server is loopback with encryption", async () => {
    const { result, unmount } = await mount({
      ...NO_SERVERS,
      imapHost: "127.0.0.1",
      imapEncryption: "Tls",
      smtpHost: "smtp.example.com",
      smtpEncryption: "StartTls",
    });

    expect(result.current.blocked).toBe(true);
    expect(result.current.certificate).toEqual({ status: "unread", fingerprint: undefined });

    let handled = false;
    await act(() => {
      handled = result.current.certificateChanged(new Error("MAIL_CERTIFICATE_CHANGED"));
    });
    expect(handled).toBe(true);
    expect(result.current.certificate?.status).toBe("changed");
    await unmount();
  });

  it("does not swallow MAIL_CERTIFICATE_CHANGED when no server needs certificate pinning", async () => {
    const { result, unmount } = await mount({
      ...NO_SERVERS,
      imapHost: "imap.example.com",
      imapEncryption: "Tls",
      smtpHost: "smtp.example.com",
      smtpEncryption: "StartTls",
    });

    expect(result.current.certificate).toBeNull();
    let handled = true;
    await act(() => {
      handled = result.current.certificateChanged(new Error("MAIL_CERTIFICATE_CHANGED"));
    });
    expect(handled).toBe(false);
    await unmount();
  });
});
