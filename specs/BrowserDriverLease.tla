---- MODULE BrowserDriverLease ----
(*
 * Ferryx Browser formal model for dual-broker per-tab remote driver lease synchronization.
 * Mirrors:
 *   - Gateway admission broker: src-tauri/src/remote/browser_admission.rs (DriverBroker)
 *   - Service driver broker:    crates/ferryx-browser/src/browser/remote_driver.rs (RemoteDriverBroker)
 *   - Async WS handshake:       src-tauri/src/remote/browser_ws.rs (claim_driver)
 *
 * Key properties modeled:
 *   - Active leases are keyed by browserId (one driver per tab, up to MaxGlobalDrivers per machine).
 *   - Epochs are minted from one counter, but forced epochs on tab b are fenced only against
 *     Max2(svcTabFloor[b], svcReclaimAllFloor) so out-of-order claims across tabs still succeed.
 *   - DesktopReclaimTab(b) reclaims only tab b and raises b's floor; DesktopReclaimAll reclaims
 *     all tabs and raises svcReclaimAllFloor for every tab.
 *)
EXTENDS Naturals, FiniteSets

CONSTANTS
    Clients,          \* e.g. {"c1", "c2"} representing (device_id, connection_id, subscription_id)
    Browsers,         \* e.g. {"b1", "b2"}
    MaxEpoch,         \* e.g. 3
    MaxGlobalDrivers  \* e.g. 2 (models MAX_GLOBAL_DRIVERS = 8 at tractable scale)

None == "None"
ClientOrNone == Clients \cup {None}
BrowserOrNone == Browsers \cup {None}

VARIABLES
    admEpochCounter,    \* 1..(MaxEpoch + 1)
    admOwner,           \* [Browsers -> ClientOrNone]
    admLeaseEpoch,      \* [Browsers -> 0..MaxEpoch]

    svcEpochCounter,    \* 1..(MaxEpoch + 1)
    svcOwner,           \* [Browsers -> ClientOrNone]
    svcLeaseEpoch,      \* [Browsers -> 0..MaxEpoch]
    svcTabFloor,        \* [Browsers -> 1..(MaxEpoch + 1)] per-tab minimum next forced epoch
    svcReclaimAllFloor, \* 0..(MaxEpoch + 1) global floor raised by DesktopReclaimAll
    svcReclaimed,       \* SUBSET Browsers currently marked reclaimed on service broker

    wsLeaseEpoch,       \* [Clients -> 0..MaxEpoch]
    inflight            \* [Clients -> [active: BOOLEAN, browser: BrowserOrNone, epoch: 0..MaxEpoch, wasRenewal: BOOLEAN]]

vars == <<admEpochCounter, admOwner, admLeaseEpoch,
          svcEpochCounter, svcOwner, svcLeaseEpoch,
          svcTabFloor, svcReclaimAllFloor, svcReclaimed,
          wsLeaseEpoch, inflight>>

TypeOK ==
    /\ admEpochCounter \in 1..(MaxEpoch + 1)
    /\ admOwner \in [Browsers -> ClientOrNone]
    /\ admLeaseEpoch \in [Browsers -> 0..MaxEpoch]
    /\ svcEpochCounter \in 1..(MaxEpoch + 1)
    /\ svcOwner \in [Browsers -> ClientOrNone]
    /\ svcLeaseEpoch \in [Browsers -> 0..MaxEpoch]
    /\ svcTabFloor \in [Browsers -> 1..(MaxEpoch + 1)]
    /\ svcReclaimAllFloor \in 0..(MaxEpoch + 1)
    /\ svcReclaimed \subseteq Browsers
    /\ wsLeaseEpoch \in [Clients -> 0..MaxEpoch]
    /\ \A c \in Clients :
        /\ inflight[c].active \in BOOLEAN
        /\ inflight[c].browser \in BrowserOrNone
        /\ inflight[c].epoch \in 0..MaxEpoch
        /\ inflight[c].wasRenewal \in BOOLEAN

Init ==
    /\ admEpochCounter = 1
    /\ admOwner = [b \in Browsers |-> None]
    /\ admLeaseEpoch = [b \in Browsers |-> 0]
    /\ svcEpochCounter = 1
    /\ svcOwner = [b \in Browsers |-> None]
    /\ svcLeaseEpoch = [b \in Browsers |-> 0]
    /\ svcTabFloor = [b \in Browsers |-> 1]
    /\ svcReclaimAllFloor = 0
    /\ svcReclaimed = {}
    /\ wsLeaseEpoch = [c \in Clients |-> 0]
    /\ inflight = [c \in Clients |-> [active |-> FALSE, browser |-> None, epoch |-> 0, wasRenewal |-> FALSE]]

