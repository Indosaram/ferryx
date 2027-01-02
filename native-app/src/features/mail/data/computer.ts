// The mail of one of the person's computers, over the connection the app holds to it.
import type { HandOffAction } from "../../../../modules/ferryx-mail-background";
import type { Link } from "../../../connection/link";
import { createResumingSocket, type SocketPorts } from "../../../connection/sockets";
import type { LiveConnection, RequestOptions, ResponseLike } from "../../../connection/types";
import type { MailEvent } from "./events";
import { MailError, mailError } from "./errors";
import { attachmentName } from "./phone";
import { type MailSource, type MailStatus, typedCalls } from "./source";

/** A call that finds no connection waits this long for one. */
const CONNECT_MS = 15_000;
const json = { "Content-Type": "application/json" };

/** What a computer needs to watch a mailbox of this phone, from `selectAlertHost`. */
export type WatchRequest = { accountEmail: string; phoneAccountId: string; mailboxHandle: string; relayUrl: string; capability: string };

export interface ComputerMail extends MailSource {
  readonly kind: "computer";
  /** What this computer can do, such as SCHEDULE_HANDOFF_CAPABILITY. */
  capabilities(): Promise<ReadonlySet<string>>;
  /** Null when the computer took it, otherwise the code of its refusal. */
  watch(request: WatchRequest): Promise<string | null>;
  unwatch(mailboxHandle: string): Promise<void>;
  dispose(): void;
}

export type ComputerPorts = SocketPorts & {
  handOffBytes(bytes: Uint8Array, name: string, action: HandOffAction): Promise<boolean>;
};

const text = (body: Uint8Array) => new TextDecoder().decode(body);

function refusal({ status, body }: ResponseLike): MailError {
  let answer: Record<string, unknown> = {};
  try {
    const parsed = JSON.parse(text(body)) as Record<string, unknown> | null;
    answer = (typeof parsed?.error === "object" && parsed.error !== null ? parsed.error : parsed) as Record<string, unknown>;
  } catch {
    // A proxy answers with a page of its own.
  }
  const code = typeof answer?.code === "string" ? answer.code : status === 403 ? "MAIL_OWNER_ONLY" : status === 404 ? "MAIL_UNSUPPORTED" : "MAIL_UNAVAILABLE";
  return new MailError(code, typeof answer?.message === "string" ? answer.message : `HTTP ${status}`, { ...(answer?.details as object | undefined), status });
}

export function createComputerMail(id: string, link: Link, ports: ComputerPorts): ComputerMail {
  const listeners = new Set<(event: MailEvent) => void>();
  let opened = false;
  /** Calls that wait for the connection. */
  const waiting = new Set<() => void>();
  let disposed = false;
  const emit = (event: MailEvent) => {
    for (const listener of [...listeners]) listener(event);
  };

  const socket = createResumingSocket(
    link,
    {
      // Hearing the events must not open the mail of a computer that has it switched off.
      path: () => "/api/v1/mail/events?passive=true",
      readyOnOpen: true,
      onOpen() {
        // What happened while nobody was listening is read again.
        if (opened) emit({ kind: "accountsChanged", accountId: "" });
        opened = true;
      },
      onMessage(data) {
        let event: unknown;
        try {
          event = JSON.parse(typeof data === "string" ? data : text(data));
        } catch {
          return console.warn("[mail] an event of the computer was not understood");
        }
        if (typeof event === "object" && event !== null && "kind" in event && typeof event.kind === "string") emit(event as MailEvent);
      },
      onState() {},
      stopsWith: ({ status }) => (status === 403 ? "MAIL_OWNER_ONLY" : status === 404 ? "MAIL_UNSUPPORTED" : null),
      delayMs: (attempt) => Math.min(1_000 * 2 ** Math.min(attempt, 5), 30_000) * (1 - 0.2 * ports.random()),
    },
    ports,
  );

  function connected(): Promise<LiveConnection> {
    const gone = () => new MailError("MAIL_UNREACHABLE", "This computer's mail was closed");
    if (disposed) return Promise.reject(gone());
    const now = link.connection();
    if (now) return Promise.resolve(now);
    return new Promise((resolve, reject) => {
      const stop = link.subscribe(() => {
        const next = link.connection();
        if (!next) return;
        end();
        resolve(next);
      });
      const cancel = ports.clock.after(CONNECT_MS, () => {
        end();
        reject(new MailError("MAIL_UNREACHABLE", "The computer is not connected"));
      });
      const abandon = () => {
        end();
        reject(gone());
      };
      const end = () => {
        waiting.delete(abandon);
        stop();
        cancel();
      };
      waiting.add(abandon);
    });
  }

  async function ask(path: string, options?: RequestOptions): Promise<ResponseLike> {
    const connection = await connected();
    try {
      return await connection.fetch(path, options);
    } catch (error) {
      const { code, message } = mailError(error);
      throw new MailError(code === "UNKNOWN" ? "MAIL_UNAVAILABLE" : code, message);
    }
  }

  async function request(path: string, options?: RequestOptions): Promise<Uint8Array> {
    const answer = await ask(path, options);
    if (answer.status < 200 || answer.status >= 300) throw refusal(answer);
    return answer.body;
  }

  const download = (token: string, name?: string) =>
    request(`/api/v1/mail/attachments/download?token=${encodeURIComponent(token)}${name ? `&filename=${encodeURIComponent(name)}` : ""}`);

  return {
    id,
    kind: "computer",
    ...typedCalls(async (method, args) => {
      const body = text(await request("/api/v1/mail/call", { method: "POST", headers: json, body: JSON.stringify({ method, args }) }));
      const { value } = JSON.parse(body) as { value?: unknown };
      return value;
    }),
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    async status() {
      const { configured, opened: open } = JSON.parse(text(await request("/api/v1/mail/status"))) as Partial<MailStatus>;
      return { configured: configured === true, opened: open === true };
    },
    async handOff(token, action, filename) {
      const name = attachmentName(token, filename);
      return ports.handOffBytes(await download(token, name), name, action).catch((error: unknown) => {
        throw mailError(error);
      });
    },
    readAttachment: (token) => download(token),
    async capabilities() {
      const { capabilities } = JSON.parse(text(await request("/api/v1/capabilities"))) as { capabilities?: unknown };
      return new Set(Array.isArray(capabilities) ? capabilities.filter((name): name is string => typeof name === "string") : []);
    },
    async watch(wanted) {
      const answer = await ask("/api/v1/mail/watcher", { method: "PUT", headers: json, body: JSON.stringify(wanted) });
      if (answer.status >= 200 && answer.status < 300) return null;
      // A computer without the route is older than mail watching.
      return answer.status === 404 ? "MAIL_WATCHER_UNSUPPORTED" : refusal(answer).code;
    },
    async unwatch(mailboxHandle) {
      await request(`/api/v1/mail/watcher/${encodeURIComponent(mailboxHandle)}`, { method: "DELETE" });
    },
    dispose() {
      disposed = true;
      for (const abandon of [...waiting]) abandon();
      socket.close();
      listeners.clear();
    },
  };
}
