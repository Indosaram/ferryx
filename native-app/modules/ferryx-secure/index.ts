// What this phone keeps behind biometrics: the key it approves vault requests with, and the secrets its
// owner saved. Rust stores, signs and seals (crates/ferryx-mobile-ffi/src/biometric), in the entries of
// the previous app. No stored value and no key ever comes back to JavaScript.
import type { Attestation, BiometricError_Tags, SecretRequest, SealedSecretEnvelope } from "../ferryx-core/src/generated/bindings/ferryx_mobile_ffi";

export type SecureCode =
  | "BIOMETRIC_UNAVAILABLE"
  | "USER_CANCELLED"
  | "BIOMETRY_LOCKED"
  | "SECRET_NOT_FOUND"
  | "INVALID_SECRET_NAME"
  | "INVALID_SECRET_VALUE"
  | "INVALID_KEY"
  | "INVALID_APPROVAL"
  | "LOW_ORDER_POINT"
  | "SECRET_STORE_FAILED";

export class SecureError extends Error {
  override readonly name = "SecureError";
  constructor(readonly code: SecureCode) {
    super(code);
  }
}

const CODES: Record<BiometricError_Tags, SecureCode> = {
  Unavailable: "BIOMETRIC_UNAVAILABLE",
  UserCancelled: "USER_CANCELLED",
  BiometryLocked: "BIOMETRY_LOCKED",
  NotFound: "SECRET_NOT_FOUND",
  InvalidName: "INVALID_SECRET_NAME",
  InvalidValue: "INVALID_SECRET_VALUE",
  InvalidKey: "INVALID_KEY",
  InvalidApproval: "INVALID_APPROVAL",
  LowOrderPoint: "LOW_ORDER_POINT",
  StoreFailed: "SECRET_STORE_FAILED",
};

/** The public half of this phone's approver key. */
export type Approver = { id: string; publicKey: string };

export type ApprovalDecision = {
  /** The request exactly as the computer sent it. */
  approval: string;
  hostLabel: string;
  interpreterApproved?: boolean;
  ttlSeconds?: number;
  grant?: { ttlSeconds: number; maxUses: number };
  /** The exact text of the item that answers a needed secret. */
  item?: string;
};

/** The signed answer as the computer reads it. */
export type SignedApproval = {
  approvalId: string;
  requestDigest: string;
  interpreterApproved: boolean;
  ttl?: number;
  grant?: { ttl_seconds: number; max_uses: number };
  itemDigest?: string;
  signerDeviceId: string;
  signature: string;
};

export type { SecretRequest, SealedSecretEnvelope };

type Bindings = typeof import("../ferryx-core/src").bindings;

async function run<T>(work: (rust: Bindings) => Promise<T>): Promise<T> {
  const { bindings } = require("../ferryx-core/src") as typeof import("../ferryx-core/src");
  try {
    return await work(bindings);
  } catch (error) {
    throw new SecureError(bindings.BiometricError.instanceOf(error) ? CODES[error.tag] : "SECRET_STORE_FAILED");
  }
}

function toWire({ ttl, grant, itemDigest, ...signed }: Attestation): SignedApproval {
  return {
    ...signed,
    ...(ttl === undefined ? {} : { ttl: Number(ttl) }),
    ...(grant ? { grant: { ttl_seconds: Number(grant.ttlSeconds), max_uses: grant.maxUses } } : {}),
    ...(itemDigest === undefined ? {} : { itemDigest }),
  };
}

/** Makes a new approver key in place of any earlier one. */
export const createApprover = (): Promise<Approver> => run((rust) => rust.vaultApproverCreate());

/** Shows the system's biometric prompt, which says what is approved, and signs the answer. */
export const signApproval = ({ ttlSeconds, grant, ...decision }: ApprovalDecision): Promise<SignedApproval> =>
  run(async (rust) =>
    toWire(
      await rust.vaultApproverSign(
        rust.Decision.create({
          ...decision,
          interpreterApproved: decision.interpreterApproved ?? false,
          ttl: ttlSeconds === undefined ? undefined : BigInt(ttlSeconds),
          grant: grant && { ttlSeconds: BigInt(grant.ttlSeconds), maxUses: grant.maxUses },
        }),
      ),
    ),
  );

export const secretNames = (): Promise<string[]> => run((rust) => rust.secretListNames());
/** Replaces a secret of the same name. */
export const saveSecret = (name: string, value: string): Promise<void> => run((rust) => rust.secretSave(name, value));
export const deleteSecret = (name: string): Promise<void> => run((rust) => rust.secretDelete(name));
/** Unlocks a saved secret with biometrics and seals it for the computer that asks. */
export const shareSecret = (request: SecretRequest): Promise<SealedSecretEnvelope> => run((rust) => rust.secretApproveAndSeal(request));
