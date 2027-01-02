// Requests to one computer, over the connection that is open now.
import { ConnectionError } from "../../connection/faults";
import type { LiveConnection } from "../../connection/types";
import { jsonOf, recordOf } from "../machines/agents";
import type { Ask } from "./shared";

export type Json = Record<string, unknown>;
export type Call = (path: string, init?: { readonly method?: "POST" | "PUT" | "DELETE"; readonly body?: object; readonly timeoutMs?: number }) => Promise<Json>;
export type Requests = {
  /** For the shared code, which reads the answer itself. */
  readonly ask: Ask;
  /** The answer as an object. A refusal is thrown as a ConnectionError with the computer's code and status. */
  readonly call: Call;
};

const opened = (connection: LiveConnection | null): LiveConnection => {
  if (!connection) throw new ConnectionError("MACHINE_OFFLINE", "The computer is not connected");
  return connection;
};

export function requestsOver(connection: () => LiveConnection | null): Requests {
  return {
    ask: async (path, init) => opened(connection()).fetch(path, init),
    async call(path, { method = "GET", body, timeoutMs } = {}) {
      const answer = await opened(connection()).fetch(path, {
        method,
        ...(body ? { headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) } : {}),
        ...(timeoutMs ? { timeoutMs } : {}),
      });
      const json = jsonOf(answer) ?? {};
      if (answer.status >= 200 && answer.status < 300) return json;
      const error = recordOf(json.error) ?? json;
      const details = recordOf(error.details);
      throw new ConnectionError(
        typeof error.code === "string" ? error.code : `HTTP_${answer.status}`,
        typeof error.message === "string" ? error.message : `The computer answered ${answer.status}`,
        answer.status,
        undefined,
        details ?? undefined,
      );
    },
  };
}
