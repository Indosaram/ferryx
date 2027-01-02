import type { SocketLike } from "../../connection/types";

export type FrameMetadata = {
  imageWidth: number;
  imageHeight: number;
  streamId: number;
  browserInstanceId: string;
  desktopEpoch: string;
  documentGeneration: string;
  viewportRevision: string;
  captureRect: { x: number; y: number; width: number; height: number };
};
export type Frame = { format: "jpeg" | "png"; seq: number; metadata: FrameMetadata; imageBytes: Uint8Array };
export type Hello = { browserInstanceId: string; desktopEpoch: string; supportedCommands: string[] };
export type PageState = {
  url?: string;
  title?: string;
  documentGeneration: string;
  loading: boolean;
  paused: boolean;
  pauseReason?: string | null;
  snapshotId?: string;
  mapRevision?: string;
};
type Off = () => void;
export class BrowserClient {
  constructor(socket: SocketLike);
  waitForHello(): Promise<Hello>;
  subscribe(options: { format: "jpeg" | "png"; quality: number; maxEdge?: number }): Promise<{ streamId: number; subscriptionId: string }>;
  ackFrame(streamId: number, seq: number): void;
  heartbeat(): Promise<unknown>;
  pause(browserId: string, streamId: number): void;
  resume(browserId: string, streamId: number): void;
  onError(listener: (error: unknown) => void): Off;
  onFrame(listener: (frame: Frame) => void): Off;
  onState(listener: (state: PageState) => void): Off;
  onClose(listener: () => void): Off;
  close(): Promise<void>;
}

export type PointClick = {
  u: number;
  v: number;
  streamId: number;
  sequenceNumber: number;
  documentGeneration: string;
  viewportRevision: string;
  browserInstanceId: string;
};
/** Throws when the frame has no usable geometry. */
export function buildPointClickParams(input: { u: number; v: number; frame: Frame }): PointClick;
export function reconcileMapRevision(revision: string | null | undefined): string | null | undefined;

/** What the request functions below use of a fetch answer. */
export type HostAnswer = { ok: boolean; status: number; text(): Promise<string>; json(): Promise<unknown> };
export type HostRequest = (path: string, init?: { method?: string; headers?: Record<string, string>; body?: string }) => Promise<HostAnswer>;
export class BrowserRouteError extends Error {
  readonly code: string;
  readonly status: number;
  readonly details: unknown;
  constructor(code: string, message: string, status: number, details?: unknown);
}
export type Tab = { browserId: string; title?: string; url?: string };
export function canOpenBrowserView(connected: boolean, openTabs: number, capabilities: readonly string[] | undefined): boolean;
export function isHeadlessBrowserId(browserId: string): boolean;
export function normalizeTabUrl(input: string): string;
export function openHeadlessTab(request: HostRequest, url: string): Promise<Tab>;
export function closeHeadlessTab(request: HostRequest, browserId: string): Promise<void>;
export function installBrowserEngine(request: HostRequest): Promise<{ installed: boolean; started: boolean }>;
export type InstallFinished = { kind: "finished"; ok: true } | { kind: "finished"; ok: false; code: string; message: string; reason: string | null };
export type InstallFrame = { kind: "progress"; receivedBytes: number; totalBytes: number } | InstallFinished;
export function parseEngineInstallFrame(frame: unknown): InstallFrame | null;
export function getEngineInstallStatus(request: HostRequest): Promise<{ ready: boolean; installing: boolean; lastInstall: InstallFinished | null }>;

export type Handoff = {
  requestId: string;
  browserId: string;
  status: "idle" | "pending" | "completed" | "cancelled";
  reason?: string;
  title?: string;
  url?: string;
};
export function supportsBrowserHandoff(capabilities: readonly string[] | undefined): boolean;
export function parseBrowserHandoffFrame(frame: unknown): Handoff | null;
export function getBrowserHandoffStatus(request: HostRequest, browserId: string, capabilities?: readonly string[]): Promise<Handoff>;
export function doneBrowserHandoff(request: HostRequest, browserId: string, outcome?: "complete" | "cancel"): Promise<Handoff>;

export type RemoteInput =
  | { command: "insertText"; text: string }
  | { command: "keypress"; key: string; repeat: number }
  | { command: "scroll"; u: number; v: number; deltaX: number; deltaY: number };
export type RemoteInputQueue = { push(input: RemoteInput): void; run(task: () => Promise<unknown>): Promise<void> };
export function createRemoteInputQueue(send: (input: RemoteInput) => Promise<unknown>, onError: (error: unknown) => void): RemoteInputQueue;

export type DriverState = "viewing" | "claiming" | "driving" | "occupied" | "revoked";
export type DriverOptions = {
  client: BrowserClient | null;
  browserId: string;
  subscriptionId: string | null;
  browserInstanceId: string | null;
  desktopEpoch: string | null;
  documentGeneration: string | null;
  viewportRevision: string | null;
  snapshotId?: string | null;
  mapRevision?: string | null;
};
export type Driver = {
  driverState: DriverState;
  claim(): Promise<void>;
  release(): Promise<void>;
  navigate(url: string): Promise<unknown>;
  back(): Promise<unknown>;
  forward(): Promise<unknown>;
  reload(): Promise<unknown>;
  show(): Promise<unknown>;
  click(point: PointClick): Promise<unknown>;
  fill(reference: string, text: string): Promise<unknown>;
  keypress(key: string): Promise<unknown>;
  input(input: RemoteInput): Promise<unknown>;
};
export function useRemoteBrowserDriver(options: DriverOptions): Driver;
