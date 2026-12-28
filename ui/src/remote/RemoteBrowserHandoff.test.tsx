import { act, cleanup, fireEvent, render, renderHook, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  BROWSER_HANDOFF_CAPABILITY,
  BROWSER_HANDOFF_CHANGED_EVENT,
  CAPABILITY_UNSUPPORTED_CODE,
  doneBrowserHandoff,
  parseBrowserHandoffFrame,
  requestBrowserHelp,
  type BrowserHandoffRecord,
} from "./browserHandoff";
import { RemoteBrowserHandoffBanner } from "./RemoteBrowserHandoffBanner";
import { useRemoteBrowserDriver } from "./useRemoteBrowserDriver";
import type { BrowserClient } from "./browserClient";
import type { BrowserErrorMessage } from "./browserProtocol";
import type { HostRequest } from "./headlessBrowserApi";

afterEach(() => {
  cleanup();
});

function makeJsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: {
      "Content-Type": "application/json",
      "Cache-Control": "no-store",
    },
  });
}

function makeMockBrowserClient() {
  let errorHandler: ((err: Error | BrowserErrorMessage) => void) | null = null;
  const client = {
    onDriverChanged: vi.fn(() => () => {}),
    onDriverRevoked: vi.fn(() => () => {}),
    onError: vi.fn((cb: (err: Error | BrowserErrorMessage) => void) => {
      errorHandler = cb;
      return () => {
        errorHandler = null;
      };
    }),
    onClose: vi.fn(() => () => {}),
    claim: vi.fn(),
    release: vi.fn(),
    heartbeat: vi.fn(),
    sendCommand: vi.fn(),
  } as unknown as BrowserClient;
  return {
    client,
    emitError: (err: BrowserErrorMessage) => errorHandler?.(err),
  };
}

describe("browserHandoff wire helpers", () => {
  it("parses mirror and machine browserHandoffChanged frames and ignores others", () => {
    const mirror = parseBrowserHandoffFrame({
      event: BROWSER_HANDOFF_CHANGED_EVENT,
      payload: {
        requestId: "req-1",
        browserId: "tab-1",
        status: "pending",
        reason: "Complete 2FA login",
        title: "Bank",
        url: "https://bank.example.com",
        agentControlled: false,
        requestedAtMs: 100,
        updatedAtMs: 100,
      },
    });
    expect(mirror?.browserId).toBe("tab-1");
    expect(mirror?.status).toBe("pending");
    expect(mirror?.reason).toBe("Complete 2FA login");

    const machine = parseBrowserHandoffFrame({
      type: BROWSER_HANDOFF_CHANGED_EVENT,
      payload: {
        requestId: "req-1",
        browserId: "tab-1",
        status: "completed",
        agentControlled: true,
      },
    });
    expect(machine?.status).toBe("completed");
    expect(machine?.agentControlled).toBe(true);

    expect(parseBrowserHandoffFrame({ event: "otherEvent", payload: {} })).toBeNull();
  });

  it("returns CAPABILITY_UNSUPPORTED when paired host lacks browserHandoffV1", async () => {
    const hostRequest = vi.fn<HostRequest>();
    await expect(
      requestBrowserHelp(hostRequest, "tab-1", "Complete 2FA", ["browserRemoteV1"]),
    ).rejects.toMatchObject({ code: CAPABILITY_UNSUPPORTED_CODE });
    await expect(
      doneBrowserHandoff(hostRequest, "tab-1", "complete", ["browserRemoteV1"]),
    ).rejects.toMatchObject({ code: CAPABILITY_UNSUPPORTED_CODE });
    expect(hostRequest).not.toHaveBeenCalled();
  });
});

