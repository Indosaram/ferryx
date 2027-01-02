import { invoke } from "@tauri-apps/api/core";

export interface CronPreset {
  readonly id: string;
  readonly name: string;
  readonly description: string;
  readonly category: string;
  readonly default_schedule: string;
  readonly prompt_template: string;
  readonly one_shot: boolean;
}

export interface CronPresetsResponse {
  readonly version?: number;
  readonly items?: readonly CronPreset[];
  readonly presets?: readonly CronPreset[];
}

export interface CronJobPayload {
  readonly prompt?: string;
  readonly preset_id?: string;
  readonly preset_version?: number;
  readonly preset_name?: string;
  readonly preset_category?: string;
  readonly one_shot?: boolean;
  readonly model?: string;
  readonly model_override?: string | null;
  readonly timezone?: string;
  readonly last_status?: string;
  readonly last_run_at?: string;
  readonly last_error?: string;
  readonly [key: string]: unknown;
}

export interface CronJob {
  readonly id: string;
  readonly session_key: string | null;
  readonly expression: string;
  readonly model: string | null;
  readonly model_override: string | null;
  readonly payload: CronJobPayload | null;
  readonly enabled: boolean;
  readonly next_run_at: string | null;
  readonly created_at: string;
  readonly updated_at: string;
  readonly error: string | null;
}

export interface CronJobsResponse {
  readonly items?: readonly CronJob[];
  readonly jobs?: readonly CronJob[];
}

export interface CronRun {
  readonly id: string;
  readonly run_id: string;
  readonly job_id: string;
  readonly lease_expires_at: string | null;
  readonly started_at: string;
  readonly completed_at: string | null;
  readonly status: string;
  readonly attempt: number;
  readonly error: string | null;
  readonly owner_pid: number | null;
}

export interface CronRunsResponse {
  readonly items?: readonly CronRun[];
  readonly runs?: readonly CronRun[];
}

export interface InstallCronPresetInput {
  readonly schedule?: string;
  readonly prompt?: string;
  readonly session_key?: string;
  readonly model?: string;
  readonly timezone?: string;
  readonly enabled?: boolean;
  readonly dedupe?: boolean;
}

export interface InstallCronPresetResponse {
  readonly created: boolean;
  readonly deduped: boolean;
  readonly preset_id: string;
  readonly job: CronJob;
}

export interface CreateCronJobInput {
  readonly id?: string;
  readonly expression: string;
  readonly payload: CronJobPayload;
  readonly session_key?: string;
  readonly enabled?: boolean;
}

export interface UpdateCronJobInput {
  readonly expression?: string;
  readonly payload?: CronJobPayload;
  readonly session_key?: string;
  readonly enabled?: boolean;
}

export interface TriggerCronJobResponse {
  readonly id: string;
  readonly next_run_at: string;
}

export interface ListCronRunsQuery {
  readonly jobId?: string;
  readonly status?: string;
  readonly limit?: number;
}

export type HubCronMethod = "GET" | "POST" | "PUT" | "DELETE";

export interface HubCronIpcReply<T = unknown> {
  readonly status: number;
  readonly value: T;
}

export interface CronClient {
  listPresets(): Promise<CronPreset[]>;
  installPreset(presetId: string, input?: InstallCronPresetInput): Promise<InstallCronPresetResponse>;
  listJobs(): Promise<CronJob[]>;
  createJob(input: CreateCronJobInput): Promise<CronJob>;
  updateJob(jobId: string, input: UpdateCronJobInput): Promise<CronJob>;
  pauseJob(jobId: string): Promise<CronJob>;
  resumeJob(jobId: string): Promise<CronJob>;
  triggerJob(jobId: string): Promise<TriggerCronJobResponse>;
  deleteJob(jobId: string): Promise<void>;
  listRuns(query?: ListCronRunsQuery): Promise<CronRun[]>;
}

/**
 * True when running inside the Tauri desktop shell where hub HTTP requests must
 * proxy through `cmd_hub_cron` rather than same-origin `fetch`.
 */
