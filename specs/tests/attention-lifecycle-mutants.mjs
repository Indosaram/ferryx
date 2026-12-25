#!/usr/bin/env bun
// Mutation check for specs/AttentionLifecycle.tla: each mutant removes one rule of the model,
// and `run-tlc --spec` must reject it with the exact named invariant that guards that rule.
//
//   bun specs/tests/attention-lifecycle-mutants.mjs

import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..", "..");
const spec = readFileSync(join(REPO_ROOT, "specs", "AttentionLifecycle.tla"), "utf8");
const cfg = readFileSync(join(REPO_ROOT, "specs", "AttentionLifecycle.cfg"), "utf8");

const MUTANTS = {
  M1_duplicate_alert_same_episode: [
    "NoDuplicateAlertPerEpisode",
    [[String.raw`/\ sessStatus[s] = "pending"`, String.raw`/\ sessStatus[s] \in {"pending", "active"}`]],
  ],
  M2_bell_silences_agent_when_bell_off: [
    "NoBellSilencingAgentWhenBellOff",
    [[String.raw`TerminalBell(s) ==
    /\ bellEnabled`, String.raw`TerminalBell(s) ==
    /\ TRUE`]],
  ],
  M3_unfocused_observe_auto_acks: [
    "NoAutoAckWhenUnfocused",
    [[
      String.raw`/\ IF winFocused[w] /\ sessStatus[s] \in {"pending", "active"}`,
      String.raw`/\ IF sessStatus[s] \in {"pending", "active"}`,
    ]],
  ],
  M4_ack_leaves_stale_banner: [
    "NoStaleBannerAfterAck",
    [[
      String.raw`AckSession(s) ==
    /\ sessStatus[s] \in {"pending", "active"}
    /\ LET ss == [sessStatus EXCEPT ![s] = "acked"]
           sb == [sessBanner EXCEPT ![s] = FALSE]`,
      String.raw`AckSession(s) ==
    /\ sessStatus[s] \in {"pending", "active"}
    /\ LET ss == [sessStatus EXCEPT ![s] = "acked"]
           sb == sessBanner`,
    ]],
  ],
  M5_mail_always_counts_in_dock_badge: [
    "BadgeMatchesSnapshot",
    [[
      String.raw`MailArrive(m) ==
    /\ ~mailActive[m]
    /\ LET ma == [mailActive EXCEPT ![m] = TRUE] IN
       /\ mailActive' = ma
       /\ dockBadge' = ExpectedBadge(sessStatus, sessKind, ma, approvalActive, bellEnabled, includeMail)`,
      String.raw`MailArrive(m) ==
    /\ ~mailActive[m]
    /\ LET ma == [mailActive EXCEPT ![m] = TRUE] IN
       /\ mailActive' = ma
       /\ dockBadge' = dockBadge + 1`,
    ]],
  ],
  M6_capture_guard_skipped_for_chat_reply: [
    "CaptureGuardSuppressesAllPushKinds",
    [[String.raw`/\ ~captureGuard[d]`, String.raw`/\ (~captureGuard[d] \/ pk = "chatReply")`]],
  ],
};

function runTlcSpec(tlaPath) {
  const proc = Bun.spawnSync(["bun", join(REPO_ROOT, "scripts", "run-tlc.mjs"), "--spec", tlaPath], {
    cwd: REPO_ROOT,
    stdout: "pipe",
    stderr: "pipe",
  });
  return { exitCode: proc.exitCode, output: `${proc.stdout.toString()}\n${proc.stderr.toString()}` };
}

const failures = [];
for (const [name, [property, edits]] of Object.entries(MUTANTS)) {
  let mutatedTla = spec;
  const missing = edits.filter(([from]) => mutatedTla.split(from).length !== 2);
  if (missing.length > 0) {
    failures.push(`${name}: ${missing.map(([from]) => from).join(", ")} does not occur exactly once`);
    continue;
  }
  for (const [from, to] of edits) {
    mutatedTla = mutatedTla.replace(from, () => to);
  }
  const dir = mkdtempSync(join(tmpdir(), `attention-lifecycle-${name}-`));
  try {
    const tlaPath = join(dir, "AttentionLifecycle.tla");
    writeFileSync(tlaPath, mutatedTla);
    writeFileSync(join(dir, "AttentionLifecycle.cfg"), cfg);
    const { exitCode, output } = runTlcSpec(tlaPath);
    const violated =
      output.match(/Invariant (\w+) is violated/)?.[1] ??
      output.match(/Temporal property (\w+) was violated/)?.[1] ??
      null;
    const verdict = exitCode !== 0 && violated === property ? "caught" : "NOT CAUGHT";
    console.log(`${name}: expected ${property}, TLC exit ${exitCode}, violated ${violated ?? "none"} -> ${verdict}`);
    if (verdict !== "caught") {
      failures.push(name);
      console.log(output.slice(-3000));
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

if (failures.length > 0) {
  console.error(`attention-lifecycle mutants not caught by their named invariant: ${failures.join(", ")}`);
  process.exit(1);
}
console.log(`All ${Object.keys(MUTANTS).length} AttentionLifecycle mutants caught by their named invariant.`);