describe("useRemoteBrowserDriver handoff actions", () => {
  it("supports requestHelp, doneHandoff complete, doneHandoff cancel, and DESKTOP_RECLAIMED", async () => {
    const { client, emitError } = makeMockBrowserClient();
    const hostRequest = vi.fn<HostRequest>(async (path, init) => {
      if (path.endsWith("/request-help")) {
        const body = JSON.parse(String(init?.body ?? "{}"));
        return makeJsonResponse({
          requestId: "handoff_1",
          browserId: "tab-auth-1",
          status: "pending",
          reason: body.reason,
          title: "SSO Login",
          url: "https://sso.example.com",
          agentControlled: false,
          requestedAtMs: 1000,
          updatedAtMs: 1000,
        });
      }
      if (path.endsWith("/done-handoff")) {
        const body = JSON.parse(String(init?.body ?? "{}"));
        const cancel = body.outcome === "cancel";
        return makeJsonResponse({
          requestId: "handoff_1",
          browserId: "tab-auth-1",
          status: cancel ? "cancelled" : "completed",
          reason: "Approve SSO",
          agentControlled: !cancel,
          requestedAtMs: 1000,
          updatedAtMs: 2000,
        });
      }
      return makeJsonResponse({}, 404);
    });

    const { result } = renderHook(() =>
      useRemoteBrowserDriver({
        client,
        browserId: "tab-auth-1",
        hostRequest,
        capabilities: [BROWSER_HANDOFF_CAPABILITY],
      }),
    );

    await act(async () => {
      const rec = await result.current.requestHelp("Approve SSO");
      expect(rec.status).toBe("pending");
    });
    expect(result.current.handoffState?.status).toBe("pending");
    expect(result.current.agentControlled).toBe(false);

    await act(async () => {
      const rec = await result.current.doneHandoff("complete");
      expect(rec.status).toBe("completed");
    });
    expect(result.current.agentControlled).toBe(true);

    // Cancel revokes agent lease consistently with DESKTOP_RECLAIMED
    await act(async () => {
      const rec = await result.current.doneHandoff("cancel");
      expect(rec.status).toBe("cancelled");
    });
    expect(result.current.agentControlled).toBe(false);
    expect(result.current.driverState).toBe("revoked");

    // Re-complete then verify DESKTOP_RECLAIMED also clears agentControlled
    await act(async () => {
      await result.current.doneHandoff("complete");
    });
    expect(result.current.agentControlled).toBe(true);

    act(() => {
      emitError({
        type: "browserError",
        code: "DESKTOP_RECLAIMED",
        message: "Desktop reclaimed control",
        retryable: false,
      });
    });
    expect(result.current.driverState).toBe("revoked");
    expect(result.current.agentControlled).toBe(false);
  });
});

describe("RemoteBrowserHandoffBanner", () => {
  it("renders pending handoff details and wires Take over, Done, and Cancel actions", () => {
    const onTakeOver = vi.fn();
    const onDone = vi.fn();
    const onCancel = vi.fn();
    const handoffs: BrowserHandoffRecord[] = [
      {
        requestId: "handoff_42",
        browserId: "tab-pay-1",
        status: "pending",
        reason: "Complete 2FA challenge",
        title: "Payment Portal",
        url: "https://pay.example.com/verify",
        agentControlled: false,
        requestedAtMs: 1000,
        updatedAtMs: 1000,
      },
      {
        requestId: "handoff_done",
        browserId: "tab-done-2",
        status: "completed",
        reason: "Already finished",
        agentControlled: true,
        requestedAtMs: 500,
        updatedAtMs: 900,
      },
    ];

    render(
      <RemoteBrowserHandoffBanner
        handoffs={handoffs}
        onTakeOver={onTakeOver}
        onDone={onDone}
        onCancel={onCancel}
      />,
    );

    expect(screen.getByTestId("remote-browser-handoff-banner")).toBeTruthy();
    expect(screen.getByText("Complete 2FA challenge")).toBeTruthy();
    expect(screen.getByText("Payment Portal")).toBeTruthy();
    expect(screen.getByText("https://pay.example.com/verify")).toBeTruthy();
    expect(screen.queryByText("Already finished")).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Take over" }));
    expect(onTakeOver).toHaveBeenCalledWith("tab-pay-1");

    fireEvent.click(screen.getByRole("button", { name: "Done — hand back to agent" }));
    expect(onDone).toHaveBeenCalledWith("tab-pay-1");

    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    expect(onCancel).toHaveBeenCalledWith("tab-pay-1");
  });
});
