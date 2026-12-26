// F3 real manual QA scenario table for the agent vault (plan lines 420+).
//
// One entry per scenario. `gate` names the todo whose code the scenario needs; `runnable` is
// derived from the gates so a driver never claims a scenario it cannot actually reach. Assertion
// ids are referenced by the receipt schema and must stay stable once evidence cites them.
//
// This file is data plus pure functions. It launches nothing; see run.mjs.

/** Capability gates. A scenario lists the gates its surface depends on. */
export const GATES = Object.freeze({
  /** todo 14: daemon-hosted broker, VaultOwnerV1, vaultBrokerV1. */
  G1: 'broker-hosted-in-daemon',
  /** todo 15 + 16: per-session capability and the ferryx-cli vault family. */
  G2: 'session-capability-and-cli',
  /** todo 19: browser vault unification and migration. */
  G3: 'browser-vault-unified',
  /** todo 20: relay sealed leases and revocation. */
  G4: 'remote-lease-wired',
  /** todo 21: SAS enrollment and multi-device sync. */
  G5: 'device-sync',
});

/** Lanes a scenario can run on. Mirrors the receipt enum. */
export const LANES = Object.freeze(['mac-darwin', 'linux-unix', 'windows-win32']);

/**
 * MASTER PLAN OF RECORD for F3.
 *
 * `presence`: 'real-os' means the positive path cannot be scripted and only deny/timeout may be
 * asserted. `scripted` means the QA build substitutes `vault/qa_presence.rs` outcomes.
 */
