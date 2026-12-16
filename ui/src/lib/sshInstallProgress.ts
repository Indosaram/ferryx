import { invoke } from "@tauri-apps/api/core";
import { useEffect, useState } from "react";

/** Phase of the Ferryx install the daemon runs on an SSH host before its first pane opens. */
export type SshInstallPhase = "installing" | "starting";

/** `cmd_ssh_helper_update_state`: the "Installing Ferryx" state of a workspace's SSH host. */
export interface SshInstallState {
  hostId: string;
  phase?: SshInstallPhase;
}

export const SSH_INSTALL_POLL_MS = 1000;

export async function getSshInstallState(workspaceId: string): Promise<SshInstallState> {
  return invoke<SshInstallState>("cmd_ssh_helper_update_state", { workspaceId });
}

export function sshInstallTitle(phase: SshInstallPhase | null): string | null {
  switch (phase) {
    case "installing":
      return "Installing Ferryx...";
    case "starting":
      return "Installing Ferryx: starting its service...";
    default:
      return null;
  }
}

/**
 * Polls the install phase of `workspaceId`'s SSH host while `active` (a spawning SSH pane).
 * A failed poll reads as no install: the pane keeps its ordinary spawning copy.
 */
export function useSshInstallPhase(workspaceId: string | null, active: boolean): SshInstallPhase | null {
  const [phase, setPhase] = useState<SshInstallPhase | null>(null);
  useEffect(() => {
    if (!active || !workspaceId) {
      setPhase(null);
      return;
    }
    let cancelled = false;
    const poll = () => {
      getSshInstallState(workspaceId).then(
        (state) => {
          if (!cancelled) setPhase(state.phase ?? null);
        },
        () => {
          if (!cancelled) setPhase(null);
        },
      );
    };
    poll();
    const timer = setInterval(poll, SSH_INSTALL_POLL_MS);
    return () => {
      cancelled = true;
      clearInterval(timer);
    };
  }, [active, workspaceId]);
  return phase;
}
