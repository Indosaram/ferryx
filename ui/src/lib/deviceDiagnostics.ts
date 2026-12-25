/**
 * Redacted device diagnostics ring (connection and transport events only).
 *
 * Privacy is enforced by schema, not by scrubbing: an event is a closed set of kinds and typed
 * fields, every string is a short identifier matching a strict pattern, and any other key is
 * dropped. Screen text, transcripts, URLs, query strings, fragments, tokens, pairing codes and host paths
 * therefore cannot be represented at all. The ring keeps at most 512 events and 256 KiB of
 * serialized UTF-8, dropping the oldest first, and is uploaded only inside the paired
 * end-to-end channel.
 */
import type { SchemaCompatibility } from "./scopedContracts";

export const DEVICE_DIAGNOSTIC_KINDS = [
  "route_race_start",
  "route_race_winner",
  "route_race_fail",
  "tunnel_open",
  "tunnel_close",
  "tunnel_resume_probe",
  "schema_gate",
  "attach_dial",
  "attach_backoff",
  "replay_gap",
  "input_reset",
  "stalled_read",
  "mutation_failed",
] as const;
export type DeviceDiagnosticKind = (typeof DEVICE_DIAGNOSTIC_KINDS)[number];

export const DIAGNOSTIC_ROUTES = ["lan", "tailscale", "mdns", "relay", "direct", "none"] as const;
export type DiagnosticRoute = (typeof DIAGNOSTIC_ROUTES)[number];

const SCHEMA_VERDICTS: readonly SchemaCompatibility[] = ["exact", "compatibleSkew", "incompatible"];

export interface DeviceDiagnosticEvent {
  readonly kind: DeviceDiagnosticKind;
  readonly atMs: number;
  readonly code?: string;
  readonly route?: DiagnosticRoute;
  readonly durationMs?: number;
  readonly attempt?: number;
  readonly status?: number;
  readonly schema?: SchemaCompatibility;
  readonly read?: string;
}

export const MAX_DIAGNOSTIC_EVENTS = 512;
export const MAX_DIAGNOSTIC_BYTES = 256 * 1024;
export const DIAGNOSTICS_UPLOAD_INTERVAL_MS = 30_000;
export const DEVICE_LOGS_PATH = "/api/v1/device-logs";
export const DEVICE_DIAGNOSTICS_STORAGE_KEY = "ferryx.remote.deviceDiagnostics:v1";
/** `"false"` turns recording off; anything else (including absence) leaves it on. */
export const DEVICE_DIAGNOSTICS_ENABLED_STORAGE_KEY = "ferryx.remote.deviceDiagnostics.enabled";

// Upper-case error codes only (`MACHINE_OFFLINE`), so no prose, URL or token fits.
const CODE_PATTERN = /^[A-Z][A-Z0-9_]{0,63}$/;
// Lower-camel read names (`accountWorktrees`, `sidebar.section`).
const READ_PATTERN = /^[a-z][A-Za-z0-9_.-]{0,47}$/;
// A run of six digits is how a pairing code would leak into an identifier; refuse it outright.
const PIN_LIKE = /\d{6}/;
const MAX_DURATION_MS = 86_400_000;

type DiagnosticsStorage = Pick<Storage, "getItem" | "setItem" | "removeItem">;

function isKind(value: unknown): value is DeviceDiagnosticKind {
  return typeof value === "string" && (DEVICE_DIAGNOSTIC_KINDS as readonly string[]).includes(value);
}

function boundedInt(value: unknown, max: number): number | undefined {
  return typeof value === "number" && Number.isInteger(value) && value >= 0 && value <= max ? value : undefined;
}

function identifier(value: unknown, pattern: RegExp): string | undefined {
  return typeof value === "string" && pattern.test(value) && !PIN_LIKE.test(value) ? value : undefined;
}

/** The allowlisted projection of `raw`, or `null` when it is not a known event at all. */
export function sanitizeDiagnosticEvent(raw: unknown): DeviceDiagnosticEvent | null {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return null;
  const input = raw as Record<string, unknown>;
  if (!isKind(input.kind)) return null;
  const atMs = input.atMs;
  if (typeof atMs !== "number" || !Number.isFinite(atMs) || atMs < 0) return null;
  const code = identifier(input.code, CODE_PATTERN);
  const route = typeof input.route === "string" && (DIAGNOSTIC_ROUTES as readonly string[]).includes(input.route)
    ? input.route as DiagnosticRoute
    : undefined;
  const durationMs = boundedInt(input.durationMs, MAX_DURATION_MS);
  const attempt = boundedInt(input.attempt, 1_000);
  const status = boundedInt(input.status, 599);
  const schema = typeof input.schema === "string" && (SCHEMA_VERDICTS as readonly string[]).includes(input.schema)
    ? input.schema as SchemaCompatibility
    : undefined;
  const read = identifier(input.read, READ_PATTERN);
  return {
    kind: input.kind,
    atMs: Math.floor(atMs),
    ...(code === undefined ? {} : { code }),
    ...(route === undefined ? {} : { route }),
    ...(durationMs === undefined ? {} : { durationMs }),
    ...(attempt === undefined ? {} : { attempt }),
    ...(status === undefined ? {} : { status }),
    ...(schema === undefined ? {} : { schema }),
    ...(read === undefined ? {} : { read }),
  };
}

const encoder = new TextEncoder();

function eventBytes(event: DeviceDiagnosticEvent): number {
  return encoder.encode(JSON.stringify(event)).length;
}