export function isTauriDesktopRuntime(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

/**
 * Encodes a cron path segment while keeping `:` literal because `preset:<id>` job IDs
 * use colons and `src-tauri/src/ipc/supervisor.rs` allow-lists `[A-Za-z0-9-_:.]`.
 */
function encodeCronSegment(segment: string): string {
  return encodeURIComponent(segment).replace(/%3A/gi, ":");
}

function extractErrorMessage(value: unknown, method: HubCronMethod, path: string, status: number): string {
  if (typeof value === "object" && value !== null) {
    const record = value as { error?: unknown; message?: unknown };
    if (typeof record.error === "string" && record.error.trim()) return record.error.trim();
    if (typeof record.message === "string" && record.message.trim()) return record.message.trim();
  }
  if (typeof value === "string" && value.trim()) {
    return value.trim();
  }
  return `Cron ${method} ${path} failed (${status})`;
}

/** One hub cron request over some transport, answering the hub's HTTP status and decoded body. */
export type HubCronSend = (method: HubCronMethod, path: string, body?: unknown) => Promise<HubCronIpcReply>;

/** This app's own transport: the desktop IPC proxy, else same-origin `fetch`. */
const sendHubCron: HubCronSend = async (method, path, body) => {
  if (isTauriDesktopRuntime()) {
    const payload = body === undefined ? { method, path } : { method, path, body };
    const reply = await invoke<HubCronIpcReply>("cmd_hub_cron", payload);
    if (!reply || typeof reply.status !== "number") {
      throw new Error(`Invalid hub cron IPC response for ${method} ${path}`);
    }
    return reply;
  }

  const init: RequestInit = { method };
  if (body !== undefined) {
    init.headers = { "Content-Type": "application/json" };
    init.body = JSON.stringify(body);
  }
  const response = await fetch(path, init);
  if (response.status === 204) {
    return { status: response.status, value: undefined };
  }
  const text = await response.text();
  let parsed: unknown = null;
  if (text.length > 0) {
    try {
      parsed = JSON.parse(text);
    } catch {
      parsed = text;
    }
  }
  return { status: response.status, value: parsed };
};

export function createCronClient(send: HubCronSend = sendHubCron): CronClient {
  async function requestHubCron<T>(method: HubCronMethod, path: string, body?: unknown): Promise<T> {
    const reply = await send(method, path, body);
    if (reply.status < 200 || reply.status >= 300) {
      const error = new Error(extractErrorMessage(reply.value, method, path, reply.status)) as Error & {
        status?: number;
        code?: string;
      };
      error.status = reply.status;
      if (typeof reply.value === "object" && reply.value !== null) {
        const code = (reply.value as { code?: unknown }).code;
        if (typeof code === "string" && code.trim()) error.code = code.trim();
      }
      throw error;
    }
    return reply.value as T;
  }

  return {
    async listPresets(): Promise<CronPreset[]> {
      const data = await requestHubCron<CronPresetsResponse>("GET", "/api/cron/presets");
      return [...(data?.presets ?? data?.items ?? [])];
    },

    async installPreset(
      presetId: string,
      input: InstallCronPresetInput = {},
    ): Promise<InstallCronPresetResponse> {
      const path = `/api/cron/presets/${encodeCronSegment(presetId)}/install`;
      return requestHubCron<InstallCronPresetResponse>("POST", path, {
        dedupe: true,
        ...input,
      });
    },

    async listJobs(): Promise<CronJob[]> {
      const data = await requestHubCron<CronJobsResponse>("GET", "/api/cron/jobs");
      return [...(data?.jobs ?? data?.items ?? [])];
    },

    async createJob(input: CreateCronJobInput): Promise<CronJob> {
      return requestHubCron<CronJob>("POST", "/api/cron/jobs", input);
    },

    async updateJob(jobId: string, input: UpdateCronJobInput): Promise<CronJob> {
      const path = `/api/cron/jobs/${encodeCronSegment(jobId)}`;
      return requestHubCron<CronJob>("PUT", path, input);
    },

    async pauseJob(jobId: string): Promise<CronJob> {
      const path = `/api/cron/jobs/${encodeCronSegment(jobId)}/pause`;
      return requestHubCron<CronJob>("POST", path);
    },

    async resumeJob(jobId: string): Promise<CronJob> {
      const path = `/api/cron/jobs/${encodeCronSegment(jobId)}/resume`;
      return requestHubCron<CronJob>("POST", path);
    },

    async triggerJob(jobId: string): Promise<TriggerCronJobResponse> {
      const path = `/api/cron/jobs/${encodeCronSegment(jobId)}/trigger`;
      return requestHubCron<TriggerCronJobResponse>("POST", path);
    },

    async deleteJob(jobId: string): Promise<void> {
      const path = `/api/cron/jobs/${encodeCronSegment(jobId)}`;
      await requestHubCron<void>("DELETE", path);
    },

    async listRuns(query: ListCronRunsQuery = {}): Promise<CronRun[]> {
      const params = new URLSearchParams();
      if (query.jobId) params.set("job_id", query.jobId);
      if (query.status) params.set("status", query.status);
      if (typeof query.limit === "number") params.set("limit", String(query.limit));
      const qs = params.toString();
      const path = qs ? `/api/cron/runs?${qs}` : "/api/cron/runs";
      const data = await requestHubCron<CronRunsResponse>("GET", path);
      return [...(data?.runs ?? data?.items ?? [])];
    },
  };
}

export const cronClient: CronClient = createCronClient();