Max2(a, b) == IF a >= b THEN a ELSE b
ActiveCount(owners) == Cardinality({b \in Browsers : owners[b] # None})
TabEffectiveFloor(b) == Max2(svcTabFloor[b], svcReclaimAllFloor)

\* Phase 1: admission.broker.claim_driver keys leases by browserId, enforces one tab per subscription
\* and MaxGlobalDrivers, and requires exact owner + browser match on renewal.
StartClaim(c, b) ==
    /\ c \in Clients
    /\ b \in Browsers
    /\ ~inflight[c].active
    /\ IF admOwner[b] # None THEN
           /\ admOwner[b] = c
           /\ UNCHANGED <<admEpochCounter, admOwner, admLeaseEpoch>>
           /\ inflight' = [inflight EXCEPT ![c] = [
                  active |-> TRUE,
                  browser |-> b,
                  epoch |-> admLeaseEpoch[b],
                  wasRenewal |-> (wsLeaseEpoch[c] = admLeaseEpoch[b])
              ]]
       ELSE
           /\ ~(\E other \in Browsers : admOwner[other] = c)
           /\ ActiveCount(admOwner) < MaxGlobalDrivers
           /\ LET base == Max2(admEpochCounter, svcEpochCounter) IN
              /\ base <= MaxEpoch
              /\ admEpochCounter' = base + 1
              /\ admOwner' = [admOwner EXCEPT ![b] = c]
              /\ admLeaseEpoch' = [admLeaseEpoch EXCEPT ![b] = base]
              /\ inflight' = [inflight EXCEPT ![c] = [
                     active |-> TRUE,
                     browser |-> b,
                     epoch |-> base,
                     wasRenewal |-> (wsLeaseEpoch[c] = base)
                 ]]
    /\ UNCHANGED <<svcEpochCounter, svcOwner, svcLeaseEpoch,
                   svcTabFloor, svcReclaimAllFloor, svcReclaimed, wsLeaseEpoch>>

