// Crash and hang capture: off until the user turns it on, kept on the phone only. A report holds
// code locations (exception types, stack frames, signal), never messages, so no prompt, terminal
// text, mail or token can be in it. Turning it off deletes the stored reports.
import { requireNativeModule } from "expo";

export type CrashReport = {
  kind: "java" | "js" | "exception" | "native" | "hang" | "anr" | "metric";
  time: number;
  appVersion: string;
  build: string;
  os: string;
  device: string;
  thread?: "main" | "other";
  signal?: string;
  exceptions?: { type: string; frames: string[] }[];
  frames?: string[];
  jsFrames?: string[];
  callStackTree?: unknown;
};

type FerryxCrash = {
  setEnabled(enabled: boolean): void;
  isEnabled(): boolean;
  listReports(): Promise<string[]>;
  clearReports(): void;
};

const native = () => requireNativeModule<FerryxCrash>("FerryxCrash");

export const setCrashReportingEnabled = (enabled: boolean): void => native().setEnabled(enabled);
export const isCrashReportingEnabled = (): boolean => native().isEnabled();
export const clearCrashReports = (): void => native().clearReports();
export const listCrashReports = async (): Promise<CrashReport[]> =>
  (await native().listReports()).map(report => JSON.parse(report) as CrashReport);
