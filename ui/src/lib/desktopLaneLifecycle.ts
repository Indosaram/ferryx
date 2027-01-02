import { invoke } from "@tauri-apps/api/core";
import {
  httpLaneLifecycleTransport,
  isLaneLifecycleModel,
  LaneLifecycleError,
  setLaneLifecycleTransport,
  type LaneLifecycleModel,
  type LaneLifecycleTransport,
  type LaneLifecycleView,
} from "./sidebarPersistence";

async function request<T>(operation: string, body: unknown, fallback: () => Promise<T>): Promise<T> {
  const reply = await invoke<{ status: number; value: T & { error?: string; code?: string } } | null>(
    "cmd_lane_lifecycle",
    { operation, body },
  );
  if (reply === null) {
    try {
      return await fallback();
    } catch (error) {
      if (error instanceof LaneLifecycleError) {
        throw new LaneLifecycleError(error.message, {
          status: error.status,
          code: error.code,
          fromHttpFallback: true,
        });
      }
      throw error;
    }
  }
  if (reply.status < 200 || reply.status >= 300) {
    throw new LaneLifecycleError(reply.value?.error ?? `Lane lifecycle ${operation}: ${reply.status}`, {
      status: reply.status,
      ...(typeof reply.value?.code === "string" ? { code: reply.value.code } : {}),
    });
  }
  return reply.value;
}

const http = httpLaneLifecycleTransport();
export const desktopLaneLifecycleTransport: LaneLifecycleTransport = {
  read: () => request<LaneLifecycleModel>("read", {}, () => http.read()),
  reconcileIdentities: (rows) => request<LaneLifecycleModel>("identities", rows, () => http.reconcileIdentities!(rows)),
  write: async (body) => (await request<{ row: LaneLifecycleView }>("apply", body, async () => ({ row: await http.write(body) }))).row,
  writePinTabs: (body) => request<LaneLifecycleView>("pin-tabs", body, () => http.writePinTabs(body)),
  importOrder: async (order) => (await request<{ imported: boolean }>("import", { order }, async () => ({ imported: await http.importOrder(order) }))).imported,
  reorder: async (workspaceId, identifiers) => {
    const answer = await request<unknown>("order", { workspaceId, identifiers }, () => http.reorder(workspaceId, identifiers));
    return isLaneLifecycleModel(answer) ? answer : undefined;
  },
};

/** Must run before App mounts: the webview is not served by the hub's HTTP origin. */
export function installDesktopLaneLifecycleTransport(): void {
  setLaneLifecycleTransport(desktopLaneLifecycleTransport);
}
