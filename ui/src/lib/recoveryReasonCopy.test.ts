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

  it("hides unknown code-like tokens behind a generic sentence and preserves plain sentences", () => {
    expect(recoveryReasonCopy("SOME_FUTURE_ERROR_CODE")).toBe("Recovery stopped for an unexpected reason.");
    expect(recoveryReasonCode("SOME_FUTURE_ERROR_CODE")).toBe("SOME_FUTURE_ERROR_CODE");
    expect(recoveryReasonCopy("Owner daemon unavailable")).toBe("Owner daemon unavailable");
    expect(recoveryReasonCode("Owner daemon unavailable")).toBeNull();
  });

  it("turns SSH route codes into plain copy and keeps every other spawn message", () => {
    for (const code of ["SSH_DAEMON_NOT_INSTALLED", "SSH_DAEMON_UPGRADE_REQUIRED", "SSH_DAEMON_NOT_RUNNING"]) {
      const reason = spawnFailureReason({ code, message: code });
      expect(reason).not.toContain(code);
      expect(recoveryReasonCopy(reason)).toBe(reason);
    }
    const outdated = spawnFailureReason({
      code: "SSH_DAEMON_UPGRADE_REQUIRED",
      message: "raw",
      details: { runningVersion: "2026.1216.1", installedVersion: "2026.1217.1" },
    });
    expect(outdated).toContain("2026.1216.1");
    expect(outdated).toContain("2026.1217.1");
    expect(spawnFailureReason({ code: "IO_ERROR", message: "Disk full" })).toBe("Disk full");
    for (const message of ["", "IO_ERROR"]) expect(spawnFailureReason({ code: "IO_ERROR", message })).toBe("Something went wrong. Try again.");
  });

  it("explains a failed Ferryx install by its stage, and by the installer's error otherwise", () => {
    const reason = (details: Record<string, unknown>) =>
      spawnFailureReason({ code: "SSH_NODE_INSTALL_FAILED", message: "raw", details });
    const staged = ["release", "transport", "download", "service", "verify"].map((stage) => reason({ stage }));
    expect(new Set(staged).size).toBe(staged.length);
    expect(staged).not.toContain("raw");
    expect(reason({ stage: "install", stderrTail: "progress\nError: no space left\n    hint" })).toContain("no space left");
    expect(reason({ stage: "install", exitCode: 126, stderrTail: "/home/ann/.token: refused\n" })).toBe("Ferryx couldn't be installed on this machine.");
    expect(reason({ stage: "install", stderrTail: "" })).not.toContain("raw");
  });

  it("names the machine that did not answer and never prints a code", () => {
    const copy = (code: string, message = code, details?: Record<string, unknown>) =>
      projectConnectFailureCopy({ code, message, details }, "Studio");
    const silent = copy("TIMEOUT");
    expect(silent).toContain("Studio");
    expect(copy("HOST_UNAVAILABLE")).toBe(silent);
    expect(copy("IO_ERROR", "SSH operation timed out", { stage: "environment", executor: "sh" })).toBe(silent);
    const ssh = (stderr: string) => copy("IO_ERROR", `SSH command failed (exit 255): ${stderr}`,
      { stage: "environment", exitCode: 255, stderr });
    expect(ssh("ssh: connect to host studio port 22: Connection refused")).toBe(silent);
    expect(ssh("dev@studio: Permission denied (publickey).")).toContain("Permission denied");
    expect(copy("PROJECT_NOT_FOUND", "Studio has no such project.")).toBe("Studio has no such project.");
    for (const code of ["TIMEOUT", "UNAUTHORIZED", "SOME_FUTURE_ERROR_CODE"]) expect(copy(code)).not.toContain(code);
  });

  it("formats outage durations compactly", () => {
    expect(formatOutageDuration(900)).toBe("0s");
    expect(formatOutageDuration(12_000)).toBe("12s");
    expect(formatOutageDuration(125_000)).toBe("2m");
    expect(formatOutageDuration(3_900_000)).toBe("1h 5m");
  });
});
