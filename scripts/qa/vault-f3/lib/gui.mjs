// GUI driving for the scenarios that need a window: the approval card, the settings panel, and the
// browser fill. Delegates to the daemon-lifetime MahoRD client so a remote desktop is driven the
// same way the other harnesses drive it, and keeps every screenshot inside this run's evidence
// directory.
//
// No scenario in this file launches anything by itself: `launchQaApp` needs a built QA bundle, and
// the caller passes the path the build produced. A missing bundle is a blocker, never a skip.

import { existsSync, mkdirSync, writeFileSync } from 'node:fs';
import path from 'node:path';
import { connectMahord, resolveMahordBinary } from '../../daemon-lifetime/lib/mahord.mjs';
import { GuardError, assertQaExecutable } from '../../daemon-lifetime/lib/guards.mjs';

/** Selectors/anchors the vault UI is expected to expose; recorded here so a rename is one edit. */
export const VAULT_UI = Object.freeze({
  approvalCard: '[aria-labelledby="vault-approval-title"]',
  approvalApprove: 'button[name="Approve"]',
  approvalReject: 'button[name="Reject"]',
  interpreterWarning: '[data-testid="vault-interpreter-warning"]',
  secretsTab: '[data-testid="vault-tab-secrets"]',
  auditVerify: '[data-testid="vault-audit-verify"]',
  devicesSection: '[data-testid="vault-devices-section"]',
  joinPanel: '[data-testid="vault-join-panel"]',
  sasCode: '[data-testid="vault-join-sas"]',
});

/**
 * Connects to a MahoRD host for a GUI lane, or throws a blocker naming what is missing.
 *
 * A lane with no RD client and no local GUI cannot be exercised, and the message says which.
 */
export async function connectGuiDriver({ gui, log = () => {} }) {
  if (!gui) throw new GuardError('GUI_UNAVAILABLE', 'no GUI descriptor for this lane');
  if (gui.kind === 'mac-local') {
    // The mac lane runs on the same machine as the harness: no RD hop to pair with. Local input is
    // deliberately unimplemented until a scenario needs it, and this refusal says so rather than
    // returning a driver that would silently do nothing.
    return {
      kind: 'local',
      click: async () => {
        throw new GuardError('GUI_UNAVAILABLE', 'local GUI click is not implemented for F3');
      },
      screenshot: async () => {
        throw new GuardError('GUI_UNAVAILABLE', 'local GUI screenshot is not implemented for F3');
      },
    };
  }
  if (gui.kind !== 'mahord') {
    throw new GuardError('GUI_UNAVAILABLE', `unsupported GUI kind ${gui.kind}`);
  }
  const binary = resolveMahordBinary();
  if (!binary) {
    throw new GuardError(
      'GUI_UNAVAILABLE',
      'no ferryx-rd-client (or legacy maho-client) on PATH; set FERRYX_RD_CLIENT to an absolute path',
    );
  }
  const driver = await connectMahord(gui, { binary, log });
  return { kind: 'mahord', binary, ...driver };
}

/** Saves a screenshot into `<attemptDir>/<name>.png` and returns the path. */
export async function capture(driver, attemptDir, name) {
  mkdirSync(attemptDir, { recursive: true });
  const file = path.join(attemptDir, `${name}.png`);
  const result = await driver.screenshot();
  const data = result?.image ?? result?.data ?? result;
  const bytes = Buffer.isBuffer(data) ? data : Buffer.from(String(data ?? ''), 'base64');
  if (bytes.length === 0) throw new GuardError('SCREENSHOT_EMPTY', `screenshot ${name} returned no image`);
  writeFileSync(file, bytes, { mode: 0o600 });
  return file;
}

/**
 * Verifies a built QA bundle before it is launched: it must live under this run's roots and must
 * declare this run's bundle identifier. A bundle from the user's install is refused here.
 */
export function assertQaBundle({ executable, allowedRoots, forbidden, platform, runId, bundleId }) {
  if (!existsSync(executable)) {
    throw new GuardError('ARTIFACT_MISSING', `QA executable ${executable} does not exist`);
  }
  assertQaExecutable(executable, { allowedRoots, forbidden, platform });
  if (bundleId && !String(bundleId).includes(runId)) {
    throw new GuardError('BUNDLE_ID_MISMATCH', `bundle id ${bundleId} does not carry run ${runId}`);
  }
  return executable;
}
