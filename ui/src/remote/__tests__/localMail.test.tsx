// The phone app's own mail: entry without a paired computer, the account lifecycle, and source
// switching. The native transport is faked at its factory; MailRoot is a probe that sends through
// whatever transport the mounted mail view is bound to.
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { useState } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { MailBackendEvent, MailTransport } from "../../mail/shellTransport";

const backend = vi.hoisted(() => ({
  accounts: [] as { id: string; email: string; auth_type: string }[],
  needsReset: false,
  listeners: new Set<(event: unknown) => void>(),
  calls: [] as string[],
  scheduled: [] as Record<string, unknown>[],
}));

vi.mock("../../mail/mobileMailTransport", () => ({
  createMobileMailTransport: () => ({
    kind: "mobile",
    status: async () => ({ configured: backend.needsReset || backend.accounts.length > 0, opened: true }),
    call: async (method: string) => {
      backend.calls.push(`local:${method}`);
      if (backend.needsReset) {
        return { ok: false, resultJson: "key missing", error: { code: "MAIL_KEY", message: "key missing", details: { needsReset: true } } };
      }
      if (method === "ListScheduledSends") return { ok: true, resultJson: JSON.stringify(backend.scheduled) };
      if (method === "ListAccounts") return { ok: true, resultJson: JSON.stringify(backend.accounts) };
      return { ok: true, resultJson: '{"total_unread":0}' };
    },
    subscribe: (listener: (event: unknown) => void) => {
      backend.listeners.add(listener);
      return () => backend.listeners.delete(listener);
    },
    syncScheduleNotifications: async () => ({ permission: true }),
    setOutboxNotice: async () => {},
    takeInbound: async () => null,
    watchInbound: () => () => {},
    resetStore: async (confirmed: boolean) => {
      if (!confirmed) throw new Error("unconfirmed");
      backend.needsReset = false;
      backend.accounts = [];
    },
  }),
}));

vi.mock("../../mail/app/app", async () => {
  const { callMail } = await import("../../mail/shellTransport");
  return { MailRoot: () => <button type="button" onClick={() => void callMail("SendEmail", [])}>send</button> };
});

import { captureMailLink, takeScheduledTap } from "../../mail/app/scheduled_link";
import { MailSourcePane, type MailSourceKind } from "../MailSourcePane";
import { RemoteApp } from "../RemoteApp";
import { useLocalMail } from "../useLocalMail";
import { clearStoredAccountOrigin, clearStoredAccountSessionToken } from "../accountSession";

const account = { id: "acc-1", email: "me@example.com", auth_type: "password" };

async function accountsChanged() {
  const event: MailBackendEvent = { kind: "accountsChanged", accountId: "" };
  await act(async () => {
    for (const listener of backend.listeners) listener(event);
  });
}

beforeEach(() => {
  vi.stubEnv("VITE_FERRYX_MOBILE", "1");
  backend.accounts = [];
  backend.needsReset = false;
  backend.calls = [];
  backend.scheduled = [];
  backend.listeners.clear();
  takeScheduledTap();
  clearStoredAccountSessionToken();
  clearStoredAccountOrigin();
});

afterEach(() => {
  cleanup();
  vi.unstubAllEnvs();
});

