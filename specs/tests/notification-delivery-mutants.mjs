#!/usr/bin/env bun
// Mutation check for specs/NotificationDelivery.tla: each mutant removes one rule of the model,
// and `run-tlc --spec` must reject it with the named property that guards that rule. A mutant
// that survives, or is caught by a different name, fails the check.
//
//   bun specs/tests/notification-delivery-mutants.mjs

import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..", "..");
const spec = readFileSync(join(REPO_ROOT, "specs", "NotificationDelivery.tla"), "utf8");
const cfg = readFileSync(join(REPO_ROOT, "specs", "NotificationDelivery.cfg"), "utf8");

// name -> [the property that must report it, [text to replace, replacement] pairs, "cfg" or "tla"]
const MUTANTS = {
  M1_recall_leaves_bad_banner_record: [
    "TypeOK",
    [[String.raw`live' = [live EXCEPT ![o.p] = "none"]`, String.raw`live' = [live EXCEPT ![o.p] = "gone"]`]],
  ],
  M2_both_withdrawn_watermark_guards_removed: [
    "NoBannerAfterWithdraw",
    [[String.raw`~Newer(o, lastSub[o.p]) \/ Recalled(o)`, "~Newer(o, lastSub[o.p])"], ["superseded == Recalled(o)", "superseded == FALSE"]],
  ],
  M3_stale_recall_applies: ["WithdrawNeverClosesNewer", [["IF Newer(lastSub[o.p], o)", "IF FALSE"]]],
  // The older-banner window also opens in the next two; that invariant is dropped so the recall
  // closing a newer banner is what gets named.
  M4_no_delivery_lock: [
    "WithdrawNeverClosesNewer",
    [["DeliveryLock = TRUE", "DeliveryLock = FALSE"], ["INVARIANT NoBannerAfterWithdraw\n", ""]],
    "cfg",
  ],
  M12_trusts_poll_order: [
    "NoNewDispatchDropped",
    [["Newer(a, b) == IF a.w = b.w THEN a.r > b.r ELSE a.q > b.q\n\nNoIntent ==", "Newer(a, b) == a.q > b.q\n\nNoIntent =="]],
    "tla",
    ["NoBannerAfterWithdraw"],
  ],
  M13_compares_seq_across_pages: [
    "NoNewDispatchDropped",
    [["Newer(a, b) == IF a.w = b.w THEN a.r > b.r ELSE a.q > b.q\n\nNoIntent ==", "Newer(a, b) == a.r > b.r\n\nNoIntent =="]],
  ],
  M5_live_banner_repeated: ["NoDuplicatePerEdge", [["IF live[o.p] = o.c", "IF FALSE"]]],
  M6_primary_always_passes: [
    "SingleNotifier",
    [[String.raw`(w = Primary /\ owner[p] \in {w, NoWin})`, "w = Primary"]],
  ],
  M7_fire_ignores_focus: [
    "NoBannerWhileFocused",
    [[String.raw`IF Gate(w, p) /\ focusedWin # w`, "IF Gate(w, p)"]],
  ],
  M8_same_group_is_an_edge: [
    "NoNotifyOnSameGroup",
    [[String.raw`isEdge == g \in Attention /\ prev # g`, String.raw`isEdge == g \in Attention`]],
  ],
  M9_suppressed_frame_fires: [
    "SuppressedRestoreSilent",
    [[String.raw`fires == isEdge /\ ~sup`, "fires == isEdge"]],
  ],
  M10_only_the_current_leader_arms: [
    "NoMissedEdge",
    [[
      String.raw`THEN Windows \ focusedNow ELSE {}`,
      String.raw`THEN {w \in Windows \ focusedNow : Gate(w, p)} ELSE {}`,
    ]],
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
for (const [name, [property, edits, target = "tla", dropped = []]] of Object.entries(MUTANTS)) {
  const files = { tla: spec, cfg };
  const missing = edits.filter(([from]) => files[target].split(from).length !== 2);
  if (missing.length > 0) {
    failures.push(`${name}: ${missing.map(([from]) => from).join(", ")} does not occur exactly once`);
    continue;
  }
  for (const [from, to] of edits) files[target] = files[target].replace(from, () => to);
  // Invariants the mutant also breaks, dropped so the guarding one is what gets named.
  for (const invariant of dropped) files.cfg = files.cfg.replace(`INVARIANT ${invariant}\n`, "");
  const dir = mkdtempSync(join(tmpdir(), `notification-delivery-${name}-`));
  try {
    const tlaPath = join(dir, "NotificationDelivery.tla");
    writeFileSync(tlaPath, files.tla);
    writeFileSync(join(dir, "NotificationDelivery.cfg"), files.cfg);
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
  console.error(`notification-delivery mutants not caught by their named property: ${failures.join(", ")}`);
  process.exit(1);
}
console.log(`All ${Object.keys(MUTANTS).length} NotificationDelivery mutants caught by their named property.`);
