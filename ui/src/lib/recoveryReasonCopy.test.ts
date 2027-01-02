// @vitest-environment node
import { describe, expect, it } from "vitest";
import { formatOutageDuration, projectConnectFailureCopy, recoveryReasonCode, recoveryReasonCopy, spawnFailureReason } from "./recoveryReasonCopy";

describe("recoveryReasonCopy", () => {
  it("maps known wire codes to readable sentences and exposes code only via recoveryReasonCode", () => {
    expect(recoveryReasonCopy("identity_conflict")).not.toContain("identity_conflict");
    expect(recoveryReasonCopy("PAIRED_HOST_UNAUTHORIZED")).not.toContain("PAIRED_HOST_UNAUTHORIZED");
    expect(recoveryReasonCode("PAIRED_HOST_UNAUTHORIZED")).toBe("PAIRED_HOST_UNAUTHORIZED");
    expect(recoveryReasonCopy("SESSION_NOT_FOUND")).not.toContain("SESSION_NOT_FOUND");
    expect(recoveryReasonCopy("STALE_EPOCH")).not.toContain("STALE_EPOCH");
    expect(recoveryReasonCopy("TIMEOUT")).not.toContain("TIMEOUT");
    expect(recoveryReasonCopy("TIMEOUT")).not.toBe("Recovery stopped for an unexpected reason.");
    expect(recoveryReasonCode("TIMEOUT")).toBe("TIMEOUT");
    expect(recoveryReasonCopy("HOST_UNAVAILABLE")).not.toBe("Recovery stopped for an unexpected reason.");
    expect(recoveryReasonCopy("OPERATION_OUTCOME_UNKNOWN")).not.toBe("Recovery stopped for an unexpected reason.");
  });

  it("hides unknown codes and raw backend messages behind a plain sentence", () => {
    expect(recoveryReasonCopy("SOME_FUTURE_ERROR_CODE")).toBe("Recovery stopped for an unexpected reason.");
    expect(recoveryReasonCode("SOME_FUTURE_ERROR_CODE")).toBe("SOME_FUTURE_ERROR_CODE");
    expect(recoveryReasonCopy("Owner daemon unavailable")).toBe("Recovery stopped for an unexpected reason.");
    expect(recoveryReasonCode("Owner daemon unavailable")).toBeNull();
  });

  it("turns SSH route codes into plain copy and never echoes raw spawn messages", () => {
    for (const code of ["SSH_DAEMON_NOT_INSTALLED", "SSH_DAEMON_UPGRADE_REQUIRED", "SSH_DAEMON_NOT_RUNNING"]) {
      const reason = spawnFailureReason({ code, message: code });
      expect(reason).not.toContain(code);
      expect(reason).not.toMatch(/daemon/i);
      expect(recoveryReasonCopy(reason)).toBe(reason);
    }
    const outdated = spawnFailureReason({
      code: "SSH_DAEMON_UPGRADE_REQUIRED",
      message: "raw",
      details: { runningVersion: "2026.1216.1", installedVersion: "2026.1217.1" },
    });
    expect(outdated).toContain("2026.1216.1");
    expect(outdated).toContain("2026.1217.1");
    expect(outdated).not.toMatch(/daemon/i);
    expect(spawnFailureReason({ code: "IO_ERROR", message: "Disk full" })).toBe("Something went wrong. Try again.");
    for (const message of ["", "IO_ERROR"]) expect(spawnFailureReason({ code: "IO_ERROR", message })).toBe("Something went wrong. Try again.");
  });

  it("explains a failed Ferryx install by its stage, and hides raw stderr otherwise", () => {
    const reason = (details: Record<string, unknown>) =>
      spawnFailureReason({ code: "SSH_NODE_INSTALL_FAILED", message: "raw", details });
    const staged = ["release", "transport", "download", "service", "verify"].map((stage) => reason({ stage }));
    expect(new Set(staged).size).toBe(staged.length);
    expect(staged).not.toContain("raw");
    expect(reason({ stage: "install", stderrTail: "progress\nError: no space left\n    hint" })).toBe("Ferryx couldn't be installed on that computer.");
    expect(reason({ stage: "install", exitCode: 126, stderrTail: "/home/ann/.token: refused\n" })).toBe("Ferryx couldn't be installed on that computer.");
    expect(reason({ stage: "install", stderrTail: "" })).not.toContain("raw");
  });

  it("names the machine that did not answer and never prints a code or raw error", () => {
    const copy = (code: string, message = code, details?: Record<string, unknown>) =>
      projectConnectFailureCopy({ code, message, details }, "Studio");
    const silent = copy("TIMEOUT");
    expect(silent).toContain("Studio");
    expect(copy("HOST_UNAVAILABLE")).toBe(silent);
    expect(copy("IO_ERROR", "SSH operation timed out", { stage: "environment", executor: "sh" })).toBe(silent);
    const ssh = (stderr: string) => copy("IO_ERROR", `SSH command failed (exit 255): ${stderr}`,
      { stage: "environment", exitCode: 255, stderr });
    expect(ssh("ssh: connect to host studio port 22: Connection refused")).toBe(silent);
    expect(ssh("dev@studio: Permission denied (publickey).")).toBe("Couldn't sign in to Studio. Check your SSH login settings and try again.");
    expect(copy("PROJECT_NOT_FOUND", "Studio has no such project.")).toBe("Ferryx couldn't open this project on Studio.");
    for (const code of ["TIMEOUT", "UNAUTHORIZED", "SOME_FUTURE_ERROR_CODE"]) expect(copy(code)).not.toContain(code);
  });

  it("formats outage durations compactly", () => {
    expect(formatOutageDuration(900)).toBe("0s");
    expect(formatOutageDuration(12_000)).toBe("12s");
    expect(formatOutageDuration(125_000)).toBe("2m");
    expect(formatOutageDuration(3_900_000)).toBe("1h 5m");
  });
});