\* Phase 2: backend.claim_driver + post-await admission revalidation & ownership-rejection rollback
CompleteClaim(c) ==
    /\ c \in Clients
    /\ inflight[c].active
    /\ LET b == inflight[c].browser
           e == inflight[c].epoch
           admStillActive == (admOwner[b] = c /\ admLeaseEpoch[b] = e)
           \* A failed claim ends the lease the socket holds only when it was renewing it
           lostEpoch == IF inflight[c].wasRenewal THEN [wsLeaseEpoch EXCEPT ![c] = 0] ELSE wsLeaseEpoch
       IN
       IF svcOwner[b] # None THEN
           IF svcOwner[b] = c /\ e = svcLeaseEpoch[b] THEN
               IF admStillActive THEN
                   /\ wsLeaseEpoch' = [wsLeaseEpoch EXCEPT ![c] = e]
                   /\ inflight' = [inflight EXCEPT ![c] = [active |-> FALSE, browser |-> None, epoch |-> 0, wasRenewal |-> FALSE]]
                   /\ UNCHANGED <<admEpochCounter, admOwner, admLeaseEpoch,
                                  svcEpochCounter, svcOwner, svcLeaseEpoch,
                                  svcTabFloor, svcReclaimAllFloor, svcReclaimed>>
               ELSE
                   \* Admission expired during await: release backend lease
                   /\ svcOwner' = [svcOwner EXCEPT ![b] = None]
                   /\ svcLeaseEpoch' = [svcLeaseEpoch EXCEPT ![b] = 0]
                   /\ wsLeaseEpoch' = lostEpoch
                   /\ inflight' = [inflight EXCEPT ![c] = [active |-> FALSE, browser |-> None, epoch |-> 0, wasRenewal |-> FALSE]]
                   /\ UNCHANGED <<admEpochCounter, admOwner, admLeaseEpoch,
                                  svcEpochCounter, svcTabFloor, svcReclaimAllFloor, svcReclaimed>>
           ELSE
               \* Backend rejected ownership: roll back admission even if wasRenewal
               /\ IF admStillActive THEN
                      /\ admOwner' = [admOwner EXCEPT ![b] = None]
                      /\ admLeaseEpoch' = [admLeaseEpoch EXCEPT ![b] = 0]
                  ELSE
                      UNCHANGED <<admOwner, admLeaseEpoch>>
               /\ wsLeaseEpoch' = lostEpoch
               /\ inflight' = [inflight EXCEPT ![c] = [active |-> FALSE, browser |-> None, epoch |-> 0, wasRenewal |-> FALSE]]
               /\ UNCHANGED <<admEpochCounter, svcEpochCounter, svcOwner, svcLeaseEpoch,
                              svcTabFloor, svcReclaimAllFloor, svcReclaimed>>
       ELSE
           IF (\E other \in Browsers : svcOwner[other] = c) \/ ActiveCount(svcOwner) >= MaxGlobalDrivers THEN
               \* Backend rejected ownership or global driver cap: roll back admission
               /\ IF admStillActive THEN
                      /\ admOwner' = [admOwner EXCEPT ![b] = None]
                      /\ admLeaseEpoch' = [admLeaseEpoch EXCEPT ![b] = 0]
                  ELSE
                      UNCHANGED <<admOwner, admLeaseEpoch>>
               /\ wsLeaseEpoch' = lostEpoch
               /\ inflight' = [inflight EXCEPT ![c] = [active |-> FALSE, browser |-> None, epoch |-> 0, wasRenewal |-> FALSE]]
               /\ UNCHANGED <<admEpochCounter, svcEpochCounter, svcOwner, svcLeaseEpoch,
                              svcTabFloor, svcReclaimAllFloor, svcReclaimed>>
           ELSE IF e < TabEffectiveFloor(b) THEN
               /\ IF admStillActive THEN
                      /\ admOwner' = [admOwner EXCEPT ![b] = None]
                      /\ admLeaseEpoch' = [admLeaseEpoch EXCEPT ![b] = 0]
                  ELSE
                      UNCHANGED <<admOwner, admLeaseEpoch>>
               /\ wsLeaseEpoch' = lostEpoch
               /\ inflight' = [inflight EXCEPT ![c] = [active |-> FALSE, browser |-> None, epoch |-> 0, wasRenewal |-> FALSE]]
               /\ UNCHANGED <<admEpochCounter, svcEpochCounter, svcOwner, svcLeaseEpoch,
                              svcTabFloor, svcReclaimAllFloor, svcReclaimed>>
           ELSE IF admStillActive THEN
               /\ svcReclaimed' = svcReclaimed \ {b}
               /\ svcTabFloor' = [svcTabFloor EXCEPT ![b] = Max2(@, e + 1)]
               /\ svcEpochCounter' = Max2(svcEpochCounter, e + 1)
               /\ svcOwner' = [svcOwner EXCEPT ![b] = c]
               /\ svcLeaseEpoch' = [svcLeaseEpoch EXCEPT ![b] = e]
               /\ wsLeaseEpoch' = [wsLeaseEpoch EXCEPT ![c] = e]
               /\ inflight' = [inflight EXCEPT ![c] = [active |-> FALSE, browser |-> None, epoch |-> 0, wasRenewal |-> FALSE]]
               /\ UNCHANGED <<admEpochCounter, admOwner, admLeaseEpoch, svcReclaimAllFloor>>
           ELSE
               \* Admission expired while backend.claim_driver().await was in flight:
               \* backend grants then browser_ws immediately releases backend lease
               /\ svcReclaimed' = svcReclaimed \ {b}
               /\ svcTabFloor' = [svcTabFloor EXCEPT ![b] = Max2(@, e + 1)]
               /\ svcEpochCounter' = Max2(svcEpochCounter, e + 1)
               /\ svcOwner' = [svcOwner EXCEPT ![b] = None]
               /\ svcLeaseEpoch' = [svcLeaseEpoch EXCEPT ![b] = 0]
               /\ wsLeaseEpoch' = lostEpoch
               /\ inflight' = [inflight EXCEPT ![c] = [active |-> FALSE, browser |-> None, epoch |-> 0, wasRenewal |-> FALSE]]
               /\ UNCHANGED <<admEpochCounter, admOwner, admLeaseEpoch, svcReclaimAllFloor>>

\* Per-tab desktop reclaim clears only tab b and raises only tab b's epoch floor.
DesktopReclaimTab(b) ==
    /\ b \in Browsers
    /\ svcEpochCounter <= MaxEpoch
    /\ admOwner' = [admOwner EXCEPT ![b] = None]
    /\ admLeaseEpoch' = [admLeaseEpoch EXCEPT ![b] = 0]
    /\ svcOwner' = [svcOwner EXCEPT ![b] = None]
    /\ svcLeaseEpoch' = [svcLeaseEpoch EXCEPT ![b] = 0]
    /\ svcReclaimed' = svcReclaimed \cup {b}
    /\ svcTabFloor' = [svcTabFloor EXCEPT ![b] = Max2(@, svcEpochCounter + 1)]
    /\ svcEpochCounter' = svcEpochCounter + 1
    /\ UNCHANGED <<admEpochCounter, svcReclaimAllFloor, wsLeaseEpoch, inflight>>

