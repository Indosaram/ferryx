export const CLI_OPEN_RD_SHARE_EVENT = "ferryx:cli-open-rd-share";

export type CliOpenRdShare = { hostId: string; label: string; grantId: string };

/** The joined share `ferryx-cli rd share open` asks this window to show. */
export function parseCliOpenRdSharePayload(payload: unknown): CliOpenRdShare | null {
  if (!payload || typeof payload !== "object") return null;
  const { hostId, label, grantId } = payload as Record<string, unknown>;
  if (typeof hostId !== "string" || !hostId || typeof grantId !== "string" || !grantId) return null;
  return { hostId, grantId, label: typeof label === "string" && label ? label : hostId };
}
