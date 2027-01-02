import { invoke } from "@tauri-apps/api/core";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { describeSyncErrorCode, describeVaultError, listVaultApprovals } from "./vault";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

// What the broker's `approvals.list` actually sends for an exec lease (keyferryx ApprovalInfo):
// the purpose carries the agent's own `interpreter` claim and the argv template, and
// `exec_details` carries the broker's hash and its own interpreter check.
const wireExec = {
  id: "ap-1",
  kind: {
    kind: "lease",
    item_id: "item-1",
    reason: "run it",
    purpose: {
      kind: "exec",
      program_path: "/bin/sh",
      interpreter: false,
      argv_template: [{ Literal: "-c" }, { Param: { name: "script", pattern: "[a-z]+" } }],
      env_name: "KEYFERRYX_SECRET",
    },
  },
  principal: "anonymous",
  item_id: "item-1",
  requested_ttl: 3600,
  requested_uses: 32,
  exec_details: {
    program_path: "/bin/sh",
    program_sha256: "0d7233119152bf4785f3ef148abcab615f4a4ae3ee8b2f1e72eed51c35212db3",
    argv_template: [{ Literal: "-c" }, { Param: { name: "script", pattern: "[a-z]+" } }],
    interpreter_warning: true,
  },
};

describe("listVaultApprovals", () => {
  beforeEach(() => {
    Object.defineProperty(window, "__TAURI_INTERNALS__", { value: {}, configurable: true });
  });
  afterEach(() => {
    delete (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
    vi.mocked(invoke).mockReset();
  });

  it("takes the interpreter warning, digest and argv from the broker's exec details", async () => {
    vi.mocked(invoke).mockResolvedValue([wireExec]);
    const [approval] = await listVaultApprovals();
    expect(approval.kind).toMatchObject({
      kind: "lease",
      purpose: {
        kind: "exec",
        programPath: "/bin/sh",
        interpreter: true,
        programSha256: "0d7233119152bf4785f3ef148abcab615f4a4ae3ee8b2f1e72eed51c35212db3",
        argv: ["-c", "{script}"],
      },
    });
  });
});

describe("describeVaultError & describeSyncErrorCode", () => {
  it("returns plain sentences by code without ever emitting CODE: message", () => {
    expect(describeVaultError({ code: "BROKER_UNAVAILABLE", message: "ipc socket closed" })).toBe(
      "The vault service is not available right now.",
    );
    expect(describeVaultError({ code: "PRESENCE_DENIED", message: "touch id cancelled" })).toBe(
      "Approval cancelled.",
    );
    const unknown = describeVaultError({ code: "SOME_NEW_BROKER_CODE", message: "raw trace" });
    expect(unknown).not.toContain("SOME_NEW_BROKER_CODE");
    expect(unknown).not.toContain("raw trace");
  });

  it("maps known and unknown sync error codes to plain sentences", () => {
    expect(describeSyncErrorCode("DEVICE_REMOVED")).toBe(
      "Sync stopped: this vault removed that machine's device.",
    );
    const unknown = describeSyncErrorCode("UNKNOWN_SYNC_CODE");
    expect(unknown).not.toContain("UNKNOWN_SYNC_CODE");
    expect(unknown).toContain("Couldn't sync");
  });
});
