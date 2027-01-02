/**
 * Pure failure-reason copy for `sshTunnelV1` (`TunnelFailureCode` + `unsupported_config` pieces).
 *
 * Lives in `ui/src/lib/` so both `remoteLocalhostRouter.ts` and the Settings UI
 * (`tunnelPresentation.ts`) can share the exact closed vocabulary without a `lib -> components`
 * dependency edge.
 */
import type { TunnelFailureCode } from "./sshTunnels";

/** One short sentence per `TunnelFailureCode` (MH-4's ten codes). */
export const TUNNEL_FAILURE_REASONS: Record<TunnelFailureCode, string> = {
  port_in_use: "The local port is already in use.",
  host_unreachable: "The SSH host could not be reached.",
  auth_failed: "The host rejected the SSH sign-in details.",
  host_key_rejected: "The host key changed or is not trusted.",
  channel_failed: "The forwarding channel failed.",
  unsupported_platform: "This platform cannot forward ports.",
  unsupported_config: "The host's SSH configuration is not supported.",
  daemon_unavailable: "The background service is not available.",
  credential_unavailable: "The saved sign-in details could not be read.",
  host_changed: "The machine's connection details changed.",
};

/**
 * The 14-token `unsupported_config` vocabulary owned by Todo 1's `UNSUPPORTED_CONFIG_PIECES`.
 * A piece outside this table renders the code's own sentence — never the raw token.
 */
export const TUNNEL_FAILURE_PIECE_REASONS: Record<string, string> = {
  config_alias: "the host is an SSH config alias.",
  config_path: "a config Include or file path is used.",
  config_only_endpoint: "the endpoint exists only in the SSH config.",
  config_only_jump: "the jump host exists only in the SSH config.",
  jump_identity: "the jump host uses its own identity.",
  jump_config: "the jump host relies on SSH config options.",
  jump_password: "the jump host needs a password prompt.",
  identity_agent: "the identity comes from a running agent.",
  identity_file_token: "the identity file path uses an unsupported token.",
  certificate_file: "a certificate file is configured.",
  match_block: "a Match block applies to this host.",
  bad_option: "an SSH option is not understood.",
  algorithm_mismatch: "the configured algorithms cannot be negotiated.",
  unsupported_directive: "the SSH configuration uses an unsupported directive.",
};

/** Canonical order of the closed vocabulary, so a table drift is visible in one place. */
export const TUNNEL_FAILURE_PIECE_TOKENS = Object.keys(TUNNEL_FAILURE_PIECE_REASONS);

/** The typed reason text for a failed row; the piece narrows `unsupported_config` only. */
export function describeTunnelFailure(failure: TunnelFailureCode | null, piece: string | null): string {
  if (failure === null) return "";
  const base = TUNNEL_FAILURE_REASONS[failure] ?? "The tunnel failed.";
  if (failure !== "unsupported_config" || piece === null) return base;
  const detail = TUNNEL_FAILURE_PIECE_REASONS[piece];
  return detail ? `${base} Reason: ${detail}` : base;
}
