import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  getSshInstallState,
  SSH_INSTALL_POLL_MS,
  sshInstallTitle,
  useSshInstallPhase,
  type SshInstallState,
} from "./sshInstallProgress";

const invokeMock = vi.fn();

vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => invokeMock(...args),
  isTauri: () => true,
}));

describe("SSH install progress", () => {
  beforeEach(() => {
    invokeMock.mockReset();
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("asks cmd_ssh_helper_update_state for the workspace's host", async () => {
    const state: SshInstallState = { hostId: "host-1", phase: "installing" };
    invokeMock.mockResolvedValueOnce(state);
    await expect(getSshInstallState("ssh:ws-1")).resolves.toEqual(state);
    expect(invokeMock).toHaveBeenCalledWith("cmd_ssh_helper_update_state", { workspaceId: "ssh:ws-1" });
  });

  it("titles each phase as Installing Ferryx and nothing otherwise", () => {
    expect(sshInstallTitle("installing")).toBe("Installing Ferryx...");
    expect(sshInstallTitle("starting")).toBe("Installing Ferryx: starting its service...");
    expect(sshInstallTitle(null)).toBeNull();
  });

  it("follows the daemon's phase while the pane spawns and clears when the install ends", async () => {
    invokeMock
      .mockResolvedValueOnce({ hostId: "host-1", phase: "installing" })
      .mockResolvedValueOnce({ hostId: "host-1", phase: "starting" })
      .mockResolvedValueOnce({ hostId: "host-1" });
    const { result } = renderHook(() => useSshInstallPhase("ssh:ws-1", true));
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(result.current).toBe("installing");
    await act(async () => {
      await vi.advanceTimersByTimeAsync(SSH_INSTALL_POLL_MS);
    });
    expect(result.current).toBe("starting");
    await act(async () => {
      await vi.advanceTimersByTimeAsync(SSH_INSTALL_POLL_MS);
    });
    expect(result.current).toBeNull();
    expect(invokeMock).toHaveBeenCalledTimes(3);
  });

  it("reads a failed poll as no install", async () => {
    invokeMock.mockRejectedValueOnce({ code: "INTERNAL", message: "old daemon" });
    const { result } = renderHook(() => useSshInstallPhase("ssh:ws-1", true));
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(result.current).toBeNull();
  });

  it("never polls for a pane that is not spawning, and stops when spawning ends", async () => {
    const { rerender, result } = renderHook(({ active }) => useSshInstallPhase("ssh:ws-1", active), {
      initialProps: { active: false },
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(SSH_INSTALL_POLL_MS * 3);
    });
    expect(invokeMock).not.toHaveBeenCalled();

    invokeMock.mockResolvedValue({ hostId: "host-1", phase: "installing" });
    rerender({ active: true });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(result.current).toBe("installing");

    rerender({ active: false });
    const calls = invokeMock.mock.calls.length;
    await act(async () => {
      await vi.advanceTimersByTimeAsync(SSH_INSTALL_POLL_MS * 3);
    });
    expect(invokeMock).toHaveBeenCalledTimes(calls);
    expect(result.current).toBeNull();
  });
});