\* Reclaim-all clears every tab and raises svcReclaimAllFloor so every tab rejects pre-reclaim epochs.
DesktopReclaimAll ==
    /\ svcEpochCounter <= MaxEpoch
    /\ admOwner' = [b \in Browsers |-> None]
    /\ admLeaseEpoch' = [b \in Browsers |-> 0]
    /\ svcOwner' = [b \in Browsers |-> None]
    /\ svcLeaseEpoch' = [b \in Browsers |-> 0]
    /\ svcReclaimed' = Browsers
    /\ svcReclaimAllFloor' = Max2(svcReclaimAllFloor, svcEpochCounter + 1)
    /\ svcEpochCounter' = svcEpochCounter + 1
    /\ UNCHANGED <<admEpochCounter, svcTabFloor, wsLeaseEpoch, inflight>>

\* Each broker stamps its per-tab lease from its own clock read, so either side can expire first.
AdmissionExpire(b) ==
    /\ b \in Browsers
    /\ admOwner[b] # None
    /\ admOwner' = [admOwner EXCEPT ![b] = None]
    /\ admLeaseEpoch' = [admLeaseEpoch EXCEPT ![b] = 0]
    /\ UNCHANGED <<admEpochCounter, svcEpochCounter, svcOwner, svcLeaseEpoch,
                   svcTabFloor, svcReclaimAllFloor, svcReclaimed, wsLeaseEpoch, inflight>>

ServiceExpire(b) ==
    /\ b \in Browsers
    /\ svcOwner[b] # None
    /\ svcOwner' = [svcOwner EXCEPT ![b] = None]
    /\ svcLeaseEpoch' = [svcLeaseEpoch EXCEPT ![b] = 0]
    /\ UNCHANGED <<admEpochCounter, admOwner, admLeaseEpoch, svcEpochCounter,
                   svcTabFloor, svcReclaimAllFloor, svcReclaimed, wsLeaseEpoch, inflight>>

Stutter == UNCHANGED vars

Next ==
    \/ \E c \in Clients, b \in Browsers : StartClaim(c, b)
    \/ \E c \in Clients : CompleteClaim(c)
    \/ \E b \in Browsers : DesktopReclaimTab(b)
    \/ DesktopReclaimAll
    \/ \E b \in Browsers : AdmissionExpire(b)
    \/ \E b \in Browsers : ServiceExpire(b)
    \/ Stutter

Spec == Init /\ [][Next]_vars

\* ---- Safety Invariants & Action Properties ----
ServiceEpochBounded ==
    \A b \in Browsers : svcLeaseEpoch[b] <= MaxEpoch

GlobalDriversBounded ==
    /\ ActiveCount(admOwner) <= MaxGlobalDrivers
    /\ ActiveCount(svcOwner) <= MaxGlobalDrivers

OneTabPerClient ==
    \A c \in Clients :
        /\ Cardinality({b \in Browsers : admOwner[b] = c}) <= 1
        /\ Cardinality({b \in Browsers : svcOwner[b] = c}) <= 1

ActiveLeaseNotReclaimed ==
    \A b \in Browsers : svcOwner[b] # None => b \notin svcReclaimed

\* Either lease may be gone, but once the admission owner's claim has settled, two live leases on a tab match.
SettledLeasesMatch ==
    \A b \in Browsers :
        (admOwner[b] # None /\ svcOwner[b] # None /\ ~inflight[admOwner[b]].active) =>
            /\ admOwner[b] = svcOwner[b]
            /\ admLeaseEpoch[b] = svcLeaseEpoch[b]

\* A granted claim leaves its lease on both brokers for that tab, and any other outcome leaves it on neither.
ClaimSettlesBothBrokers ==
    [][\A c \in Clients : (inflight[c].active /\ ~inflight'[c].active) =>
        LET b == inflight[c].browser
            e == inflight[c].epoch
            onAdmission == admOwner'[b] = c /\ admLeaseEpoch'[b] = e
            onService == svcOwner'[b] = c /\ svcLeaseEpoch'[b] = e
        IN IF wsLeaseEpoch'[c] = e THEN onAdmission /\ onService ELSE ~onAdmission /\ ~onService]_vars

\* A forced claim below the tab's effective floor (tab floor or reclaim-all floor) is never accepted by service.
StaleEpochNeverAccepted ==
    [][\A c \in Clients : (inflight[c].active /\ ~inflight'[c].active) =>
        LET b == inflight[c].browser
            e == inflight[c].epoch
        IN (svcOwner[b] = None /\ e < TabEffectiveFloor(b)) =>
            /\ svcOwner'[b] = None
            /\ svcTabFloor'[b] = svcTabFloor[b]
            /\ svcReclaimed' = svcReclaimed]_vars
====
