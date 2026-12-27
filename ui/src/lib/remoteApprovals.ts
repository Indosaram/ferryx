import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

/**
 * Bridge for remote-attested vault and headless browser approvals (plan todo 13).
 *
 * Kept separate from `ui/src/lib/vault.ts` so remote approval offers, OS-presence-attested
 * signing, and first-wins dismissal events evolve cleanly without altering local vault settings
 * bridges.
 */
export const VAULT_REMOTE_APPROVALS_LIST_COMMAND = "cmd_vault_remote_approvals_list";
export const VAULT_REMOTE_APPROVAL_DECIDE_COMMAND = "cmd_vault_remote_approval_decide";

export const REMOTE_APPROVAL_OFFERED_EVENT = "remoteApprovalOffered";
export const REMOTE_APPROVAL_RESOLVED_EVENT = "remoteApprovalResolved";

export type RemoteApprovalKind = "vault" | "browser";

export type RemoteApprovalOffer = {
  approvalId: string;
  kind: RemoteApprovalKind;
  targetDeviceId: string;
  targetMachineName: string;
  targetHostId?: string;
  agentLabel: string;
  itemTitle: string;
  operation: string;
  useSummary: string;
  requestDigestB64: string;
  nonceB64: string;
  expiresAt: number;
  interpreterRequested: boolean;
  requestedTtl?: number;
  origin?: string;
  reason?: string;
  programPath?: string;
  programSha256?: string;
  argv?: string[];
};

export type RemoteApprovalResolvedEvent = {
  approvalId: string;
  targetDeviceId: string;
};

export type RemoteApprovalDecisionResponse = {
  ok: boolean;
  approvalId: string;
  decision: "approve" | "deny";
  resolvedByDeviceId: string;
  presenceMethod?: string;
};

export type DecideRemoteApprovalRequest = {
  offer: RemoteApprovalOffer;
  approve: boolean;
  ttlSecs?: number;
  interpreterApproved?: boolean;
};

function hasTauriInternals(): boolean {
  if (typeof window === "undefined") return false;
  return "__TAURI_INTERNALS__" in window;
}

/** Lists pending remote-eligible vault and browser approval offers from online paired machines. */
export async function listRemoteApprovals(): Promise<RemoteApprovalOffer[]> {
  if (!hasTauriInternals()) return [];
  const offers = await invoke<RemoteApprovalOffer[]>(VAULT_REMOTE_APPROVALS_LIST_COMMAND);
  return offers ?? [];
}

/**
 * Submits a decision for a remote approval offer.
 *
 * Approval runs local OS presence on this machine and signs a 120s Ed25519 attestation;
 * denial skips local OS presence and signs a deny envelope immediately.
 */
export function decideRemoteApproval(
  request: DecideRemoteApprovalRequest,
): Promise<RemoteApprovalDecisionResponse> {
  if (!hasTauriInternals()) {
    return Promise.reject({
      code: "VAULT_UNAVAILABLE",
      message: "Remote approvals require the Ferryx desktop app.",
    });
  }
  return invoke<RemoteApprovalDecisionResponse>(VAULT_REMOTE_APPROVAL_DECIDE_COMMAND, {
    input: {
      targetHostId: request.offer.targetHostId ?? "",
      approvalId: request.offer.approvalId,
      approve: request.approve,
      ttlSecs: request.approve ? request.ttlSecs : undefined,
      interpreterApproved: request.approve ? Boolean(request.interpreterApproved) : false,
      offer: request.offer,
    },
  });
}

/** Subscribes to newly offered remote approvals pushed from online paired machines. */
export function onRemoteApprovalOffered(
  listener: (offer: RemoteApprovalOffer) => void,
): Promise<UnlistenFn> {
  if (!hasTauriInternals()) return Promise.resolve(() => undefined);
  return listen<RemoteApprovalOffer>(REMOTE_APPROVAL_OFFERED_EVENT, (event) => {
    if (event.payload) listener(event.payload);
  });
}

/** Subscribes to `remoteApprovalResolved` so cards close when another machine decides first. */
export function onRemoteApprovalResolved(
  listener: (resolved: RemoteApprovalResolvedEvent) => void,
): Promise<UnlistenFn> {
  if (!hasTauriInternals()) return Promise.resolve(() => undefined);
  return listen<RemoteApprovalResolvedEvent>(REMOTE_APPROVAL_RESOLVED_EVENT, (event) => {
    if (event.payload) listener(event.payload);
  });
}