export function serializedDiagnosticsBytes(events: readonly DeviceDiagnosticEvent[]): number {
  return encoder.encode(JSON.stringify(events)).length;
}

export interface DeviceDiagnosticsRing {
  /** Records an allowlisted projection of `raw`; false when it is not a known event or recording is off. */
  record(raw: unknown): boolean;
  snapshot(): readonly DeviceDiagnosticEvent[];
  byteSize(): number;
  /** Drops exactly these events (an upload that landed), keeping anything recorded since. */
  acknowledge(events: readonly DeviceDiagnosticEvent[]): void;
  clear(): void;
}

export interface DeviceDiagnosticsRingOptions {
  readonly storage?: DiagnosticsStorage | null;
  readonly maxEvents?: number;
  readonly maxBytes?: number;
}

function defaultStorage(): DiagnosticsStorage | null {
  return typeof localStorage === "undefined" ? null : localStorage;
}

export function createDeviceDiagnosticsRing(options: DeviceDiagnosticsRingOptions = {}): DeviceDiagnosticsRing {
  const storage = options.storage === undefined ? defaultStorage() : options.storage;
  const maxEvents = options.maxEvents ?? MAX_DIAGNOSTIC_EVENTS;
  const maxBytes = options.maxBytes ?? MAX_DIAGNOSTIC_BYTES;
  let events: DeviceDiagnosticEvent[] = [];
  let sizes: number[] = [];
  // `[]` costs 2 bytes; every event after the first adds a comma.
  let bytes = 2;

  const enabled = () => {
    try {
      return storage?.getItem(DEVICE_DIAGNOSTICS_ENABLED_STORAGE_KEY) !== "false";
    } catch {
      return true;
    }
  };

  const persist = () => {
    try {
      if (events.length === 0) storage?.removeItem(DEVICE_DIAGNOSTICS_STORAGE_KEY);
      else storage?.setItem(DEVICE_DIAGNOSTICS_STORAGE_KEY, JSON.stringify(events));
    } catch {
      // A full or blocked storage keeps the in-memory ring; diagnostics never break the app.
    }
  };

  const append = (event: DeviceDiagnosticEvent) => {
    const size = eventBytes(event);
    events.push(event);
    sizes.push(size);
    bytes += size + (events.length > 1 ? 1 : 0);
    while (events.length > maxEvents || (bytes > maxBytes && events.length > 0)) {
      const dropped = sizes.shift() ?? 0;
      events.shift();
      bytes -= dropped + (events.length > 0 ? 1 : 0);
    }
  };

  const reset = (next: DeviceDiagnosticEvent[]) => {
    events = [];
    sizes = [];
    bytes = 2;
    for (const event of next) append(event);
  };

  try {
    const stored: unknown = JSON.parse(storage?.getItem(DEVICE_DIAGNOSTICS_STORAGE_KEY) ?? "[]");
    if (Array.isArray(stored)) {
      reset(stored.map(sanitizeDiagnosticEvent).filter((event): event is DeviceDiagnosticEvent => event !== null));
    }
  } catch {
    reset([]);
  }

  return {
    record(raw) {
      if (!enabled()) return false;
      const event = sanitizeDiagnosticEvent(raw);
      if (event === null) return false;
      append(event);
      persist();
      return true;
    },
    snapshot: () => events.slice(),
    byteSize: () => bytes,
    acknowledge(sent) {
      const delivered = new Set(sent);
      reset(events.filter((event) => !delivered.has(event)));
      persist();
    },
    clear() {
      reset([]);
      persist();
    },
  };
}

let sharedRing: DeviceDiagnosticsRing | null = null;

export function deviceDiagnosticsRing(): DeviceDiagnosticsRing {
  sharedRing ??= createDeviceDiagnosticsRing();
  return sharedRing;
}

export function recordDeviceDiagnostic(
  kind: DeviceDiagnosticKind,
  fields: Omit<DeviceDiagnosticEvent, "kind" | "atMs"> = {},
  now: () => number = Date.now,
): void {
  deviceDiagnosticsRing().record({ ...fields, kind, atMs: now() });
}

export type DiagnosticsFlushResult = "sent" | "empty" | "throttled" | "failed";

export interface DiagnosticsUploader {
  /** Uploads the ring once, at most every 30 s; only a 2xx answer drops the uploaded events. */
  flush(): Promise<DiagnosticsFlushResult>;
}

export function createDiagnosticsUploader(options: {
  readonly ring: DeviceDiagnosticsRing;
  /** Sends the JSON body inside the paired end-to-end channel; never plaintext relay HTTP. */
  readonly send: (body: string) => Promise<{ readonly status: number }>;
  readonly now?: () => number;
  readonly intervalMs?: number;
}): DiagnosticsUploader {
  const now = options.now ?? Date.now;
  const intervalMs = options.intervalMs ?? DIAGNOSTICS_UPLOAD_INTERVAL_MS;
  let lastAttemptAt: number | null = null;
  let inFlight = false;
  return {
    async flush() {
      if (inFlight) return "throttled";
      if (lastAttemptAt !== null && now() - lastAttemptAt < intervalMs) return "throttled";
      const batch = options.ring.snapshot();
      if (batch.length === 0) return "empty";
      lastAttemptAt = now();
      inFlight = true;
      try {
        const response = await options.send(JSON.stringify({ schema: 1, events: batch }));
        if (response.status < 200 || response.status >= 300) return "failed";
        options.ring.acknowledge(batch);
        return "sent";
      } catch {
        return "failed";
      } finally {
        inFlight = false;
      }
    },
  };
}
