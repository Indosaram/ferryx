import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { BrowserEngineGroup } from "./BrowserEngineGroup";

const engine = vi.hoisted(() => ({
  getBrowserEngineStatus: vi.fn(),
  checkBrowserEngineUpdate: vi.fn(),
  installBrowserEngine: vi.fn(),
  installBrowserEngineBundledFirst: vi.fn(),
  rollbackBrowserEngine: vi.fn(),
}));
const paths = vi.hoisted(() => ({ getBrowserEnginePaths: vi.fn() }));
const events = vi.hoisted(() => ({ listen: vi.fn() }));

vi.mock("../../lib/browserTauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../lib/browserTauri")>()),
  ...engine,
}));
vi.mock("../../lib/browserExtensions", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../lib/browserExtensions")>()),
  ...paths,
}));
vi.mock("@tauri-apps/api/event", () => events);

const PINNED = "156.2.0-ferryx.2";
const OLDER = "156.2.0-ferryx.1";

function state(): string | null {
  return screen.getByTestId("browser-engine-state").getAttribute("data-state");
}

describe("BrowserEngineGroup", () => {
  beforeEach(() => {
    vi.resetAllMocks();
    paths.getBrowserEnginePaths.mockResolvedValue({ installDir: "/data/engine", profilesDir: "/data/profiles" });
    events.listen.mockResolvedValue(() => undefined);
  });
  afterEach(cleanup);

  it("renders nothing where no engine is published", async () => {
    engine.getBrowserEngineStatus.mockResolvedValue({ state: "unsupported" });
    const { container } = render(<BrowserEngineGroup />);
    await vi.waitFor(() => expect(engine.getBrowserEngineStatus).toHaveBeenCalled());
    await vi.waitFor(() => expect(container).toBeEmptyDOMElement());
  });

  it("shows the bundled version with no download prompt, no remove button, and reaches no network on load", async () => {
    engine.getBrowserEngineStatus.mockResolvedValue({ state: "installed", version: PINNED, previous: null });
    const { container } = render(<BrowserEngineGroup />);
    expect(container.querySelector("#browser-engine")).not.toBeNull();
    await vi.waitFor(() => expect(state()).toBe("installed"));
    expect(screen.getByTestId("browser-engine-state")).toHaveTextContent(PINNED);
    expect(screen.queryByRole("button", { name: /Remove/i })).toBeNull();
    expect(screen.queryByTestId("browser-engine-action")).toBeNull();
    expect(screen.queryByText(/^Download$/)).toBeNull();
    expect(screen.getByTestId("browser-engine-update-state")).toHaveTextContent("Not checked");
    expect(screen.getByTestId("browser-engine-platform")).toHaveTextContent("active for all browser tabs");
    expect(await screen.findByTestId("browser-engine-location")).toHaveTextContent("/data/engine");
    expect(engine.checkBrowserEngineUpdate).not.toHaveBeenCalled();
    expect(engine.installBrowserEngine).not.toHaveBeenCalled();
    expect(engine.installBrowserEngineBundledFirst).not.toHaveBeenCalled();
  });

  it("restores the bundled engine when missing and hides the action button once installed", async () => {
    engine.getBrowserEngineStatus.mockResolvedValue({ state: "notInstalled" });
    let finish: (value: unknown) => void = () => undefined;
    engine.installBrowserEngineBundledFirst.mockReturnValue(
      new Promise((resolve) => {
        finish = resolve;
      }),
    );
    render(<BrowserEngineGroup />);
    const action = await screen.findByTestId("browser-engine-action");
    await vi.waitFor(() => expect(action).toBeEnabled());
    expect(action).toHaveTextContent("Install");
    fireEvent.click(action);
    await vi.waitFor(() => expect(state()).toBe("installing"));
    await act(async () => finish({ state: "installed", version: PINNED }));
    await vi.waitFor(() => expect(state()).toBe("installed"));
    expect(screen.queryByTestId("browser-engine-action")).toBeNull();
    expect(screen.queryByRole("button", { name: /Remove/i })).toBeNull();
    expect(engine.installBrowserEngineBundledFirst).toHaveBeenCalledTimes(1);
    expect(engine.installBrowserEngine).not.toHaveBeenCalled();
  });

  it("checks the manifest only when asked and reports an engine that is up to date", async () => {
    engine.getBrowserEngineStatus.mockResolvedValue({ state: "installed", version: PINNED, previous: null });
    engine.checkBrowserEngineUpdate.mockResolvedValue({ latest: PINNED, available: false });
    render(<BrowserEngineGroup />);
    fireEvent.click(await screen.findByTestId("browser-engine-check-update"));
    await vi.waitFor(() => expect(screen.getByTestId("browser-engine-update-state")).toHaveTextContent(`Up to date (${PINNED})`));
    expect(engine.checkBrowserEngineUpdate).toHaveBeenCalledTimes(1);
    expect(screen.queryByTestId("browser-engine-update")).toBeNull();
  });

  it("installs the published engine when the check offers one, then reports it up to date", async () => {
    engine.getBrowserEngineStatus.mockResolvedValue({ state: "installed", version: OLDER, previous: PINNED });
    engine.checkBrowserEngineUpdate.mockResolvedValue({ latest: PINNED, available: true });
    engine.installBrowserEngine.mockResolvedValue({ state: "installed", version: PINNED, previous: OLDER });
    render(<BrowserEngineGroup />);
    fireEvent.click(await screen.findByTestId("browser-engine-check-update"));
    const update = await screen.findByTestId("browser-engine-update");
    expect(update).toHaveTextContent(PINNED);
    fireEvent.click(update);
    await vi.waitFor(() => expect(screen.getByTestId("browser-engine-state")).toHaveTextContent(PINNED));
    expect(engine.installBrowserEngine).toHaveBeenCalledTimes(1);
    expect(engine.installBrowserEngineBundledFirst).not.toHaveBeenCalled();
    expect(screen.getByTestId("browser-engine-update-state")).toHaveTextContent("Up to date");
    expect(screen.getByTestId("browser-engine-rollback")).toHaveTextContent(OLDER);
  });

  it("names a failed update check and retries the check", async () => {
    engine.getBrowserEngineStatus.mockResolvedValue({ state: "installed", version: PINNED, previous: null });
    engine.checkBrowserEngineUpdate
      .mockRejectedValueOnce({ code: "BROWSER_ENGINE_INSTALL_FAILED", message: "offline", details: { reason: "network" } })
      .mockResolvedValueOnce({ latest: PINNED, available: false });
    render(<BrowserEngineGroup />);
    fireEvent.click(await screen.findByTestId("browser-engine-check-update"));
    expect(await screen.findByTestId("browser-engine-failure")).toHaveAttribute("data-reason", "network");
    expect(state()).toBe("installed");
    fireEvent.click(screen.getByTestId("browser-engine-retry"));
    await vi.waitFor(() => expect(screen.getByTestId("browser-engine-update-state")).toHaveTextContent("Up to date"));
    expect(engine.checkBrowserEngineUpdate).toHaveBeenCalledTimes(2);
    expect(screen.queryByTestId("browser-engine-failure")).toBeNull();
  });

  it("hides the install location when the paths command fails", async () => {
    engine.getBrowserEngineStatus.mockResolvedValue({ state: "installed", version: "1.0.0" });
    paths.getBrowserEnginePaths.mockRejectedValue({ code: "IO_ERROR", message: "nope" });
    render(<BrowserEngineGroup />);
    await vi.waitFor(() => expect(state()).toBe("installed"));
    await vi.waitFor(() => expect(paths.getBrowserEnginePaths).toHaveBeenCalled());
    expect(screen.queryByTestId("browser-engine-location")).toBeNull();
  });

  async function startUpdate(): Promise<void> {
    engine.getBrowserEngineStatus.mockResolvedValue({ state: "installed", version: OLDER, previous: null });
    engine.checkBrowserEngineUpdate.mockResolvedValue({ latest: PINNED, available: true });
    render(<BrowserEngineGroup />);
    fireEvent.click(await screen.findByTestId("browser-engine-check-update"));
    fireEvent.click(await screen.findByTestId("browser-engine-update"));
  }

  it("shows an indeterminate bar while an update downloads and the percentage once progress arrives", async () => {
    engine.installBrowserEngine.mockReturnValue(new Promise(() => undefined));
    let emit: (payload: { receivedBytes: number; totalBytes: number | null }) => void = () => undefined;
    events.listen.mockImplementation(async (_name: string, handler: (event: { payload: unknown }) => void) => {
      emit = (payload) => handler({ payload });
      return () => undefined;
    });
    await startUpdate();
    const bar = await screen.findByRole("progressbar");
    expect(bar).not.toHaveAttribute("aria-valuenow");
    expect(state()).toBe("downloading");
    await vi.waitFor(() => expect(events.listen).toHaveBeenCalledWith("browser_engine_install_progress", expect.any(Function)));
    act(() => emit({ receivedBytes: 50, totalBytes: 200 }));
    expect(screen.getByRole("progressbar")).toHaveAttribute("aria-valuenow", "25");
    expect(screen.getByTestId("browser-engine-percent")).toHaveTextContent("25");
  });

  it("switches to installing once the whole update has arrived, then to installed when the install resolves", async () => {
    let finish: (value: unknown) => void = () => undefined;
    engine.installBrowserEngine.mockReturnValue(
      new Promise((resolve) => {
        finish = resolve;
      }),
    );
    let emit: (payload: { receivedBytes: number; totalBytes: number | null }) => void = () => undefined;
    events.listen.mockImplementation(async (_name: string, handler: (event: { payload: unknown }) => void) => {
      emit = (payload) => handler({ payload });
      return () => undefined;
    });
    await startUpdate();
    await vi.waitFor(() => expect(events.listen).toHaveBeenCalledWith("browser_engine_install_progress", expect.any(Function)));
    act(() => emit({ receivedBytes: 150, totalBytes: 200 }));
    expect(state()).toBe("downloading");
    act(() => emit({ receivedBytes: 200, totalBytes: 200 }));
    expect(state()).toBe("installing");
    expect(screen.getByRole("progressbar")).not.toHaveAttribute("aria-valuenow");
    expect(screen.queryByTestId("browser-engine-percent")).toBeNull();
    await act(async () => finish({ state: "installed", version: PINNED, previous: OLDER }));
    await vi.waitFor(() => expect(state()).toBe("installed"));
    expect(screen.queryByTestId("browser-engine-progress")).toBeNull();
  });

  it("shows a plain sentence on failure with details behind Details and retry re-runs the install", async () => {
    engine.getBrowserEngineStatus.mockResolvedValue({ state: "notInstalled" });
    engine.installBrowserEngineBundledFirst
      .mockRejectedValueOnce({ code: "IO_ERROR", message: "disk full", details: {} })
      .mockResolvedValueOnce({ state: "installed", version: "1.0.0" });
    render(<BrowserEngineGroup />);
    const action = await screen.findByTestId("browser-engine-action");
    await vi.waitFor(() => expect(action).toBeEnabled());
    fireEvent.click(action);
    const alert = await screen.findByRole("alert");
    expect(alert).toBeInTheDocument();
    expect(screen.getByTestId("browser-engine-error-message").querySelector("span")).toHaveTextContent(
      "Couldn't write the engine to disk.",
    );
    expect(screen.getByTestId("error-detail")).toHaveTextContent("IO_ERROR: disk full");
    expect(screen.queryByTestId("browser-engine-error-code")).toBeNull();
    expect(state()).toBe("notInstalled");
    fireEvent.click(screen.getByTestId("browser-engine-retry"));
    await vi.waitFor(() => expect(state()).toBe("installed"));
    expect(engine.installBrowserEngineBundledFirst).toHaveBeenCalledTimes(2);
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("falls back to a mapped sentence when the structured message is empty", async () => {
    engine.getBrowserEngineStatus.mockResolvedValue({ state: "notInstalled" });
    engine.installBrowserEngineBundledFirst.mockRejectedValue({ code: "UNSUPPORTED_CAPABILITY", message: "" });
    render(<BrowserEngineGroup />);
    const action = await screen.findByTestId("browser-engine-action");
    await vi.waitFor(() => expect(action).toBeEnabled());
    fireEvent.click(action);
    const msg = await screen.findByTestId("browser-engine-error-message");
    expect(msg.querySelector("span")).toHaveTextContent("No engine is published for this platform yet.");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("UNSUPPORTED_CAPABILITY");
  });

  it("names a typed install failure and retries it", async () => {
    engine.getBrowserEngineStatus.mockResolvedValue({ state: "notInstalled" });
    engine.installBrowserEngineBundledFirst
      .mockRejectedValueOnce({
        code: "BROWSER_ENGINE_INSTALL_FAILED",
        message: "the engine manifest signature is not valid for this build",
        details: { reason: "badSignature" },
      })
      .mockResolvedValueOnce({ state: "installed", version: "156.2.0-ferryx.1", previous: null });
    render(<BrowserEngineGroup />);
    const action = await screen.findByTestId("browser-engine-action");
    await vi.waitFor(() => expect(action).toBeEnabled());
    fireEvent.click(action);
    const failure = await screen.findByTestId("browser-engine-failure");
    expect(failure).toHaveAttribute("data-reason", "badSignature");
    fireEvent.click(screen.getByTestId("browser-engine-retry"));
    await vi.waitFor(() => expect(state()).toBe("installed"));
    expect(screen.queryByTestId("browser-engine-action")).toBeNull();
    expect(engine.installBrowserEngineBundledFirst).toHaveBeenCalledTimes(2);
    expect(screen.queryByTestId("browser-engine-failure")).toBeNull();
  });

  it("rolls back to the kept engine", async () => {
    engine.getBrowserEngineStatus.mockResolvedValue({ state: "installed", version: "156.2.0-ferryx.2", previous: "156.2.0-ferryx.1" });
    engine.rollbackBrowserEngine.mockResolvedValue({ state: "installed", version: "156.2.0-ferryx.1", previous: "156.2.0-ferryx.2" });
    render(<BrowserEngineGroup />);
    const rollback = await screen.findByTestId("browser-engine-rollback");
    expect(rollback).toHaveTextContent("156.2.0-ferryx.1");
    fireEvent.click(rollback);
    await vi.waitFor(() => expect(screen.getByTestId("browser-engine-rollback")).toHaveTextContent("156.2.0-ferryx.2"));
    expect(engine.rollbackBrowserEngine).toHaveBeenCalledTimes(1);
  });

  it("offers no rollback without a kept engine", async () => {
    engine.getBrowserEngineStatus.mockResolvedValue({ state: "installed", version: "156.2.0-ferryx.1", previous: null });
    render(<BrowserEngineGroup />);
    await vi.waitFor(() => expect(state()).toBe("installed"));
    expect(screen.queryByRole("button", { name: /Remove/i })).toBeNull();
    expect(screen.queryByTestId("browser-engine-rollback")).toBeNull();
  });

  it("shows Wayland status and keeps update check when the installed engine cannot run in this session", async () => {
    engine.getBrowserEngineStatus.mockResolvedValue({
      state: "installed",
      version: "156.2.0-ferryx.1",
      inactive: "wayland-session",
    });
    render(<BrowserEngineGroup />);
    await vi.waitFor(() => expect(state()).toBe("installed"));
    expect(screen.queryByRole("button", { name: /Remove/i })).toBeNull();
    expect(screen.getByText(/GDK_BACKEND=x11/)).toBeInTheDocument();
    expect(screen.getByTestId("browser-engine-platform")).toHaveTextContent("not used in this session");
    expect(screen.getByTestId("browser-engine-check-update")).toBeEnabled();
  });

  it("names the typed cause when a Wayland compositor cannot show off-screen tabs", async () => {
    engine.getBrowserEngineStatus.mockResolvedValue({
      state: "installed",
      version: "156.2.0-ferryx.1",
      inactive: "wayland-session",
      inactiveDetail: "no-wp-viewporter",
    });
    render(<BrowserEngineGroup />);
    expect(await screen.findByText(/does not offer wp_viewporter/)).toBeInTheDocument();
  });

  it("shows Unavailable instead of staying stuck on Checking when initial status load fails", async () => {
    engine.getBrowserEngineStatus.mockRejectedValueOnce({ code: "IO_ERROR", message: "status read failed" });
    render(<BrowserEngineGroup />);
    expect(await screen.findByTestId("browser-engine-failure")).toBeInTheDocument();
    expect(state()).toBe("error");
    expect(screen.getByTestId("browser-engine-state")).toHaveTextContent("Unavailable");
    expect(screen.getByTestId("browser-engine-platform")).toHaveTextContent("unavailable");
  });
});