export const SCENARIOS = Object.freeze([
  {
    id: 'F3-01',
    title: 'Isolated daemon serves the broker and advertises vaultBrokerV1',
    gates: ['G1'],
    lanes: ['mac-darwin', 'linux-unix'],
    presence: 'real-os',
    surface: 'ferryx-cli vault status --json over the daemon socket',
    assertions: [
      { id: 'F3-01.a', statement: 'status reports ready true' },
      { id: 'F3-01.b', statement: 'status carries a non-zero writer epoch' },
      { id: 'F3-01.c', statement: 'GetCapabilities includes vaultBrokerV1' },
      { id: 'F3-01.d', statement: 'the agent rendezvous exists and is 0600 (unix)' },
    ],
    evidence: ['status.json', 'capabilities.json'],
  },
  {
    id: 'F3-02',
    title: 'A second daemon on the same vault home is refused without disturbing the first',
    gates: ['G1'],
    lanes: ['mac-darwin', 'linux-unix'],
    presence: 'real-os',
    surface: 'second daemon on the same FERRYX_VAULT_HOME, separate runtime dir',
    assertions: [
      { id: 'F3-02.a', statement: 'the second status reports BROKER_BUSY' },
      { id: 'F3-02.b', statement: 'the second advertises no vaultBrokerV1' },
      { id: 'F3-02.c', statement: 'the first daemon still reports ready true afterwards' },
    ],
    evidence: ['second-status.json', 'first-status-after.json'],
  },
  {
    id: 'F3-03',
    title: 'A pane gets a capability instead of a self-declared identity',
    gates: ['G1', 'G2'],
    lanes: ['mac-darwin', 'linux-unix'],
    presence: 'real-os',
    surface: 'PTY spawn in an isolated daemon session; `env` and `ferryx-cli vault whoami`',
    assertions: [
      { id: 'F3-03.a', statement: 'the pane environment holds KEYFERRYX_SOCKET and KEYFERRYX_SESSION_TOKEN' },
      { id: 'F3-03.b', statement: 'no other KEYFERRYX_* variable carries a value' },
      { id: 'F3-03.c', statement: 'whoami prints ferryx:<workspace>:<session>' },
      { id: 'F3-03.d', statement: 'the pane environment holds no canary' },
    ],
    evidence: ['pane-env.txt', 'whoami.txt'],
  },
  {
    id: 'F3-04',
    title: 'A forged capability resolves to anonymous and only earns an ask',
    gates: ['G2'],
    lanes: ['mac-darwin', 'linux-unix'],
    presence: 'real-os',
    surface: 'KEYFERRYX_SESSION_TOKEN replaced with 32 random bytes',
    assertions: [
      { id: 'F3-04.a', statement: 'whoami prints anonymous' },
      { id: 'F3-04.b', statement: 'request_lease becomes a pending approval, not an allow' },
      { id: 'F3-04.c', statement: 'the audit records the anonymous principal' },
    ],
    evidence: ['whoami-anon.txt', 'request.json'],
  },
  {
    id: 'F3-05',
    title: 'Approval card renders the request and the OS presence prompt is raised',
    gates: ['G1', 'G2'],
    lanes: ['mac-darwin', 'linux-unix'],
    presence: 'scripted',
    surface: 'agent request_lease in a pane -> VaultApprovalCard -> OS prompt raised, then cancelled',
    assertions: [
      { id: 'F3-05.a', statement: 'the card shows principal, item, purpose, program path and short sha256, and the TTL choice' },
      { id: 'F3-05.b', statement: 'an interpreter lease shows the warning banner' },
      { id: 'F3-05.c', statement: 'the OS prompt appears for the owner decision' },
      { id: 'F3-05.d', statement: 'cancelling the prompt rejects the lease with Rejected{presence}' },
      { id: 'F3-05.e', statement: 'the audit gains a LeaseDenied row for that principal' },
    ],
    evidence: ['card.png', 'prompt.png', 'audit.json'],
  },
  {
    id: 'F3-06',
    title: 'An agent cannot approve its own request on either surface',
    gates: ['G1'],
    lanes: ['mac-darwin', 'linux-unix'],
    presence: 'real-os',
    surface: 'agent socket approvals.decide; VaultOwnerV1 decide with presence denied',
    assertions: [
      { id: 'F3-06.a', statement: 'the agent socket answers METHOD_NOT_AVAILABLE for approvals.decide' },
      { id: 'F3-06.b', statement: 'the owner path with a denied presence returns PRESENCE_DENIED' },
      { id: 'F3-06.c', statement: 'no lease token was issued for either attempt' },
    ],
    evidence: ['agent-decide.json', 'owner-decide.json'],
  },
  {
    id: 'F3-07',
    title: 'Exec is bound to the pinned program and interpreters are refused',
    gates: ['G2'],
    lanes: ['mac-darwin', 'linux-unix'],
    presence: 'scripted',
    surface: 'ferryx-cli vault exec with a pinned fixture binary, then the same lease pointed at /bin/sh',
    assertions: [
      { id: 'F3-07.a', statement: 'the pinned fixture runs and exits 0' },
      { id: 'F3-07.b', statement: 'its stdout holds no canary in any encoding' },
      { id: 'F3-07.c', statement: 'an unapproved interpreter is refused before any spawn' },
      { id: 'F3-07.d', statement: 'replacing the pinned binary makes the lease PROGRAM_CHANGED' },
    ],
    evidence: ['exec-pinned.txt', 'exec-interpreter.txt', 'audit.json'],
  },
  {
    id: 'F3-08',
    title: 'http_request injects one header, never the body, and drops it across origins',
    gates: ['G2'],
    lanes: ['mac-darwin', 'linux-unix'],
    presence: 'scripted',
    surface: 'ferryx-cli vault http against the two-origin fixture (127.0.0.1:18761/18762)',
    assertions: [
      { id: 'F3-08.a', statement: 'the allowed origin receives the leased header' },
      { id: 'F3-08.b', statement: 'a body containing {{secret}} is sent literally' },
      { id: 'F3-08.c', statement: 'a redirect to the other origin arrives without the secret header' },
      { id: 'F3-08.d', statement: 'the response text is redacted' },
      { id: 'F3-08.e', statement: 'an agent-supplied header with the leased name is refused' },
    ],
    evidence: ['origin-a.json', 'origin-b.json', 'response.txt'],
  },
  {
    id: 'F3-09',
    title: 'Browser autofill fills the matching origin and refuses a mismatch',
    gates: ['G3'],
    lanes: ['mac-darwin', 'linux-unix'],
    presence: 'scripted',
    surface: 'QA app with a migrated browser-vault fixture; in-app page on origin A and a mismatched page',
    assertions: [
      { id: 'F3-09.a', statement: 'the saved login fills on the matching origin' },
      { id: 'F3-09.b', statement: 'the mismatched page reports OriginMismatch and stays empty' },
      { id: 'F3-09.c', statement: 'vault.json.migrated-<ts> is present and the original is gone' },
      { id: 'F3-09.d', statement: 'the page never saw the password sentinel in script-visible state' },
    ],
    evidence: ['fill-ok.png', 'fill-mismatch.png', 'migrated.txt'],
  },
  {
    id: 'F3-10',
    title: 'A rolling handover keeps exactly one writer and surviving leases',
    gates: ['G1'],
    lanes: ['mac-darwin', 'linux-unix'],
    presence: 'real-os',
    surface: 'isolated daemon handover inside one run root',
    assertions: [
      { id: 'F3-10.a', statement: 'the writer epoch increments exactly once' },
      { id: 'F3-10.b', statement: 'audit verify reports ok' },
      { id: 'F3-10.c', statement: 'a lease issued before the handover still verifies after it' },
    ],
    evidence: ['epoch.txt', 'audit-verify.json'],
  },
  {
    id: 'F3-11',
    title: 'A paired machine uses its holder vault for use.http and use.run',
    gates: ['G2', 'G4'],
    lanes: ['linux-unix'],
    presence: 'scripted',
    surface: 'two isolated daemons linked through a local relay instance; B selects A as holder',
    assertions: [
      { id: 'F3-11.a', statement: 'on B, use.http against a loopback HTTP server succeeds after scripted approval on A and delivers the canary in the header' },
      { id: 'F3-11.b', statement: 'on B, use.run of a pinned harmless program succeeds with the canary redacted from output' },
      { id: 'F3-11.c', statement: 'a byte scan of B root, data and runtime trees and all captured B replies finds zero canary hits' },
      { id: 'F3-11.d', statement: 'a request refused on A returns REJECTED on B and the HTTP server sees no request' },
      { id: 'F3-11.e', statement: 'with A stopped, B answers HOLDER_OFFLINE and never uses a local vault' },
    ],
    evidence: ['holder-http.txt', 'holder-run.txt', 'remote-scan.json', 'refused.json', 'offline.json'],
  },
  {
    id: 'F3-12',
    title: 'Two devices enrol with a matching SAS and sync an item',
    gates: ['G2', 'G5'],
    lanes: ['mac-darwin', 'linux-unix'],
    presence: 'scripted',
    surface: 'two hosts; join begin -> matching code on both screens -> approve with presence -> sync',
    assertions: [
      { id: 'F3-12.a', statement: 'both screens show the same six-digit code' },
      { id: 'F3-12.b', statement: 'after approval the item added on host A appears on host B' },
      { id: 'F3-12.c', statement: 'a mismatched code adds no device and sends zero sync frames' },
      { id: 'F3-12.d', statement: 'the audit records the enrollment with its approver method' },
    ],
    evidence: ['sas-a.png', 'sas-b.png', 'sync.txt'],
  },
]);

