import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";

type EventHandler = (event: { payload?: { banner?: string | null } }) => void;

const { invokeMock, isTauriMock, isDesktopShellMock, listenMock, eventHandlers } = vi.hoisted(() => ({
  invokeMock: vi.fn(),
  isTauriMock: vi.fn(() => true),
  isDesktopShellMock: vi.fn((tauri: boolean) => tauri),
  listenMock: vi.fn(),
  eventHandlers: new Map<string, EventHandler>(),
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => invokeMock(...args),
  isTauri: () => isTauriMock(),
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: (event: string, handler: EventHandler) => {
    listenMock(event, handler);
    eventHandlers.set(event, handler);
    return Promise.resolve(() => {
      eventHandlers.delete(event);
    });
  },
}));

vi.mock("../lib/clientRuntime", () => ({
  isDesktopShell: (tauri: boolean) => isDesktopShellMock(tauri),
}));

import { DaemonSupervisionBanner } from "./DaemonSupervisionBanner";

describe("DaemonSupervisionBanner", () => {
  afterEach(() => {
    cleanup();
    invokeMock.mockReset();
    listenMock.mockReset();
    eventHandlers.clear();
    isTauriMock.mockReset().mockReturnValue(true);
    isDesktopShellMock.mockReset().mockImplementation((tauri: boolean) => tauri);
  });

  it("does not query outside the desktop shell", () => {
    isTauriMock.mockReturnValue(false);
    const { container } = render(<DaemonSupervisionBanner />);
    expect(container.firstChild).toBeNull();
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it("renders the supervisor refusal banner with plain text and backend detail behind Details", async () => {
    invokeMock.mockResolvedValueOnce({ banner: "Daemon stopped restarting after crash budget." });
    render(<DaemonSupervisionBanner />);
    const alert = await screen.findByTestId("daemon-supervision-banner");
    expect(alert.getAttribute("role")).toBe("alert");
    expect(alert.style.paddingLeft).toBe("calc(1rem + var(--workspace-traffic-light-clearance, 0px))");
    expect(alert.textContent).toContain(
      "The background service stopped and didn't restart automatically. Quit and reopen Ferryx to start it again.",
    );
    const detail = screen.getByTestId("error-detail");
    expect(detail.textContent).toBe("Daemon stopped restarting after crash budget.");
    expect(detail.closest("details")?.hasAttribute("open")).toBe(false);
    expect(invokeMock).toHaveBeenCalledWith("cmd_daemon_supervision_status");
  });

  it("re-queries when refreshKey changes or window regains focus", async () => {
    invokeMock
      .mockResolvedValueOnce({ banner: null })
      .mockResolvedValueOnce({ banner: "Supervision off: restart refused." })
      .mockResolvedValueOnce({ banner: "Restart budget exhausted." });

    const { rerender } = render(<DaemonSupervisionBanner refreshKey="ok:0" />);
    await waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(1));
    expect(screen.queryByTestId("daemon-supervision-banner")).toBeNull();

    rerender(<DaemonSupervisionBanner refreshKey="HOST_UNAVAILABLE:1" />);
    await screen.findByTestId("daemon-supervision-banner");
    expect(screen.getByTestId("error-detail").textContent).toBe(
      "Supervision off: restart refused.",
    );

    fireEvent(window, new Event("focus"));
    await waitFor(() => {
      expect(screen.getByTestId("error-detail").textContent).toBe(
        "Restart budget exhausted.",
      );
    });
  });

  it("never blames the retired keeper: the crash refusal copy is a user action", async () => {
    invokeMock.mockResolvedValueOnce({
      banner: "no live PTY keeper is registered; the PTY keeper does not own new sessions",
    });
    render(<DaemonSupervisionBanner />);
    const alert = await screen.findByTestId("daemon-supervision-banner");
    expect(alert.textContent).toContain("Quit and reopen Ferryx to start it again.");
    expect(alert.textContent).not.toMatch(/keeper/i);
    const summary = alert.querySelector("summary");
    expect(summary?.textContent).toBe("Details");
    expect(summary?.textContent).not.toMatch(/keeper/i);
  });

  it("stays hidden when status invocation rejects", async () => {
    invokeMock.mockRejectedValueOnce(new Error("ipc unavailable"));
    render(<DaemonSupervisionBanner />);
    await waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(1));
    expect(screen.queryByTestId("daemon-supervision-banner")).toBeNull();
  });

  it("renders the deferred update notice with plain text when no crash refusal stands and lets crash refusal take precedence", async () => {
    invokeMock
      .mockResolvedValueOnce({
        banner: null,
        deferredUpdateBanner: "Update waiting: active supervisor work is still finishing.",
      })
      .mockResolvedValueOnce({
        banner: "Restart budget exhausted.",
        deferredUpdateBanner: "Update waiting: active supervisor work is still finishing.",
      });

    const { rerender } = render(<DaemonSupervisionBanner refreshKey="busy:1" />);
    const notice = await screen.findByTestId("daemon-deferred-update-banner");
    expect(notice.getAttribute("role")).toBe("status");
    expect(notice.textContent).toContain(
      "An update is ready and will finish once your current work completes.",
    );
    expect(notice.textContent).not.toContain("Update waiting: active supervisor work is still finishing.");
    expect(screen.queryByTestId("daemon-supervision-banner")).toBeNull();

    rerender(<DaemonSupervisionBanner refreshKey="crash:2" />);
    await screen.findByTestId("daemon-supervision-banner");
    expect(screen.getByTestId("error-detail").textContent).toBe("Restart budget exhausted.");
    expect(screen.queryByTestId("daemon-deferred-update-banner")).toBeNull();
  });

  it("updates and clears the deferred update notice immediately on live Tauri events while focused", async () => {
    invokeMock.mockResolvedValueOnce({ banner: null, deferredUpdateBanner: null });
    render(<DaemonSupervisionBanner />);
    await waitFor(() => expect(eventHandlers.has("daemon-deferred-update-changed")).toBe(true));
    expect(screen.queryByTestId("daemon-deferred-update-banner")).toBeNull();

    const handler = eventHandlers.get("daemon-deferred-update-changed")!;
    act(() => handler({ payload: { banner: "Update waiting: busy." } }));
    expect((await screen.findByTestId("daemon-deferred-update-banner")).textContent).toContain(
      "An update is ready and will finish once your current work completes.",
    );

    act(() => handler({ payload: { banner: null } }));
    await waitFor(() => {
      expect(screen.queryByTestId("daemon-deferred-update-banner")).toBeNull();
    });
  });
});
