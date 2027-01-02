import { act, create, type ReactTestRenderer } from "react-test-renderer";

import type { MailSource } from "../data";
import { NO_SERVERS, type ServerForm } from "./servers";
import { type ServerTrust, useServerTrust } from "./useServerTrust";

describe("useServerTrust", () => {
  function mount(servers: ServerForm) {
    let latest: ServerTrust | undefined;
    const source = { kind: "phone", call: jest.fn() } as unknown as MailSource;
    function Harness() {
      latest = useServerTrust({
        source,
        email: "user@example.com",
        servers,
        touched: true,
        apply: () => {},
      });
      return null;
    }
    let tree: ReactTestRenderer | undefined;
    act(() => {
      tree = create(<Harness />);
    });
    return {
      get current(): ServerTrust {
        if (!latest) throw new Error("hook did not render");
        return latest;
      },
      unmount: () => {
        act(() => {
          tree?.unmount();
        });
      },
    };
  }

  it("requires a certificate pin when only one server is loopback with encryption", () => {
    const hook = mount({
      ...NO_SERVERS,
      imapHost: "127.0.0.1",
      imapEncryption: "Tls",
      smtpHost: "smtp.example.com",
      smtpEncryption: "StartTls",
    });

    expect(hook.current.blocked).toBe(true);
    expect(hook.current.certificate).toEqual({ status: "unread", fingerprint: undefined });

    let handled = false;
    act(() => {
      handled = hook.current.certificateChanged(new Error("MAIL_CERTIFICATE_CHANGED"));
    });
    expect(handled).toBe(true);
    expect(hook.current.certificate?.status).toBe("changed");
    hook.unmount();
  });

  it("does not swallow MAIL_CERTIFICATE_CHANGED when no server needs certificate pinning", () => {
    const hook = mount({
      ...NO_SERVERS,
      imapHost: "imap.example.com",
      imapEncryption: "Tls",
      smtpHost: "smtp.example.com",
      smtpEncryption: "StartTls",
    });

    expect(hook.current.certificate).toBeNull();
    let handled = true;
    act(() => {
      handled = hook.current.certificateChanged(new Error("MAIL_CERTIFICATE_CHANGED"));
    });
    expect(handled).toBe(false);
    hook.unmount();
  });
});