export const SCENARIO_IDS = Object.freeze(SCENARIOS.map((s) => s.id));

export function scenarioById(id) {
  const found = SCENARIOS.find((s) => s.id === id);
  if (!found) throw new Error(`unknown F3 scenario ${id}`);
  return found;
}

/** Scenarios whose gates are all satisfied by `satisfied` (an iterable of gate keys). */
export function runnableScenarios(satisfied) {
  const have = new Set(satisfied);
  return SCENARIOS.filter((s) => s.gates.every((gate) => have.has(gate)));
}

/** The gates a scenario still needs, as gate keys. */
export function missingGates(scenario, satisfied) {
  const have = new Set(satisfied);
  return scenarioById(scenario.id ?? scenario).gates.filter((gate) => !have.has(gate));
}

/** Per-lane applicability, used to mark NOT_APPLICABLE rather than pretend a lane was skipped. */
export function appliesTo(scenario, lane) {
  return scenarioById(scenario.id ?? scenario).lanes.includes(lane);
}

/**
 * A scenario PASSES only when it recorded at least one assertion, every assertion passed, and the
 * canary count is zero. Anything else is FAIL, unless a blocker was named (BLOCKED) or the runner
 * never attempted the scenario (NOT_RUN, with the reason in `notRunReason`): a scenario no runner
 * touched is not a failure and must not be reported as one.
 */
export function verdict({ scenario, assertions, canaryHits, blockedReason = null, notRunReason = null }) {
  if (blockedReason) return 'BLOCKED';
  if (!appliesTo(scenario, scenario.lane ?? 'mac-darwin')) return 'NOT_APPLICABLE';
  if (Number(canaryHits) !== 0) return 'FAIL';
  if (!Array.isArray(assertions) || assertions.length === 0) return notRunReason ? 'NOT_RUN' : 'FAIL';
  if (!assertions.every((assertion) => assertion.ok === true)) return 'FAIL';
  return 'PASS';
}

/** Assertion ids the receipt must contain for this scenario, so a short receipt is caught. */
export function requiredAssertionIds(id) {
  return scenarioById(id).assertions.map((assertion) => assertion.id);
}
