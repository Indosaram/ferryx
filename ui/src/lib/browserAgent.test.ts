// @vitest-environment node
import { invoke } from "@tauri-apps/api/core";
import { afterEach, describe, expect, it, vi } from "vitest";

import { resolveBrowserAgentApproval } from "./browserAgent";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

afterEach(() => vi.resetAllMocks());

describe("browserAgent bindings", () => {
  it("sends a session approval as the resolution the backend parses", async () => {
    vi.mocked(invoke).mockResolvedValue(undefined);
    await resolveBrowserAgentApproval("a1", "approveForSession");
    expect(invoke).toHaveBeenCalledWith("cmd_browser_agent_resolve", {
      approvalId: "a1",
      resolution: "approveForSession",
    });
  });

  it("settles an answer to an approval that is no longer open so its card can close", async () => {
    vi.mocked(invoke).mockRejectedValue({ code: "BROWSER_APPROVAL_CLOSED", message: "this approval request is no longer open" });
    await expect(resolveBrowserAgentApproval("gone", "deny")).resolves.toBeUndefined();
    await expect(resolveBrowserAgentApproval("gone", "approveOnce")).resolves.toBeUndefined();
  });

  it("still rejects every other failure", async () => {
    vi.mocked(invoke).mockRejectedValue({ code: "BROWSER_FORBIDDEN", message: "only a focus or tab-activate approval can be kept for the session" });
    await expect(resolveBrowserAgentApproval("a1", "approveForSession")).rejects.toMatchObject({ code: "BROWSER_FORBIDDEN" });
  });
});
