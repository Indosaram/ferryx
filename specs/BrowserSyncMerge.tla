---- MODULE BrowserSyncMerge ----
(*
 * Ferryx Browser Sync Merge formal model.
 * Mirrors:
 *   - crates/ferryx-browser/src/browser/sync/merge.rs:
 *       merge_bookmarks + repair + rescue
 *   - crates/ferryx-browser/src/browser/sync/shared_merge.rs:
 *       merge_tab (independent placement and content LWW registers + final close tombstone)
 *)
EXTENDS Naturals

CONSTANTS
    MaxClock \* e.g. 4

VARIABLES
    d1f1, d1f2,
    d2f1, d2f2,
    clock1, clock2,
    d1Merged, d2Merged,
    tabScenario,
    d1Tab, d2Tab,
    d1TabSynced, d2TabSynced,
    tabClosedEver

vars == <<
    d1f1, d1f2, d2f1, d2f2, clock1, clock2, d1Merged, d2Merged,
    tabScenario, d1Tab, d2Tab, d1TabSynced, d2TabSynced, tabClosedEver
>>

Newer(a, b) ==
    \/ a.ts > b.ts
    \/ (a.ts = b.ts /\ a.dev = "D2" /\ b.dev = "D1")

LwwPick(a, b) == IF Newer(b, a) THEN b ELSE a

Max2(a, b) == IF a >= b THEN a ELSE b

RepairF1(f1, f2, localDev, now) ==
    IF f1.parent = "f2" /\ f2.parent = "f1" THEN
        IF f1.ts < f2.ts \/ (f1.ts = f2.ts /\ (f1.dev = "D1" \/ f2.dev = "D2")) THEN
            [parent |-> "OTHER", ts |-> Max2(now, f1.ts + 1), dev |-> localDev]
        ELSE f1
    ELSE f1

RepairF2(f1, f2, localDev, now) ==
    IF f1.parent = "f2" /\ f2.parent = "f1" THEN
        IF ~(f1.ts < f2.ts \/ (f1.ts = f2.ts /\ (f1.dev = "D1" \/ f2.dev = "D2"))) THEN
            [parent |-> "OTHER", ts |-> Max2(now, f2.ts + 1), dev |-> localDev]
        ELSE f2
    ELSE f2

\* ---- Shared Tab Registers (placement, content, final close) ----

StampNewer(tsA, devA, tsB, devB) ==
    \/ tsA > tsB
    \/ (tsA = tsB /\ devA = "D2" /\ devB = "D1")

PickPlacement(a, b) ==
    IF StampNewer(b.pTs, b.pDev, a.pTs, a.pDev)
    THEN [space |-> b.space, pTs |-> b.pTs, pDev |-> b.pDev]
    ELSE [space |-> a.space, pTs |-> a.pTs, pDev |-> a.pDev]

PickContent(a, b) ==
    IF StampNewer(b.cTs, b.cDev, a.cTs, a.cDev)
    THEN [url |-> b.url, cTs |-> b.cTs, cDev |-> b.cDev]
    ELSE [url |-> a.url, cTs |-> a.cTs, cDev |-> a.cDev]

PickClosed(a, b) ==
    IF a.closed /\ b.closed THEN
        IF StampNewer(b.closedTs, b.closedDev, a.closedTs, a.closedDev)
        THEN [closed |-> TRUE, closedTs |-> b.closedTs, closedDev |-> b.closedDev]
        ELSE [closed |-> TRUE, closedTs |-> a.closedTs, closedDev |-> a.closedDev]
    ELSE IF b.closed THEN
        [closed |-> TRUE, closedTs |-> b.closedTs, closedDev |-> b.closedDev]
    ELSE IF a.closed THEN
        [closed |-> TRUE, closedTs |-> a.closedTs, closedDev |-> a.closedDev]
    ELSE
        [closed |-> FALSE, closedTs |-> 0, closedDev |-> "D1"]

MergeTab(a, b) ==
    LET p == PickPlacement(a, b)
        c == PickContent(a, b)
        k == PickClosed(a, b)
    IN [
        space     |-> p.space,
        pTs       |-> p.pTs,
        pDev      |-> p.pDev,
        url       |-> c.url,
        cTs       |-> c.cTs,
        cDev      |-> c.cDev,
        closed    |-> k.closed,
        closedTs  |-> k.closedTs,
        closedDev |-> k.closedDev
    ]

