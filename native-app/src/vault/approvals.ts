// The requests that wait at one computer's vault, and this phone's answers to them.
import type { PhoneData } from "../../modules/ferryx-migration";
import type { ApprovalDecision, Approver, SignedApproval } from "../../modules/ferryx-secure";
import { ConnectionError } from "../connection/faults";
import type { AppStatePort, Clock, LiveConnection, RequestOptions } from "../connection/types";
import { jsonOf, recordOf } from "../features/machines/agents";
import { type Approval, type ItemDraft, itemText, type Listing, listingOf } from "./wire";

/** How often an open computer, or one with something waiting, is asked. */
export const POLL_MS = 4_000;
/** How often the other connected computers are. */
export const IDLE_POLL_MS = 30_000;
/** What the computer takes as the name of a phone. */
const MAX_LABEL = 80;

export type Secure = {
  createApprover(): Promise<Approver>;
  signApproval(decision: ApprovalDecision): Promise<SignedApproval>;
};

const codeOf = (error: unknown): unknown => (error as { code?: unknown } | null)?.code;

/** This phone's approver key. Only its public half is in the store, in the record of the previous app. */
export function createApproverKey(data: Pick<PhoneData, "preference" | "setPreference">, secure: Secure) {
  let making: Promise<Approver> | null = null;
  async function make(): Promise<Approver> {
    const made = await secure.createApprover();
    await data.setPreference("vaultApprover", made);
    return made;
  }
  return {
    /** Makes the key if there is none. Two computers that ask at once get the same one. */
    async ensure(): Promise<Approver> {
      return data.preference("vaultApprover") ?? (await (making ??= make().finally(() => (making = null))));
    },
    async sign(decision: ApprovalDecision): Promise<SignedApproval> {
      const used = data.preference("vaultApprover");
      try {
        return await secure.signApproval(decision);
      } catch (error) {
        // The system drops the key when the phone's biometrics change. A new one has to be accepted again.
        if (codeOf(error) === "SECRET_NOT_FOUND" && data.preference("vaultApprover")?.id === used?.id) await data.setPreference("vaultApprover", null);
        throw error;
      }
    },
  };
}
export type ApproverKey = ReturnType<typeof createApproverKey>;

export type ApprovalsPorts = {
  connection(): Pick<LiveConnection, "fetch"> | null;
  key: ApproverKey;
  /** The computer's name, which the system's prompt says. */
  hostLabel(): string;
  /** What the computer calls this phone when it asks its owner to accept it. */
  phoneLabel: string;
  clock: Clock;
  app: AppStatePort;
};

export type Choice = { ttlSeconds?: number; maxUses: number; interpreterApproved: boolean };
export type Approvals = ReturnType<typeof createApprovals>;

const posted = (body: unknown): RequestOptions => ({ method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) });

export function createApprovals({ connection, key, hostLabel, phoneLabel, clock, app }: ApprovalsPorts) {
  const listeners = new Set<() => void>();
  /** Answered here; a list that was read before the answer arrived can still name them. */
  const settled = new Set<string>();
  let listing: Listing | null = null;
  let shown = "";
  let reading: object | null = null;
  /** The connection whose computer has no vault for this phone. It is not asked again. */
  let without: object | null = null;

  const publish = (next: Listing | null) => {
    listing = next;
    for (const listener of [...listeners]) listener();
  };

  async function ask(path: string, init?: RequestOptions) {
    const now = connection();
    if (!now) throw new ConnectionError("MACHINE_OFFLINE", "no connection to the computer");
    const response = await now.fetch(path, init);
    const body = jsonOf(response);
    if (response.status >= 200 && response.status < 300) return body;
    const error = recordOf(body?.error) ?? body;
    throw new ConnectionError(typeof error?.code === "string" ? error.code : "BROKER_UNAVAILABLE", `${path} was refused`, response.status);
  }

  async function read(): Promise<void> {
    const from = connection();
    if (!from || reading === from || without === from || !app.visible()) return;
    reading = from;
    try {
      const body = await ask("/api/v1/vault/approvals");
      const next = listingOf(body);
      if (connection() !== from || !next) return;
      const text = JSON.stringify(body);
      if (text === shown && listing) return;
      shown = text;
      publish({ ...next, approvals: next.approvals.filter(({ id }) => !settled.has(id)) });
    } catch (error) {
      const { status } = error as { status?: number };
      if (connection() !== from || (status !== 403 && status !== 404)) return; // The next read tries again; the connection says itself when it is gone.
      without = from;
      publish(null);
    } finally {
      if (reading === from) reading = null;
    }
  }

  async function answer(approvalId: string, signed: { attestation: SignedApproval; item?: string } | null): Promise<void> {
    try {
      await ask("/api/v1/vault/approvals/answer", posted({ approvalId, ...signed }));
      settled.add(approvalId);
      if (listing) publish({ ...listing, approvals: listing.approvals.filter(({ id }) => id !== approvalId) });
    } finally {
      // Also after a refusal: the request can be gone, or the phone no longer accepted.
      void read();
    }
  }

  async function sign(approval: Pick<Approval, "id" | "text">, choice: Omit<ApprovalDecision, "approval" | "hostLabel">): Promise<SignedApproval> {
    const waiting = settled.has(approval.id) ? undefined : listing?.approvals.find(({ id }) => id === approval.id);
    if (!waiting || waiting.text !== approval.text) throw new ConnectionError("APPROVAL_NOT_FOUND", "the request is no longer waiting");
    return key.sign({ approval: approval.text, hostLabel: hostLabel(), ...choice });
  }

  return {
    listing: () => listing,
    subscribe(listener: () => void) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
    read,
    /** Reads now and every `ms`, while the app is on screen. */
    watch(ms: number): () => void {
      void read();
      const stops = [clock.every(ms, () => void read()), app.subscribe((visible) => visible && void read())];
      return () => stops.forEach((stop) => stop());
    },

    /** Signs with biometrics. `maxUses` above one lets the same agent repeat it that often. */
    async approve(approval: Pick<Approval, "id" | "text">, { ttlSeconds, maxUses, interpreterApproved }: Choice): Promise<void> {
      const grant = maxUses > 1 && ttlSeconds !== undefined ? { ttlSeconds, maxUses } : undefined;
      await answer(approval.id, { attestation: await sign(approval, { ...(ttlSeconds !== undefined ? { ttlSeconds } : {}), interpreterApproved, grant }) });
    },
    /** Needs no signature. */
    deny: ({ id }: Pick<Approval, "id">) => answer(id, null),
    /** Gives the vault the secret an agent needs, signed like an approval. */
    async fulfill(approval: Pick<Approval, "id" | "text">, provided: { itemId: string } | { item: ItemDraft }): Promise<void> {
      const item = itemText(provided);
      await answer(approval.id, { attestation: await sign(approval, { item }), item });
    },

    /** Asks the computer's owner to accept this phone. Both screens then show the code. */
    async requestSetup(): Promise<string> {
      const { id, publicKey } = await key.ensure();
      const label = phoneLabel.replace(/\p{Cc}/gu, "").trim().slice(0, MAX_LABEL) || "Phone";
      const code = (await ask("/api/v1/vault/approver", posted({ id, publicKey, label })))?.code;
      if (typeof code !== "string") throw new ConnectionError("INVALID_RESPONSE", "the setup code is missing");
      return code;
    },
  };
}
