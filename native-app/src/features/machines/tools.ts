// The tools of one computer, over its own connection.
import type { LiveConnection, RequestOptions } from "../../connection/types";
import { ConnectionError } from "../../connection/faults";
import { jsonOf, recordOf } from "./agents";

export type Resources = {
  processor: number | null;
  cores: number | null;
  memoryUsed: number | null;
  memoryTotal: number | null;
  diskFree: number | null;
  diskTotal: number | null;
  uptimeSeconds: number | null;
};

export type AgentAccount = { id: string; provider: string; label: string; enabled: boolean };

/** What an answered triage can be undone with. */
export type TriageUndo = { sessionId: string; expectedEpisode: string; expectedRevision: number };

const numberOf = (value: unknown): number | null => (typeof value === "number" && Number.isFinite(value) && value >= 0 ? value : null);
const textOf = (value: unknown): string | null => (typeof value === "string" && value !== "" ? value : null);
const posted = (body: unknown): RequestOptions => ({ method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) });

/** `current` is read at each call: the connection to the chosen computer may be another one by then. */
export function createMachineTools(current: () => Pick<LiveConnection, "fetch"> | null) {
  async function ask(path: string, init?: RequestOptions) {
    const connection = current();
    if (!connection) throw new ConnectionError("MACHINE_OFFLINE", "no connection to the computer");
    const response = await connection.fetch(path, init);
    const body = jsonOf(response);
    if (response.status >= 200 && response.status < 300) return body;
    const code = textOf(body?.code) ?? textOf(recordOf(body?.error)?.code) ?? (response.status === 404 ? "UNSUPPORTED" : `HTTP_${response.status}`);
    throw new ConnectionError(code, `${path} was refused`, response.status);
  }

  return {
    async resources(): Promise<Resources> {
      const data = await ask("/api/v1/resources");
      if (!data) throw new ConnectionError("INVALID_RESPONSE", "the resources are malformed");
      return {
        processor: numberOf(data.cpuUtilization),
        cores: numberOf(data.cpuCount),
        memoryUsed: numberOf(data.memoryUsedBytes),
        memoryTotal: numberOf(data.memoryTotalBytes),
        diskFree: numberOf(data.diskFreeBytes),
        diskTotal: numberOf(data.diskTotalBytes),
        uptimeSeconds: numberOf(data.uptimeSeconds),
      };
    },

    async accounts(): Promise<AgentAccount[]> {
      const profiles = (await ask("/api/v1/agent-accounts"))?.profiles;
      if (!Array.isArray(profiles)) return [];
      return profiles.flatMap((row: unknown) => {
        const { id, provider, label, enabled } = recordOf(row) ?? {};
        const known = textOf(id);
        return known ? [{ id: known, provider: textOf(provider) ?? "", label: textOf(label) ?? known, enabled: enabled === true }] : [];
      });
    },

    async setAccount(accountId: string, enabled: boolean): Promise<void> {
      await ask("/api/v1/agent-accounts/toggle", posted({ accountId, enabled }));
    },

    /** Marks a session as done, snoozed or open. Null when the computer names nothing to undo. */
    async triage(body: Readonly<Record<string, unknown>>): Promise<TriageUndo | null> {
      const session = recordOf((await ask("/api/v1/agent-control/team/triage", posted(body)))?.session);
      const triage = recordOf(session?.triage);
      const [sessionId, expectedEpisode, expectedRevision] = [textOf(session?.sessionId), textOf(triage?.episode), numberOf(triage?.triageRevision)];
      return sessionId && expectedEpisode && expectedRevision !== null && body.state !== "open" ? { sessionId, expectedEpisode, expectedRevision } : null;
    },
  };
}
