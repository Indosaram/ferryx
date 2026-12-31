import type { ExitReason } from "./types";

const SIGNAL_NAMES: Readonly<Record<number, string>> = {
  1: "SIGHUP",
  2: "SIGINT",
  3: "SIGQUIT",
  4: "SIGILL",
  6: "SIGABRT",
  8: "SIGFPE",
  9: "SIGKILL",
  11: "SIGSEGV",
  13: "SIGPIPE",
  15: "SIGTERM",
};

/** Zero is left out. A Windows fault code arrives as a negative number and is known by its hex form. */
function codeSuffix(exitCode: number | null | undefined): string {
  if (exitCode == null || exitCode === 0) return "";
  return ` (code ${exitCode < 0 ? `0x${(exitCode >>> 0).toString(16).toUpperCase()}` : exitCode})`;
}

/**
 * Why the process of a pane ended. A process that was ended rather than returning has no exit code
 * of its own, so its reason stands without one.
 */
export function exitReasonCopy(
  subject: "Shell" | "Terminal process",
  reason: ExitReason | null | undefined,
  exitCode: number | null | undefined,
): string {
  switch (reason?.kind) {
    case "normalExit":
      return `${subject} exited on its own${codeSuffix(exitCode)}`;
    case "userClosed":
      return `${subject} was closed`;
    case "signalled": {
      const name = SIGNAL_NAMES[reason.signal];
      return `${subject} was killed by ${name ? `${name} (signal ${reason.signal})` : `signal ${reason.signal}`}`;
    }
    case "oomKilled":
      return `${subject} was killed: out of memory`;
    case "handover":
      return `${subject} exited after a Ferryx update, exit status lost${codeSuffix(exitCode)}`;
    case "crashed":
      return `${subject} crashed${codeSuffix(exitCode)}`;
    default:
      return `${subject} exited, reason unknown${codeSuffix(exitCode)}`;
  }
}
