#!/usr/bin/env bun
// Mutation check for the browser models (runner: spec-mutants.mjs).
//
//   bun specs/tests/browser-mutants.mjs

import { checkMutants } from "./spec-mutants.mjs";

// name -> [the property that must report it, text to replace, replacement, options]
checkMutants("BrowserAgentAuthority", {
  expired_lease_not_dropped: [
    "ExpiredLeaseNeverBlocksClaim",
    "IF leaseOwner[tb] # None /\\ now >= leaseExpires[tb] THEN None ELSE leaseOwner[tb]",
    "leaseOwner[tb]",
  ],
});

checkMutants("BrowserImportStaging", {
  partial_file_ingested: [
    "NoPartialEverIngested",
    "Reads(suffix) == suffix = \".jsonl\"",
    "Reads(suffix) == TRUE",
  ],
});

checkMutants("BrowserTabManager", {
  replaced_page_address_accepted: [
    "SupersededNeverOverwritesUrl",
    "DropsAddress(url) == url = supersededUrl",
    "DropsAddress(url) == FALSE",
  ],
});

checkMutants("BrowserCefIpcOsr", {
  other_generation_frame_accepted: [
    "FramesOnlyFromCurrentBuffer",
    "IF surfaceGen # 0 /\\ g = surfaceGen THEN",
    "IF surfaceGen # 0 THEN",
  ],
  new_buffer_restarts_sequence: [
    "OsrSequenceMonotonic",
    "UNCHANGED <<inOpening, queuedNav, inTabs, frameSeq, presentedGen>>",
    "frameSeq' = 0\n    /\\ UNCHANGED <<inOpening, queuedNav, inTabs, presentedGen>>",
  ],
});

checkMutants("BrowserAgentPipe", {
  replaced_presence_left_open: [
    "AtMostOnePresence",
    "(presences \\ {presenceCtrl}) \\cup {c}",
    "presences \\cup {c}",
  ],
});

checkMutants("BrowserDriverLease", {
  rejected_claim_keeps_admission: [
    "SettledLeasesMatch",
    "roll back admission even if wasRenewal\n               /\\ IF admStillActive THEN",
    "roll back admission even if wasRenewal\n               /\\ IF FALSE THEN",
  ],
  stale_renewal_keeps_admission: [
    "ClaimSettlesBothBrokers",
    "ELSE IF e < TabEffectiveFloor(b) THEN\n               /\\ IF admStillActive THEN",
    "ELSE IF e < TabEffectiveFloor(b) THEN\n               /\\ IF FALSE THEN",
  ],
  granted_after_admission_expired: [
    "ClaimSettlesBothBrokers",
    "ELSE IF admStillActive THEN",
    "ELSE IF TRUE THEN",
  ],
  reclaim_all_does_not_fence_other_tabs: [
    "StaleEpochNeverAccepted",
    "ELSE IF e < TabEffectiveFloor(b) THEN",
    "ELSE IF e < svcTabFloor[b] THEN",
  ],
});

checkMutants("BrowserAdmissionCapture", {
  fifth_captured_browser_admitted: [
    "CapturedBrowsersBounded",
    "/\\ (b \\in captured \\/ Cardinality(captured) < MaxCapturedBrowsers)",
    "/\\ TRUE",
  ],
  fifth_viewer_on_browser_admitted: [
    "ViewersPerBrowserBounded",
    "/\\ viewers[b] < MaxViewersPerBrowser",
    "/\\ viewers[b] <= MaxViewersPerBrowser",
  ],
  capture_event_ignores_browser_id: [
    "NoCaptureWithZeroViewersWhenQuiescent",
    "/\\ producerCapturing' = [producerCapturing EXCEPT ![ev.browser] = ev.capturing]",
    "/\\ producerCapturing' = [b \\in Browsers |-> ev.capturing]",
  ],
  last_unsubscribe_forgets_stop_event: [
    "NoCaptureWithZeroViewersWhenQuiescent",
    "captureQueue' = Append(captureQueue, [browser |-> b, capturing |-> FALSE])",
    "UNCHANGED captureQueue",
  ],
});

checkMutants("BrowserSyncMerge", {
  tab_content_overwrites_placement: [
    "MoveAndNavigateBothSurvive",
    "PickPlacement(a, b) ==\n    IF StampNewer(b.pTs, b.pDev, a.pTs, a.pDev)",
    "PickPlacement(a, b) ==\n    IF StampNewer(b.cTs, b.cDev, a.cTs, a.cDev)",
  ],
  newer_navigation_resurrects_closed_tab: [
    "CloseIsFinal",
    "ELSE IF b.closed THEN\n        [closed |-> TRUE, closedTs |-> b.closedTs, closedDev |-> b.closedDev]",
    "ELSE IF b.closed /\\ StampNewer(b.closedTs, b.closedDev, a.cTs, a.cDev) THEN\n        [closed |-> TRUE, closedTs |-> b.closedTs, closedDev |-> b.closedDev]",
  ],
  tab_tie_break_dropped: [
    "TabRegistersConvergeAfterMutualSync",
    "StampNewer(tsA, devA, tsB, devB) ==\n    \\/ tsA > tsB\n    \\/ (tsA = tsB /\\ devA = \"D2\" /\\ devB = \"D1\")",
    "StampNewer(tsA, devA, tsB, devB) ==\n    tsA > tsB",
  ],
});

checkMutants("BrowserTabHandoff", {
  synced_tab_wakes_on_arrival: [
    "SyncedTabArrivesAsleep",
    "    /\\ syncReceived' = TRUE\n    /\\ localState' = \"asleep\"",
    "    /\\ syncReceived' = TRUE\n    /\\ localState' = \"liveLocal\"",
  ],
  foreign_localhost_opens_locally: [
    "ForeignLocalhostNeverOpensLocally",
    "    /\\ IF tabKind = \"foreignLocalhost\" THEN",
    "    /\\ IF FALSE THEN",
  ],
  remote_nav_overwrites_live_tab: [
    "LivePageNeverAutoNavigated",
    "    /\\ IF localState = \"liveLocal\" THEN\n           /\\ pendingNavBanner' = TRUE\n           /\\ UNCHANGED <<liveUrl, forcedLiveNav>>",
    "    /\\ IF localState = \"liveLocal\" THEN\n           /\\ liveUrl' = 2\n           /\\ forcedLiveNav' = TRUE\n           /\\ UNCHANGED pendingNavBanner",
  ],
  remote_close_evicts_protected_live_tab: [
    "ProtectedLiveTabNeverRemotelyEvicted",
    "    /\\ IF localState = \"liveLocal\" /\\ protectedLive THEN\n           /\\ remotelyClosedMark' = TRUE\n           /\\ UNCHANGED <<localState, liveUrl, pendingNavBanner, evictedProtected>>",
    "    /\\ IF FALSE THEN\n           /\\ remotelyClosedMark' = TRUE\n           /\\ UNCHANGED <<localState, liveUrl, pendingNavBanner, evictedProtected>>",
    {
      also: [
        [
          "           /\\ UNCHANGED <<remotelyClosedMark, evictedProtected>>",
          "           /\\ evictedProtected' = (localState = \"liveLocal\" /\\ protectedLive)\n           /\\ UNCHANGED remotelyClosedMark",
        ],
      ],
    },
  ],
  undo_remote_close_reuses_old_tab_id: [
    "UndoRemoteCloseCreatesNewTabId",
    "    /\\ localTabId' = 2\n    /\\ reopenedSameId' = (2 = localTabId)",
    "    /\\ localTabId' = localTabId\n    /\\ reopenedSameId' = (localTabId = localTabId)",
  ],
});
