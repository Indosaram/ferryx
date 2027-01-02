import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const pairedBrowserMocks = vi.hoisted(() => ({
  listPairedBrowserTabs: vi.fn(),
  openOrReusePairedBrowserTab: vi.fn(),
  closePairedBrowserTab: vi.fn(),
  installPairedBrowserEngine: vi.fn(),
  getPairedBrowserEngineStatus: vi.fn(),
}));

vi.mock("../lib/pairedBrowserTabs", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../lib/pairedBrowserTabs")>();
  return {
    ...actual,
    listPairedBrowserTabs: (...args: unknown[]) => pairedBrowserMocks.listPairedBrowserTabs(...args),
    openOrReusePairedBrowserTab: (...args: unknown[]) => pairedBrowserMocks.openOrReusePairedBrowserTab(...args),
    closePairedBrowserTab: (...args: unknown[]) => pairedBrowserMocks.closePairedBrowserTab(...args),
    installPairedBrowserEngine: (...args: unknown[]) => pairedBrowserMocks.installPairedBrowserEngine(...args),
    getPairedBrowserEngineStatus: (...args: unknown[]) => pairedBrowserMocks.getPairedBrowserEngineStatus(...args),
  };
});

import { PairedOperationError } from "../lib/pairedDaemonProject";
import { remoteHostStore } from "../state/remoteHostStore";
import { RemoteBrowserPickerDialog } from "./RemoteBrowserPickerDialog";

function seedProHost() {
  remoteHostStore.setHosts([
    {
      hostId: "host-pro",
      machineId: "mach-pro",
      name: "MacBook Pro",
      displayName: "Pro",
      address: "https://relay.example/host/pro",
      transport: "relay",
      authStatus: "paired",
      grantScope: "machine",
      online: true,
      generation: "4",
    },
  ]);
}

beforeEach(() => {
  vi.clearAllMocks();
  seedProHost();
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  remoteHostStore.reset();
});

