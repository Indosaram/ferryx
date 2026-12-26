import { toApproval, toWireDraft, toWireLimits, type VaultApprovalSource, type WireApproval } from "../../lib/vault";
import type { HostRequest } from "../headlessBrowserApi";
import { callNative } from "../secretSeal";

/** The public half of this phone's approver key; the seed never leaves the biometric store. */
export type PhoneApprover = { id: string; publicKey: string };

const APPROVER_KEY = "ferryx.vaultApprover";
const POLL_MS = 4_000;

export function readPhoneApprover(): PhoneApprover | null {
  try {
    const saved = JSON.parse(localStorage.getItem(APPROVER_KEY) ?? "null") as Partial<PhoneApprover> | null;
    return saved?.id && saved.publicKey ? { id: saved.id, publicKey: saved.publicKey } : null;
  } catch {
    return null;
  }
}

type Listing = {
  /** Each approval as the exact text its digest covers. */
  approvals: string[];
  items: { id: string; title: string }[];
  machines: { id: string; name: string }[];
  approvers: string[];
};

async function call<T>(request: HostRequest, path: string, body?: unknown): Promise<T> {
  const response = await request(
    path,
    body === undefined
      ? undefined
      : { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) },
  );
  const answer = (await response.json().catch(() => null)) as
    | { error?: { code?: string; message?: string }; code?: string; message?: string }
    | null;
  if (response.ok) return answer as T;
  const error = answer?.error ?? answer;
  throw {
    code: error?.code ?? "BROKER_UNAVAILABLE",
    message: error?.message ?? "The computer did not accept the answer.",
  };
}

/** Makes this phone's key if needed and asks the computer's owner to accept it. */
export async function requestPhoneApprover(request: HostRequest, label: string): Promise<{ code: string }> {
  const approver = readPhoneApprover() ?? (await callNative<PhoneApprover>("vault_approver_create"));
  localStorage.setItem(APPROVER_KEY, JSON.stringify(approver));
  return call(request, "/api/v1/vault/approver", { ...approver, label });
}

/**
 * The connected computer's pending approvals. Approving signs the request on this phone after its
 * biometric check. `onApprovers` reports which approver ids the computer accepts.
 */
export function phoneVaultApprovals(
  request: HostRequest,
  hostLabel: string,
  onApprovers: (ids: string[]) => void,
): VaultApprovalSource {
  const texts = new Map<string, string>();
  let items: Listing["items"] = [];
  let machines: Listing["machines"] = [];

  const list = async () => {
    const listing = await call<Listing>(request, "/api/v1/vault/approvals");
    texts.clear();
    items = listing.items;
    machines = listing.machines;
    onApprovers(listing.approvers);
    return listing.approvals.map((text) => {
      const approval = toApproval(JSON.parse(text) as WireApproval);
      texts.set(approval.id, text);
      return approval;
    });
  };

  const answer = async (approvalId: string, choice: Record<string, unknown>, item?: string) => {
    const approval = texts.get(approvalId);
    if (!approval) throw { code: "INVALID_ARGUMENT", message: "This request is no longer waiting." };
    try {
      const attestation = await callNative("vault_approver_sign", {
        decision: { approval, hostLabel, item, ...choice },
      });
      await call(request, "/api/v1/vault/approvals/answer", { approvalId, attestation, item });
    } catch (error) {
      // The OS drops the key when the phone's biometrics change; setup then makes a new one.
      if ((error as { code?: unknown } | null)?.code === "SECRET_NOT_FOUND") {
        localStorage.removeItem(APPROVER_KEY);
        onApprovers([]);
      }
      throw error;
    }
  };

  return {
    list,
    subscribe: async (listener) => {
      let reading = false;
      const read = () => {
        if (reading || document.visibilityState !== "visible") return;
        reading = true;
        // An unreachable computer is reported by the connection itself; the next read retries.
        void list()
          .then(listener, () => undefined)
          .finally(() => {
            reading = false;
          });
      };
      const timer = setInterval(read, POLL_MS);
      document.addEventListener("visibilitychange", read);
      return () => {
        clearInterval(timer);
        document.removeEventListener("visibilitychange", read);
      };
    },
    items: async () => items,
    machines: async () => Object.fromEntries(machines.map((machine) => [machine.id, machine.name])),
    decide: (approvalId, decision) =>
      decision.approve
        ? answer(approvalId, {
            interpreterApproved: decision.interpreterApproved ?? false,
            ttl: decision.ttlSecs,
            grant: decision.grant && toWireLimits(decision.grant),
          })
        : call(request, "/api/v1/vault/approvals/answer", { approvalId }),
    fulfill: (approvalId, provided) =>
      answer(
        approvalId,
        {},
        JSON.stringify("itemId" in provided ? { item_id: provided.itemId } : { item: toWireDraft(provided.item) }),
      ),
  };
}
