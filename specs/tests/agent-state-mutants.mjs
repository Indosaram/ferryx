#!/usr/bin/env bun
// Mutation check for specs/AgentState.tla: each mutant breaks one precedence rule of the model,
// and `run-tlc --spec` must reject it with the named property that guards that rule. A mutant
// that survives, or is caught by a different name, fails the check.
//
//   bun specs/tests/agent-state-mutants.mjs

import { checkMutants } from "./spec-mutants.mjs";

// name -> [the property that must report it, text to replace, replacement]
const MUTANTS = {
  M1_protocol_over_agent: [
    "ProtocolNeverOverridesAgent",
    `(IF cur.present /\\ cur.origin = "Agent" THEN Keep(cur)`,
    `(IF FALSE THEN Keep(cur)`,
  ],
  M2_discovery_lifts_manual_reset: [
    "NoClobberAuthoritative",
    `IF ProviderReport(cur.origin) \\/ cur.origin = "ManualReset"`,
    `IF ProviderReport(cur.origin)`,
  ],
  M3_same_agent_sighting_relabels_live_report: [
    "NoClobberAuthoritative",
    `ELSE IF released THEN Put("relabel", Relabel(cur, "ProcessObserved", TRUE))`,
    `ELSE IF released \\/ ~inp.other THEN Put("relabel", Relabel(cur, "ProcessObserved", TRUE))`,
  ],
  M4_first_sighting_runs: [
    "NoRunningWithoutReport",
    `(IF inp.sighted THEN Put("replace", Idle("ProcessObserved")) ELSE Keep(cur))`,
    `(IF inp.sighted THEN Put("replace", Act("ProcessObserved", "working", "none", "none")) ELSE Keep(cur))`,
  ],
  M5_discovery_claims_activity: [
    "DiscoveryNamesOnly",
    `THEN cur.origin ELSE "ProcessDiscovered",`,
    `THEN cur.origin ELSE "Protocol",`,
  ],
  M6_release_always_error: [
    "OutcomeOnlyWhenReported",
    `THEN "error" ELSE "none",`,
    `THEN "error" ELSE "error",`,
  ],
  M7_remote_release_keeps_word: [
    "StateWellFormed",
    `ELSE Put("replace", Idle("ProcessReleased")))`,
    `ELSE Put("replace", [cur EXCEPT !.origin = "ProcessReleased"]))`,
  ],
  S1_sighting_keeps_dead_turn_error: [
    "SightingCarriesNoActivity",
    `Relabel(cur, "ProcessObserved", TRUE)`,
    `Relabel(cur, "ProcessObserved", FALSE)`,
  ],
  S2_legacy_snapshot_replaces: [
    "LegacyReplayKeepsState",
    `ELSE IF inp.snapshot \\/ inp.unchanged THEN Keep(cur)`,
    `ELSE IF inp.unchanged THEN Keep(cur)`,
  ],
  S3_protocol_clear_never_releases: [
    "ProtocolClearReleasesOwn",
    `ELSE IF cur.present /\\ cur.origin = "Protocol" THEN Put("replace", Idle("ProcessObserved"))`,
    `ELSE IF FALSE THEN Put("replace", Idle("ProcessObserved"))`,
  ],
  S4_released_sighting_becomes_agent: [
    "SightingCarriesNoActivity",
    `Relabel(cur, "ProcessObserved", TRUE)`,
    `Relabel(cur, "Agent", TRUE)`,
  ],
  S5_manual_reset_ignored: [
    "ManualResetReleases",
    `[] inp.event = "manual_reset" -> Put("replace", Idle("ManualReset"))`,
    `[] inp.event = "manual_reset" -> Keep(cur)`,
  ],
  N1_release_drops_dead_turn_error: [
    "MidTurnReleaseIsError",
    `THEN "error" ELSE "none",`,
    `THEN "none" ELSE "none",`,
  ],
  N3_discovery_ignores_live_identity: [
    "DiscoveryKeepsLiveIdentity",
    `ELSE IF inp.live THEN Keep(cur)`,
    `ELSE IF FALSE THEN Keep(cur)`,
  ],
  N4_other_agent_sighting_renames_live_report: [
    "OtherSightingKeepsLiveReport",
    `rename == inp.other /\\ (inp.replaced \\/ released \\/ ~ProviderReport(cur.origin))`,
    `rename == inp.other`,
  ],
  N5_report_ignored_after_manual_reset: [
    "ReportAlwaysApplies",
    `CASE inp.event = "report" -> Put("incoming", inp.frame)`,
    `CASE inp.event = "report" -> (IF cur.present /\\ cur.origin = "ManualReset" THEN Keep(cur) ELSE Put("incoming", inp.frame))`,
  ],
};

checkMutants("AgentState", MUTANTS);