describe("phone mail without a paired computer", () => {
  it("adds the first account from the start screen, then removes the last one", async () => {
    render(<RemoteApp />);
    const add = await screen.findByTestId("unpaired-add-mail");
    expect(add.textContent).toContain("Add mail account");
    expect(screen.queryByTestId("unpaired-nav-mail")).toBeNull();

    fireEvent.click(add);
    await screen.findByText("send");
    backend.accounts = [account];
    await accountsChanged();
    await screen.findByTestId("unpaired-nav-mail");

    backend.accounts = [];
    await accountsChanged();
    await waitFor(() => expect(screen.queryByTestId("unpaired-nav-mail")).toBeNull());
  });

  it("opens mail for a tapped due notice, at launch and while running", async () => {
    backend.accounts = [account];
    captureMailLink("/?panel=mail&scheduled=s1");
    render(<RemoteApp />);
    await screen.findByTestId("mail-source-pane");

    // The mocked mail view takes no tap; leave mail and tap again.
    takeScheduledTap();
    fireEvent.click(screen.getByTestId("unpaired-nav-start"));
    await waitFor(() => expect(screen.queryByTestId("mail-source-pane")).toBeNull());
    await act(async () => {
      captureMailLink("/?panel=mail&scheduled=s2");
    });
    await screen.findByTestId("mail-source-pane");
  });

  it("opens mail for a tapped new-mail alert, once", async () => {
    backend.accounts = [account];
    expect(captureMailLink("/?panel=mail")).toBe(true);
    render(<RemoteApp />);
    await screen.findByTestId("mail-source-pane");

    // The request was consumed: leaving mail stays left.
    fireEvent.click(screen.getByTestId("unpaired-nav-start"));
    await waitFor(() => expect(screen.queryByTestId("mail-source-pane")).toBeNull());
    await accountsChanged();
    expect(screen.queryByTestId("mail-source-pane")).toBeNull();
    expect(captureMailLink("/?panel=chat&thread=t1")).toBe(false);
  });

  it("asks about a due scheduled send while this phone's mail is not on screen", async () => {
    backend.accounts = [account];
    backend.scheduled = [{
      id: "s1", account_id: "acc-1", to_addresses: '["to@example.test"]', subject: "due subject",
      body_text: "due body", scheduled_at: "2000-01-01T00:00:00Z", status: "pending", mode: "confirm",
    }];
    render(<RemoteApp />);
    expect(await screen.findByText("due body")).toBeTruthy();
    expect(screen.queryByTestId("mail-source-pane")).toBeNull();
  });

  it("offers a confirmed local reset when the store key is gone", async () => {
    backend.needsReset = true;
    render(<RemoteApp />);
    fireEvent.click(await screen.findByTestId("unpaired-nav-mail"));
    fireEvent.click(await screen.findByTestId("mail-reset-start"));
    expect(backend.needsReset).toBe(true);
    await act(async () => {
      fireEvent.click(screen.getByTestId("mail-reset-confirm"));
    });
    await waitFor(() => expect(screen.queryByTestId("mail-reset")).toBeNull());
    expect(backend.needsReset).toBe(false);
  });
});

describe("mail source switching", () => {
  it("sends through the source on screen, whichever computer connected meanwhile", async () => {
    backend.accounts = [account];
    const sent: string[] = [];
    const paired: MailTransport = {
      kind: "remote",
      call: async (method) => {
        sent.push(method);
        return { ok: true, resultJson: "null" };
      },
      subscribe: () => () => {},
      status: async () => ({ configured: true, opened: true }),
    };
    function Harness({ connected }: { readonly connected: boolean }) {
      const local = useLocalMail(() => {});
      const [selected, setSelected] = useState<MailSourceKind>("local");
      return (
        <MailSourcePane
          local={local}
          paired={connected ? { key: "paired:mach-1", label: "Studio", transport: paired } : null}
          selected={selected}
          onSelect={setSelected}
          host="remote-phone"
        />
      );
    }
    const view = render(<Harness connected={false} />);
    const send = await screen.findByText("send");
    view.rerender(<Harness connected />);
    fireEvent.click(send);
    await waitFor(() => expect(backend.calls).toContain("local:SendEmail"));
    expect(sent).toEqual([]);

    fireEvent.click(screen.getByTestId("mail-source-paired"));
    fireEvent.click(await screen.findByText("send"));
    await waitFor(() => expect(sent).toEqual(["SendEmail"]));

    backend.calls = [];
    fireEvent.click(screen.getByTestId("mail-source-local"));
    fireEvent.click(await screen.findByText("send"));
    await waitFor(() => expect(backend.calls).toContain("local:SendEmail"));
    expect(sent).toEqual(["SendEmail"]);
  });
});
