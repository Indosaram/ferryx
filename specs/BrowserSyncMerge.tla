---- MODULE BrowserSyncMerge ----
(*
 * Ferryx Browser Bookmark Sync Merge formal model.
 * Mirrors crates/ferryx-browser/src/browser/sync/merge.rs:
 *   - merge_bookmarks + repair + rescue (lines 131-250)
 *)
EXTENDS Naturals

CONSTANTS
    MaxClock \* e.g. 4

VARIABLES
    d1f1, d1f2,
    d2f1, d2f2,
    clock1, clock2,
    d1Merged, d2Merged

vars == <<d1f1, d1f2, d2f1, d2f2, clock1, clock2, d1Merged, d2Merged>>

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

Init ==
    /\ d1f1 = [parent |-> "f2", ts |-> 1, dev |-> "D1"]
    /\ d1f2 = [parent |-> "OTHER", ts |-> 0, dev |-> "D1"]
    /\ d2f1 = [parent |-> "OTHER", ts |-> 0, dev |-> "D2"]
    /\ d2f2 = [parent |-> "f1", ts |-> 1, dev |-> "D2"]
    /\ clock1 = 2
    /\ clock2 = 2
    /\ d1Merged = FALSE
    /\ d2Merged = FALSE

D1Sync ==
    /\ ~d1Merged
    /\ LET m1 == LwwPick(d1f1, d2f1)
           m2 == LwwPick(d1f2, d2f2)
       IN
       /\ d1f1' = RepairF1(m1, m2, "D1", clock1)
       /\ d1f2' = RepairF2(m1, m2, "D1", clock1)
       /\ d1Merged' = TRUE
       /\ UNCHANGED <<d2f1, d2f2, clock1, clock2, d2Merged>>

D2Sync ==
    /\ ~d2Merged
    /\ LET m1 == LwwPick(d2f1, d1f1)
           m2 == LwwPick(d2f2, d1f2)
       IN
       /\ d2f1' = RepairF1(m1, m2, "D2", clock2)
       /\ d2f2' = RepairF2(m1, m2, "D2", clock2)
       /\ d2Merged' = TRUE
       /\ UNCHANGED <<d1f1, d1f2, clock1, clock2, d1Merged>>

Stutter == UNCHANGED vars

Next ==
    \/ D1Sync
    \/ D2Sync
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
====
