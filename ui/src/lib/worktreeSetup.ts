import { isWindowsHost } from "./platform";
import type { RegisteredProject, SpawnTerminalRequest } from "./tauri";
import type { Worktree } from "./types";
import type { NewWorktreeTab, WorktreeSetupSpawn } from "../state/workspaceStore";

export type WorktreeSetupIo = {
  getWorktreeSettings: (workspaceId: string) => Promise<{ setupCommand: string | null }>;
  writeTerminal: (request: { sessionId: string; data: string }) => Promise<void>;
};

export type CreatedWorktreeStep = {
  owner: RegisteredProject;
  worktree: Worktree;
  ensureTab: (worktree: Worktree) => Promise<unknown>;
  ensureNewTab: (worktree: Worktree, setup: WorktreeSetupSpawn) => Promise<NewWorktreeTab>;
  launchAgent?: () => Promise<void>;
};

/**
 * The spawn startup that runs `command` as the pane's first program, the way an agent launch
 * does, so it cannot lose keystrokes to a shell that is still starting (PSReadLine). The daemon
 * drops the pane into the user's shell when it ends.
 *
 * macOS/Linux: `/bin/sh -c <command>`. Windows: the daemon picks the PowerShell (pwsh.exe when
 * installed, else powershell.exe), encodes the command, and returns to whatever the user's shell
 * is, so the desktop never builds a Windows command line here.
 */
export function setupStartup(command: string, windows = isWindowsHost()): NonNullable<SpawnTerminalRequest["startup"]> {
  return windows
    ? { kind: "setupCommand", command }
    : { kind: "agentLaunch", command: "/bin/sh", args: ["-c", command] };
}

async function readSetupCommand(owner: RegisteredProject, io: WorktreeSetupIo): Promise<string | null> {
  if (owner.target?.kind === "ssh" || owner.target?.kind === "pairedDaemon") return null;
  try {
    return (await io.getWorktreeSettings(owner.workspaceId)).setupCommand || null;
  } catch (error: unknown) {
    console.warn("Worktree setup command not run: settings unavailable:", error);
    return null;
  }
}

/**
 * Opens a just-created worktree's tab and, when its repository has a setup command, starts that
 * tab's new shell with it. Only a tab spawned by this call runs it; a reused tab never does.
 * Remote and paired projects never read settings. The chosen agent then starts in its own pane
 * at once: the native terminal reports no command end to wait on. A failure of the setup step is
 * logged and never blocks the agent.
 */
export async function openCreatedWorktree(step: CreatedWorktreeStep, io: WorktreeSetupIo): Promise<void> {
  const command = await readSetupCommand(step.owner, io);
  if (!command) {
    await step.ensureTab(step.worktree);
  } else {
    const opened = await step.ensureNewTab(step.worktree, { command, startup: setupStartup(command) });
    if (opened.typeSetupCommand && opened.createdBackendSessionId) {
      await io.writeTerminal({ sessionId: opened.createdBackendSessionId, data: `${command}\r` }).catch((error: unknown) => {
        console.warn("Worktree setup command not typed:", error);
      });
    }
  }
  if (step.launchAgent) await step.launchAgent();
}
