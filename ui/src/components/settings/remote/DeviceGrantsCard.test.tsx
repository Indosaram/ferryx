import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

const listRemoteGrants = vi.fn();
const approveRemoteGrant = vi.fn(() => Promise.resolve());
const revokeRemoteGrant = vi.fn(() => Promise.resolve());

vi.mock("../../../lib/tauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../lib/tauri")>()),
  listRemoteGrants: () => listRemoteGrants(),
  approveRemoteGrant: (...args: unknown[]) => approveRemoteGrant(...(args as [])),
  revokeRemoteGrant: (...args: unknown[]) => revokeRemoteGrant(...(args as [])),
}));

const { DeviceGrantsCard } = await import("./DeviceGrantsCard");

const phone = {
  deviceId: "d1",
  deviceName: "Phone",
  granted: true,
  machine: true,
  restricted: true,
  allowedWorkspaces: ["ws-a"],
  requestedWorkspaceId: "ws-b",
};

describe("DeviceGrantsCard", () => {
  afterEach(() => {
    cleanup();
    vi.clearAllMocks();
  });

  it("approves a request on top of what the device already had", async () => {
    listRemoteGrants.mockResolvedValue([phone]);
    render(<DeviceGrantsCard devices={[]} />);

    fireEvent.click(await screen.findByRole("button", { name: "Approve request from Phone" }));

    await waitFor(() => expect(listRemoteGrants).toHaveBeenCalledTimes(2));
    expect(approveRemoteGrant).toHaveBeenCalledWith("d1", ["ws-a", "ws-b"], []);
  });

  it("removes access", async () => {
    listRemoteGrants.mockResolvedValue([phone]);
    render(<DeviceGrantsCard devices={[]} />);

    fireEvent.click(await screen.findByRole("button", { name: "Remove terminal access for Phone" }));

    await waitFor(() => expect(revokeRemoteGrant).toHaveBeenCalledWith("d1"));
  });
});
