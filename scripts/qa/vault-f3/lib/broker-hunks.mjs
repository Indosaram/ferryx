// The broker_host.rs hunks the owner of that file (st_01a22ee6) has to apply, plus the presence
// selection helper this module needs from `crates/ferryx-vault`.
//
// Why a helper and not an edit: `VaultBrokerHost::start` builds `Arc::new(OsPresence)` inline, and a
// QA build must substitute the scripted boundary there. A small function in ferryx-vault's
// `lib.rs` keeps that decision in one place and keeps broker_host.rs a one-line change, which is the
// smallest diff another worker has to review.
//
// Nothing here runs. It is documentation plus the exact text of each hunk.

import { readFileSync } from 'node:fs';
import path from 'node:path';

/** Where the hunks below apply. */
export const TARGET_FILES = Object.freeze({
  mod: 'crates/ferryx-vault/src/lib.rs',
  brokerHost: 'crates/ferryx-vault/src/broker_host.rs',
});

/** The helper `broker_host.rs` calls. Already in `crates/ferryx-vault/src/lib.rs`. */
export const MOD_RS_HELPER = `/// The presence boundary a broker generation must use.
///
/// Production builds get the OS boundary and cannot ask for anything else: the scripted branch is
/// compiled only under \`vault-scripted-presence\` (alias \`qa-scripted-presence\`), so a release
/// binary has no way to reach a scripted approval.
#[must_use]
pub fn broker_presence() -> std::sync::Arc<dyn keyferryx_core::presence::Presence> {
    #[cfg(feature = "vault-scripted-presence")]
    {
        match qa_presence::presence_from_env() {
            Ok(presence) => presence,
            // A QA build configured with a broken script must deny visibly rather than fall back to
            // the OS prompt: an operator would then approve a run whose script never took effect.
            Err(error) => {
                tracing::error!(%error, "QA presence script is unusable; refusing every decision");
                std::sync::Arc::new(qa_presence::RefusedPresence::new(error.to_string()))
            }
        }
    }
    #[cfg(not(feature = "vault-scripted-presence"))]
    {
        std::sync::Arc::new(keyferryx_core::presence::OsPresence)
    }
}`;

/** Hunks for `broker_host.rs`, in file order. Each is an exact old/new pair. */
export const BROKER_HOST_HUNKS = Object.freeze([
  {
    id: 'H1',
    why: 'Stop naming OsPresence directly in the import; the boundary now comes from vault::broker_presence.',
    old: 'use keyferryx_core::presence::{OsPresence, Presence};',
    new: 'use keyferryx_core::presence::Presence;',
  },
  {
    id: 'H2',
    why: 'start_with_browser_fill_handler builds the presence boundary for every production start (start delegates to it), so a QA build must substitute its scripted boundary here.',
    old: '            Arc::new(OsPresence),\n            BROKER_ACQUIRE_TIMEOUT,\n            browser_fill_handler,',
    new: '            super::broker_presence(),\n            BROKER_ACQUIRE_TIMEOUT,\n            browser_fill_handler,',
  },
]);

/** Applies the hunks to `text` and returns the result plus a per-hunk report. Pure, for a unit test. */
export function applyHunks(text, hunks = BROKER_HOST_HUNKS) {
  let output = text;
  const report = [];
  for (const hunk of hunks) {
    const occurrences = output.split(hunk.old).length - 1;
    if (occurrences !== 1) {
      report.push({ id: hunk.id, applied: false, occurrences });
      continue;
    }
    output = output.replace(hunk.old, hunk.new);
    report.push({ id: hunk.id, applied: true, occurrences });
  }
  return { text: output, report };
}

/** Reads the current broker_host.rs and reports which hunks still apply. */
export function inspectBrokerHost(repoRoot) {
  const file = path.join(repoRoot, TARGET_FILES.brokerHost);
  const current = readFileSync(file, 'utf8');
  const report = BROKER_HOST_HUNKS.map((hunk) => ({
    id: hunk.id,
    why: hunk.why,
    pending: (current.split(hunk.old).length - 1) === 1,
    already: current.includes(hunk.new) && !current.includes(hunk.old),
  }));
  return { file, report };
}