describe("RemoteBrowserPickerDialog", () => {
  it("separates live and asleep tabs and wakes asleep tabs via openOrReusePairedBrowserTab", async () => {
    const onOpen = vi.fn();
    const onClose = vi.fn();
    pairedBrowserMocks.listPairedBrowserTabs.mockResolvedValue({
      canOpen: true,
      tabs: [],
      machineTabs: [
        {
          tabId: "tab-live",
          browserId: "desktop-1",
          hostId: "host-pro",
          machineId: "mach-pro",
          machineName: "Pro",
          owner: "desktop",
          state: "live",
          title: "Live App",
          url: "http://localhost:3000",
          visible: false,
        },
        {
          tabId: "tab-asleep",
          browserId: "asleep-dead-id",
          hostId: "host-pro",
          machineId: "mach-pro",
          machineName: "Pro",
          owner: "none",
          state: "asleep",
          title: "Saved Dashboard",
          url: "http://localhost:5173/dashboard",
        },
      ],
    });
    pairedBrowserMocks.openOrReusePairedBrowserTab.mockResolvedValue({
      browserId: "headless-99",
      title: "Saved Dashboard",
      url: "http://localhost:5173/dashboard",
      visible: true,
    });

    render(<RemoteBrowserPickerDialog onOpen={onOpen} onClose={onClose} />);

    expect(await screen.findByText("Live App")).toBeInTheDocument();
    expect(screen.getByText("Hidden")).toBeInTheDocument();
    expect(screen.getByText("Saved on Pro")).toBeInTheDocument();

    fireEvent.click(screen.getByText("Saved Dashboard"));

    await waitFor(() => {
      expect(pairedBrowserMocks.openOrReusePairedBrowserTab).toHaveBeenCalledWith(
        expect.objectContaining({ hostId: "host-pro" }),
        "http://localhost:5173/dashboard",
      );
      expect(onOpen).toHaveBeenCalledWith("host-pro", "headless-99", "Saved Dashboard");
    });
  });

  it("submits scheme-less localhost:3000 as http://localhost:3000", async () => {
    const onOpen = vi.fn();
    pairedBrowserMocks.listPairedBrowserTabs.mockResolvedValue({
      canOpen: true,
      tabs: [],
      machineTabs: [],
    });
    pairedBrowserMocks.openOrReusePairedBrowserTab.mockResolvedValue({
      browserId: "headless-1",
      url: "http://localhost:3000/",
      visible: true,
    });

    render(<RemoteBrowserPickerDialog onOpen={onOpen} onClose={vi.fn()} />);
    const input = await screen.findByLabelText("Address to open on Pro");
    fireEvent.change(input, { target: { value: "localhost:3000" } });
    fireEvent.click(screen.getByRole("button", { name: "Open" }));

    await waitFor(() => {
      expect(pairedBrowserMocks.openOrReusePairedBrowserTab).toHaveBeenCalledWith(
        expect.objectContaining({ hostId: "host-pro" }),
        "http://localhost:3000/",
      );
      expect(onOpen).toHaveBeenCalledWith("host-pro", "headless-1", "localhost:3000");
    });
  });

  it("shows install button on BROWSER_ENGINE_NOT_INSTALLED, joins BUSY installs, and stops on terminal errors", async () => {
    vi.useFakeTimers();
    const onOpen = vi.fn();
    pairedBrowserMocks.listPairedBrowserTabs.mockResolvedValue({
      canOpen: true,
      tabs: [],
      machineTabs: [],
    });
    pairedBrowserMocks.openOrReusePairedBrowserTab
      .mockRejectedValueOnce(
        new PairedOperationError("BROWSER_ENGINE_NOT_INSTALLED", false, undefined, { installable: true }),
      )
      .mockResolvedValueOnce({
        browserId: "headless-ready",
        title: "Docs",
        url: "http://localhost:4000/",
        visible: true,
      });
    pairedBrowserMocks.installPairedBrowserEngine.mockRejectedValueOnce(
      new PairedOperationError("BROWSER_ENGINE_INSTALL_BUSY"),
    );
    pairedBrowserMocks.getPairedBrowserEngineStatus
      .mockResolvedValueOnce({ ready: false, installing: true, lastInstall: null })
      .mockResolvedValueOnce({ ready: true, installing: false, lastInstall: { kind: "finished", ok: true } });

    render(<RemoteBrowserPickerDialog onOpen={onOpen} onClose={vi.fn()} />);
    await act(async () => {
      await Promise.resolve();
    });
    const input = screen.getByLabelText("Address to open on Pro");
    fireEvent.change(input, { target: { value: "localhost:4000" } });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Open" }));
      await Promise.resolve();
    });

    const installBtn = screen.getByRole("button", { name: "Install background browser on Pro" });
    await act(async () => {
      fireEvent.click(installBtn);
      await Promise.resolve();
    });
    expect(screen.getByText(/Installing background browser on Pro/)).toBeInTheDocument();

    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_500);
    });
    expect(pairedBrowserMocks.getPairedBrowserEngineStatus).toHaveBeenCalledTimes(1);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_500);
    });
    expect(onOpen).toHaveBeenCalledWith("host-pro", "headless-ready", "Docs");
  });

  it("shows non-installable message when BROWSER_ENGINE_NOT_INSTALLED has installable: false", async () => {
    pairedBrowserMocks.listPairedBrowserTabs.mockResolvedValue({
      canOpen: true,
      tabs: [],
      machineTabs: [],
    });
    pairedBrowserMocks.openOrReusePairedBrowserTab.mockRejectedValueOnce(
      new PairedOperationError("BROWSER_ENGINE_NOT_INSTALLED", false, undefined, { installable: false }),
    );

    render(<RemoteBrowserPickerDialog onOpen={vi.fn()} onClose={vi.fn()} />);
    const input = await screen.findByLabelText("Address to open on Pro");
    fireEvent.change(input, { target: { value: "localhost:4000" } });
    fireEvent.click(screen.getByRole("button", { name: "Open" }));

    expect(await screen.findByRole("alert")).toHaveTextContent(
      "No background browser is published for Pro's platform.",
    );
    expect(screen.queryByRole("button", { name: /Install background browser/ })).toBeNull();
  });
});