InitTab ==
    \/ /\ tabScenario = "MoveAndNav"
       /\ d1Tab = [space |-> "S2", pTs |-> 1, pDev |-> "D1",
                   url |-> "U1", cTs |-> 0, cDev |-> "D1",
                   closed |-> FALSE, closedTs |-> 0, closedDev |-> "D1"]
       /\ d2Tab = [space |-> "S1", pTs |-> 0, pDev |-> "D1",
                   url |-> "U2", cTs |-> 2, cDev |-> "D2",
                   closed |-> FALSE, closedTs |-> 0, closedDev |-> "D1"]
       /\ tabClosedEver = FALSE
    \/ /\ tabScenario = "CloseAndNav"
       /\ d1Tab = [space |-> "S1", pTs |-> 0, pDev |-> "D1",
                   url |-> "U1", cTs |-> 0, cDev |-> "D1",
                   closed |-> TRUE, closedTs |-> 1, closedDev |-> "D1"]
       /\ d2Tab = [space |-> "S2", pTs |-> 2, pDev |-> "D2",
                   url |-> "U2", cTs |-> 2, cDev |-> "D2",
                   closed |-> FALSE, closedTs |-> 0, closedDev |-> "D1"]
       /\ tabClosedEver = TRUE
    \/ /\ tabScenario = "ConcurrentMoves"
       /\ d1Tab = [space |-> "S1", pTs |-> 1, pDev |-> "D1",
                   url |-> "U1", cTs |-> 0, cDev |-> "D1",
                   closed |-> FALSE, closedTs |-> 0, closedDev |-> "D1"]
       /\ d2Tab = [space |-> "S2", pTs |-> 1, pDev |-> "D2",
                   url |-> "U1", cTs |-> 0, cDev |-> "D1",
                   closed |-> FALSE, closedTs |-> 0, closedDev |-> "D1"]
       /\ tabClosedEver = FALSE

Init ==
    /\ d1f1 = [parent |-> "f2", ts |-> 1, dev |-> "D1"]
    /\ d1f2 = [parent |-> "OTHER", ts |-> 0, dev |-> "D1"]
    /\ d2f1 = [parent |-> "OTHER", ts |-> 0, dev |-> "D2"]
    /\ d2f2 = [parent |-> "f1", ts |-> 1, dev |-> "D2"]
    /\ clock1 = 2
    /\ clock2 = 2
    /\ d1Merged = FALSE
    /\ d2Merged = FALSE
    /\ InitTab
    /\ d1TabSynced = FALSE
    /\ d2TabSynced = FALSE

D1Sync ==
    /\ ~d1Merged
    /\ LET m1 == LwwPick(d1f1, d2f1)
           m2 == LwwPick(d1f2, d2f2)
       IN
       /\ d1f1' = RepairF1(m1, m2, "D1", clock1)
       /\ d1f2' = RepairF2(m1, m2, "D1", clock1)
       /\ d1Merged' = TRUE
       /\ UNCHANGED <<d2f1, d2f2, clock1, clock2, d2Merged,
                      tabScenario, d1Tab, d2Tab, d1TabSynced, d2TabSynced, tabClosedEver>>

D2Sync ==
    /\ ~d2Merged
    /\ LET m1 == LwwPick(d2f1, d1f1)
           m2 == LwwPick(d2f2, d1f2)
       IN
       /\ d2f1' = RepairF1(m1, m2, "D2", clock2)
       /\ d2f2' = RepairF2(m1, m2, "D2", clock2)
       /\ d2Merged' = TRUE
       /\ UNCHANGED <<d1f1, d1f2, clock1, clock2, d1Merged,
                      tabScenario, d1Tab, d2Tab, d1TabSynced, d2TabSynced, tabClosedEver>>

D1TabSync ==
    /\ ~d1TabSynced
    /\ d1Tab' = MergeTab(d1Tab, d2Tab)
    /\ d1TabSynced' = TRUE
    /\ UNCHANGED <<d1f1, d1f2, d2f1, d2f2, clock1, clock2, d1Merged, d2Merged,
                   tabScenario, d2Tab, d2TabSynced, tabClosedEver>>

D2TabSync ==
    /\ ~d2TabSynced
    /\ d2Tab' = MergeTab(d2Tab, d1Tab)
    /\ d2TabSynced' = TRUE
    /\ UNCHANGED <<d1f1, d1f2, d2f1, d2f2, clock1, clock2, d1Merged, d2Merged,
                   tabScenario, d1Tab, d1TabSynced, tabClosedEver>>

Stutter == UNCHANGED vars

Next ==
    \/ D1Sync
    \/ D2Sync
    \/ D1TabSync
    \/ D2TabSync
    \/ Stutter

Spec == Init /\ [][Next]_vars

\* ---- Safety Invariants ----
NoCycles ==
    /\ ~(d1f1.parent = "f2" /\ d1f2.parent = "f1")
    /\ ~(d2f1.parent = "f2" /\ d2f2.parent = "f1")

IdenticalRecordAfterMutualSync ==
    (d1Merged /\ d2Merged) => (d1f1 = d2f1 /\ d1f2 = d2f2)

ParentsConvergeAfterMutualSync ==
    (d1Merged /\ d2Merged) => (d1f1.parent = d2f1.parent /\ d1f2.parent = d2f2.parent)

CloseIsFinal ==
    /\ (tabClosedEver /\ d1TabSynced) => d1Tab.closed
    /\ (tabClosedEver /\ d2TabSynced) => d2Tab.closed

MoveAndNavigateBothSurvive ==
    /\ (tabScenario = "MoveAndNav" /\ d1TabSynced) =>
           (d1Tab.space = "S2" /\ d1Tab.url = "U2")
    /\ (tabScenario = "MoveAndNav" /\ d2TabSynced) =>
           (d2Tab.space = "S2" /\ d2Tab.url = "U2")

TabRegistersConvergeAfterMutualSync ==
    (d1TabSynced /\ d2TabSynced) => (d1Tab = d2Tab)
====
