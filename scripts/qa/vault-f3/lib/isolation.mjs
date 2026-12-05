// Isolation for the agent-vault F3 run: every path this run may touch is derived from one run id,
// and the vault-specific roots are added on top of the daemon-lifetime contract rather than
// replacing it, so the same forbidden-root set protects the user's real vault and daemon.
//
// Nothing here launches a process. It computes and validates paths, and refuses a plan that would
// point a QA daemon at real data.

import path from 'node:path';
import { existsSync, readdirSync, statSync } from 'node:fs';
import {
  GuardError, forbiddenRoots, isolationEnv, isolationLayout, isInside, makeRunId, qaSupervisorName,
} from '../../daemon-lifetime/lib/guards.mjs';

export { GuardError, makeRunId };

/** Presence script file name inside a run root. 0600, never inside the vault home. */
export const PRESENCE_SCRIPT_FILE = 'qa-presence.json';

/** Vault-specific variables a QA daemon must see, on top of the daemon-lifetime isolation set. */
export const VAULT_ENV = Object.freeze({
  /** The broker home for this run. `vault_home()` prefers it over every platform default. */
  VAULT_HOME: 'FERRYX_VAULT_HOME',
  /** The QA presence script. Only read by a `vault-scripted-presence` build. */
  PRESENCE_SCRIPT: 'FERRYX_VAULT_QA_PRESENCE_SCRIPT',
  /** Refuses to start the broker at all; used to exercise the degraded path on purpose. */
  DISABLE_BROKER: 'FERRYX_DISABLE_VAULT_BROKER',
  /** Allows the file identity fallback on a Linux host with no Secret Service. */
  FILE_IDENTITY: 'KEYFERRYX_ALLOW_FILE_IDENTITY',
});

/**
 * The vault roots for one run, all under the run root except the runtime dir (which is short for
 * the unix socket path limit) and never inside any forbidden root.
 */
export function vaultLayout({ runDir, runId, platform, runtimeDir = null }) {
  const layout = isolationLayout(runDir, platform, { runtimeDir });
  return {
    ...layout,
    vaultHome: path.join(layout.data, 'vault'),
    presenceScript: path.join(layout.root, PRESENCE_SCRIPT_FILE),
    evidenceRun: path.join(layout.root, 'evidence'),
  };
}

/**
 * The environment for every process this run starts.
 *
 * `presence: 'real-os'` (default when no script is planned) leaves the script variable unset, so a
 * `vault-scripted-presence` build still uses the OS boundary. `presence: 'scripted'` names the
 * script this run wrote and its run id, which the script must match.
 */
export function vaultEnv({ runId, layout, platform, presence = 'real-os', base = {} }) {
  const env = isolationEnv({ runId, layout, platform, base });
  env[VAULT_ENV.VAULT_HOME] = layout.vaultHome;
  if (presence === 'scripted') {
    env[VAULT_ENV.PRESENCE_SCRIPT] = layout.presenceScript;
  } else {
    delete env[VAULT_ENV.PRESENCE_SCRIPT];
  }
  if (platform === 'linux') {
    // No Secret Service on a headless Linux host: the file identity is the documented affordance.
    env[VAULT_ENV.FILE_IDENTITY] = '1';
  }
  return env;
}

/**
 * Refuses a plan that would point QA at real data.
 *
 * Checks every isolation root and the vault home against the user's installation roots, refuses a
 * vault home that is the default app-data path, and refuses a presence script that is not inside
 * this run's own root.
 */
export function assertVaultIsolation({ runId, layout, platform, home, uid = null, localAppData = null }) {
  const forbidden = forbiddenRoots({ platform, home, uid, localAppData });
  const roots = {
    FERRYX_DATA_DIR: layout.data,
    FERRYX_RUNTIME_DIR: layout.runtime,
    FERRYX_SESSION_DIR: layout.sessions,
    FERRYX_VAULT_HOME: layout.vaultHome,
  };
  for (const [name, value] of Object.entries(roots)) {
    if (!value) throw new GuardError('ENV_NOT_ISOLATED', `${name} is unset`);
    for (const root of forbidden) {
      if (isInside(value, root, platform)) {
        throw new GuardError('ENV_NOT_ISOLATED', `${name}=${value} is inside ${root}`);
      }
    }
    if (!isInside(value, layout.root, platform) && !isInside(value, layout.runtime, platform)) {
      throw new GuardError('ENV_NOT_ISOLATED', `${name}=${value} is outside this run's root ${layout.root}`);
    }
  }
  if (!isInside(layout.presenceScript, layout.root, platform)) {
    throw new GuardError(
      'ENV_NOT_ISOLATED',
      `presence script ${layout.presenceScript} is outside the run root ${layout.root}`,
    );
  }
  if (isInside(layout.vaultHome, layout.presenceScript, platform)) {
    throw new GuardError('ENV_NOT_ISOLATED', 'the presence script may not live inside the vault home');
  }
  return layout;
}

/** True when `value` is one of the paths the user's real Ferryx install uses. */
export function isProductionVaultPath(value, { platform, home }) {
  if (!value) return false;
  return forbiddenRoots({ platform, home }).some((root) => isInside(value, root, platform));
}

/** The receipt directory for one scenario attempt inside this run. */
export function attemptDir(layout, scenarioId, attempt) {
  return path.join(layout.evidenceRun, scenarioId, `attempt-${attempt}`);
}

/** A short, unique run id, matching the presence script contract and the harness labels. */
export function newRunId(now = new Date()) {
  return makeRunId(now);
}

/** Refuses to reuse a populated run directory: two runs sharing one root cannot be told apart. */
export function assertFreshRunRoot(layout) {
  if (!existsSync(layout.root)) return layout;
  if (!statSync(layout.root).isDirectory()) {
    throw new GuardError('RUN_ROOT_NOT_FRESH', `${layout.root} exists and is not a directory`);
  }
  const populated = statSync(layout.root).isDirectory() && readdirSync(layout.root).length > 0;
  if (populated) {
    throw new GuardError('RUN_ROOT_NOT_FRESH', `${layout.root} already holds a run; pick a new run id`);
  }
  return layout;
}

export { qaSupervisorName };
