---- MODULE BrowserAgentAuthority ----
(*
 * Ferryx Browser Agent Authority formal model.
 * Mirrors src-tauri/src/browser/agent/authority.rs & service.rs (post-#73/#83):
 *   - claim_tab_lease checks standing == Active, calls self.expire(now),
 *     and returns the tab's own lease.epoch on TabLeaseBusy.
 *)
EXTENDS Naturals

CONSTANTS
    Controllers,  \* e.g. {"c1", "c2"}
    Tabs,         \* e.g. {"t1"}
    MaxTime,      \* e.g. 3
    LeaseTTL      \* e.g. 2

None == "None"
CtrlOrNone == Controllers \cup {None}

VARIABLES
    now,            \* 0..MaxTime
    standing,       \* [Controllers -> {"Unpaired", "Active", "Revoked"}]
    reclaimed,      \* SUBSET Tabs
    leaseOwner,     \* [Tabs -> CtrlOrNone]
    leaseExpires,   \* [Tabs -> 0..(MaxTime + LeaseTTL)]
    leaseEpoch,     \* [Tabs -> 0..10]
    nextLeaseEpoch, \* 0..10
    lastClaimError  \* "Ok" | "Revoked" | "BusyOnExpired" | "BusyOnLive" | "Reclaimed"

vars == <<now, standing, reclaimed, leaseOwner, leaseExpires, leaseEpoch, nextLeaseEpoch, lastClaimError>>

TypeOK ==
    /\ now \in 0..MaxTime
    /\ standing \in [Controllers -> {"Unpaired", "Active", "Revoked"}]
    /\ reclaimed \subseteq Tabs
    /\ leaseOwner \in [Tabs -> CtrlOrNone]
    /\ leaseExpires \in [Tabs -> 0..(MaxTime + LeaseTTL)]
    /\ leaseEpoch \in [Tabs -> 0..10]
    /\ nextLeaseEpoch \in 0..10
    /\ lastClaimError \in {"Ok", "Revoked", "BusyOnExpired", "BusyOnLive", "Reclaimed"}

Init ==
    /\ now = 0
    /\ standing = [c \in Controllers |-> "Active"]
    /\ reclaimed = {}
    /\ leaseOwner = [t \in Tabs |-> None]
    /\ leaseExpires = [t \in Tabs |-> 0]
    /\ leaseEpoch = [t \in Tabs |-> 0]
    /\ nextLeaseEpoch = 0
    /\ lastClaimError = "Ok"

\* claim_tab_lease enforces Active standing and expires stale leases before checking TabLeaseBusy
ClaimTabLease(c, t) ==
    /\ c \in Controllers
    /\ t \in Tabs
    /\ nextLeaseEpoch < 6
    /\ IF standing[c] # "Active" THEN
           /\ lastClaimError' = "Revoked"
           /\ UNCHANGED <<now, standing, reclaimed, leaseOwner, leaseExpires, leaseEpoch, nextLeaseEpoch>>
       ELSE
           LET liveOwner == [tb \in Tabs |-> IF leaseOwner[tb] # None /\ now >= leaseExpires[tb] THEN None ELSE leaseOwner[tb]] IN
           IF t \in reclaimed THEN
               /\ leaseOwner' = liveOwner
               /\ lastClaimError' = "Reclaimed"
               /\ UNCHANGED <<now, standing, reclaimed, leaseExpires, leaseEpoch, nextLeaseEpoch>>
           ELSE IF liveOwner[t] # None /\ liveOwner[t] # c THEN
               /\ leaseOwner' = liveOwner
               /\ lastClaimError' = IF now >= leaseExpires[t] THEN "BusyOnExpired" ELSE "BusyOnLive"
               /\ UNCHANGED <<now, standing, reclaimed, leaseExpires, leaseEpoch, nextLeaseEpoch>>
           ELSE IF liveOwner[t] = c THEN
               /\ leaseOwner' = liveOwner
               /\ leaseExpires' = [leaseExpires EXCEPT ![t] = now + LeaseTTL]
               /\ lastClaimError' = "Ok"
               /\ UNCHANGED <<now, standing, reclaimed, leaseEpoch, nextLeaseEpoch>>
           ELSE
               /\ nextLeaseEpoch' = nextLeaseEpoch + 1
               /\ leaseOwner' = [liveOwner EXCEPT ![t] = c]
               /\ leaseExpires' = [leaseExpires EXCEPT ![t] = now + LeaseTTL]
               /\ leaseEpoch' = [leaseEpoch EXCEPT ![t] = nextLeaseEpoch + 1]
               /\ lastClaimError' = "Ok"
               /\ UNCHANGED <<now, standing, reclaimed>>

Revoke(c) ==
    /\ c \in Controllers
    /\ standing[c] = "Active"
    /\ standing' = [standing EXCEPT ![c] = "Revoked"]
    /\ leaseOwner' = [t \in Tabs |-> IF leaseOwner[t] = c THEN None ELSE leaseOwner[t]]
    /\ lastClaimError' = "Ok"
    /\ UNCHANGED <<now, reclaimed, leaseExpires, leaseEpoch, nextLeaseEpoch>>

Reclaim(t) ==
    /\ t \in Tabs
    /\ reclaimed' = reclaimed \cup {t}
    /\ leaseOwner' = [leaseOwner EXCEPT ![t] = None]
    /\ lastClaimError' = "Ok"
    /\ UNCHANGED <<now, standing, leaseExpires, leaseEpoch, nextLeaseEpoch>>

Resume(t) ==
    /\ t \in Tabs
    /\ t \in reclaimed
    /\ reclaimed' = reclaimed \ {t}
    /\ lastClaimError' = "Ok"
    /\ UNCHANGED <<now, standing, leaseOwner, leaseExpires, leaseEpoch, nextLeaseEpoch>>

Tick ==
    /\ now < MaxTime
    /\ now' = now + 1
    /\ lastClaimError' = "Ok"
    /\ UNCHANGED <<standing, reclaimed, leaseOwner, leaseExpires, leaseEpoch, nextLeaseEpoch>>

Stutter == UNCHANGED vars

Next ==
    \/ \E c \in Controllers, t \in Tabs : ClaimTabLease(c, t)
    \/ \E c \in Controllers : Revoke(c)
    \/ \E t \in Tabs : Reclaim(t)
    \/ \E t \in Tabs : Resume(t)
    \/ Tick
    \/ Stutter

Spec == Init /\ [][Next]_vars

\* ---- Safety Invariants ----
ReclaimedTabHoldsNoLease ==
    \A t \in Tabs : (t \in reclaimed) => (leaseOwner[t] = None)

ExpiredLeaseNeverBlocksClaim ==
    lastClaimError # "BusyOnExpired"

RevokedControllerHoldsNoLease ==
    \A t \in Tabs : (leaseOwner[t] # None) => (standing[leaseOwner[t]] = "Active")
====
