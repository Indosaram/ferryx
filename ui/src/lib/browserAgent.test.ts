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
});
