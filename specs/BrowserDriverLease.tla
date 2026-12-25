---- MODULE BrowserDriverLease ----
(*
 * Ferryx Browser formal model for dual-broker remote driver lease synchronization.
 * Mirrors (post-#71/#81):
 *   - Gateway admission broker: src-tauri/src/remote/browser_admission.rs (DriverBroker)
 *   - Service driver broker:    crates/ferryx-browser/src/browser/remote_driver.rs (RemoteDriverBroker)
 *   - Async WS handshake:       src-tauri/src/remote/browser_ws.rs (claim_driver)
 *)
EXTENDS Naturals

CONSTANTS
    Clients,      \* e.g. {"c1", "c2"} representing (device_id, connection_id, subscription_id)
    Browsers,     \* e.g. {"b1", "b2"}
    MaxEpoch      \* e.g. 3

None == "None"
ClientOrNone == Clients \cup {None}
BrowserOrNone == Browsers \cup {None}

VARIABLES
    admEpochCounter,   \* 1..MaxEpoch+1
    admOwner,          \* ClientOrNone
    admBrowser,        \* BrowserOrNone
    admLeaseEpoch,     \* 0..MaxEpoch

    svcEpochCounter,   \* 1..MaxEpoch+1
    svcOwner,          \* ClientOrNone
    svcBrowser,        \* BrowserOrNone
    svcLeaseEpoch,     \* 0..MaxEpoch
    svcReclaimed,      \* BOOLEAN

    wsLeaseEpoch,      \* [Clients -> 0..MaxEpoch]
    inflight           \* [Clients -> [active: BOOLEAN, browser: BrowserOrNone, epoch: 0..MaxEpoch, wasRenewal: BOOLEAN]]

vars == <<admEpochCounter, admOwner, admBrowser, admLeaseEpoch,
          svcEpochCounter, svcOwner, svcBrowser, svcLeaseEpoch, svcReclaimed,
          wsLeaseEpoch, inflight>>

TypeOK ==
    /\ admEpochCounter \in 1..(MaxEpoch + 1)
    /\ admOwner \in ClientOrNone
    /\ admBrowser \in BrowserOrNone
    /\ admLeaseEpoch \in 0..MaxEpoch
    /\ svcEpochCounter \in 1..(MaxEpoch + 1)
    /\ svcOwner \in ClientOrNone
    /\ svcBrowser \in BrowserOrNone
    /\ svcLeaseEpoch \in 0..MaxEpoch
    /\ svcReclaimed \in BOOLEAN
    /\ wsLeaseEpoch \in [Clients -> 0..MaxEpoch]
    /\ \A c \in Clients :
        /\ inflight[c].active \in BOOLEAN
        /\ inflight[c].browser \in BrowserOrNone
        /\ inflight[c].epoch \in 0..MaxEpoch
        /\ inflight[c].wasRenewal \in BOOLEAN

Init ==
    /\ admEpochCounter = 1
    /\ admOwner = None
    /\ admBrowser = None
    /\ admLeaseEpoch = 0
    /\ svcEpochCounter = 1
    /\ svcOwner = None
    /\ svcBrowser = None
    /\ svcLeaseEpoch = 0
    /\ svcReclaimed = FALSE
    /\ wsLeaseEpoch = [c \in Clients |-> 0]
    /\ inflight = [c \in Clients |-> [active |-> FALSE, browser |-> None, epoch |-> 0, wasRenewal |-> FALSE]]

Max2(a, b) == IF a >= b THEN a ELSE b

\* Phase 1: admission.broker.claim_driver requires all 4 identity fields (owner AND browser) on renewal
StartClaim(c, b) ==
    /\ c \in Clients
    /\ b \in Browsers
    /\ ~inflight[c].active
    /\ IF admOwner # None THEN
           /\ admOwner = c
           /\ admBrowser = b
           /\ UNCHANGED <<admEpochCounter, admOwner, admBrowser, admLeaseEpoch>>
           /\ inflight' = [inflight EXCEPT ![c] = [
                  active |-> TRUE,
                  browser |-> b,
                  epoch |-> admLeaseEpoch,
                  wasRenewal |-> (wsLeaseEpoch[c] = admLeaseEpoch)
              ]]
       ELSE
           LET base == Max2(admEpochCounter, svcEpochCounter) IN
           /\ base <= MaxEpoch
           /\ admEpochCounter' = base + 1
           /\ admOwner' = c
           /\ admBrowser' = b
           /\ admLeaseEpoch' = base
           /\ inflight' = [inflight EXCEPT ![c] = [
                  active |-> TRUE,
                  browser |-> b,
                  epoch |-> base,
                  wasRenewal |-> (wsLeaseEpoch[c] = base)
              ]]
    /\ UNCHANGED <<svcEpochCounter, svcOwner, svcBrowser, svcLeaseEpoch, svcReclaimed, wsLeaseEpoch>>

\* Phase 2: backend.claim_driver + post-await admission revalidation & ownership-rejection rollback
CompleteClaim(c) ==
    /\ c \in Clients
    /\ inflight[c].active
    /\ LET b == inflight[c].browser
           e == inflight[c].epoch
           admStillActive == (admOwner = c /\ admBrowser = b /\ admLeaseEpoch = e)
           \* A failed claim ends the lease the socket holds only when it was renewing it
           lostEpoch == IF inflight[c].wasRenewal THEN [wsLeaseEpoch EXCEPT ![c] = 0] ELSE wsLeaseEpoch
       IN
       IF svcOwner # None THEN
           IF svcOwner = c /\ svcBrowser = b /\ e = svcLeaseEpoch THEN
               IF admStillActive THEN
                   /\ wsLeaseEpoch' = [wsLeaseEpoch EXCEPT ![c] = e]
                   /\ inflight' = [inflight EXCEPT ![c] = [active |-> FALSE, browser |-> None, epoch |-> 0, wasRenewal |-> FALSE]]
                   /\ UNCHANGED <<admEpochCounter, admOwner, admBrowser, admLeaseEpoch,
                                  svcEpochCounter, svcOwner, svcBrowser, svcLeaseEpoch, svcReclaimed>>
               ELSE
                   \* Admission expired during await: release backend lease
                   /\ svcOwner' = None
                   /\ svcBrowser' = None
                   /\ svcLeaseEpoch' = 0
                   /\ wsLeaseEpoch' = lostEpoch
                   /\ inflight' = [inflight EXCEPT ![c] = [active |-> FALSE, browser |-> None, epoch |-> 0, wasRenewal |-> FALSE]]
                   /\ UNCHANGED <<admEpochCounter, admOwner, admBrowser, admLeaseEpoch, svcEpochCounter, svcReclaimed>>
           ELSE
               \* Backend rejected ownership: roll back admission even if wasRenewal
               /\ IF admStillActive THEN
                      /\ admOwner' = None
                      /\ admBrowser' = None
                      /\ admLeaseEpoch' = 0
                  ELSE
                      UNCHANGED <<admOwner, admBrowser, admLeaseEpoch>>
               /\ wsLeaseEpoch' = lostEpoch
               /\ inflight' = [inflight EXCEPT ![c] = [active |-> FALSE, browser |-> None, epoch |-> 0, wasRenewal |-> FALSE]]
               /\ UNCHANGED <<admEpochCounter, svcEpochCounter, svcOwner, svcBrowser, svcLeaseEpoch, svcReclaimed>>
       ELSE
           IF e < svcEpochCounter THEN
               /\ IF admStillActive THEN
                      /\ admOwner' = None
                      /\ admBrowser' = None
                      /\ admLeaseEpoch' = 0
                  ELSE
                      UNCHANGED <<admOwner, admBrowser, admLeaseEpoch>>
               /\ wsLeaseEpoch' = lostEpoch
               /\ inflight' = [inflight EXCEPT ![c] = [active |-> FALSE, browser |-> None, epoch |-> 0, wasRenewal |-> FALSE]]
               /\ UNCHANGED <<admEpochCounter, svcEpochCounter, svcOwner, svcBrowser, svcLeaseEpoch, svcReclaimed>>
           ELSE IF admStillActive THEN
               /\ svcReclaimed' = FALSE
               /\ svcEpochCounter' = e + 1
               /\ svcOwner' = c
               /\ svcBrowser' = b
               /\ svcLeaseEpoch' = e
               /\ wsLeaseEpoch' = [wsLeaseEpoch EXCEPT ![c] = e]
               /\ inflight' = [inflight EXCEPT ![c] = [active |-> FALSE, browser |-> None, epoch |-> 0, wasRenewal |-> FALSE]]
               /\ UNCHANGED <<admEpochCounter, admOwner, admBrowser, admLeaseEpoch>>
           ELSE
               \* Admission expired while backend.claim_driver().await was in flight:
               \* backend grants then browser_ws immediately releases backend lease
               /\ svcReclaimed' = FALSE
               /\ svcEpochCounter' = e + 1
               /\ svcOwner' = None
               /\ svcBrowser' = None
               /\ svcLeaseEpoch' = 0
               /\ wsLeaseEpoch' = lostEpoch
               /\ inflight' = [inflight EXCEPT ![c] = [active |-> FALSE, browser |-> None, epoch |-> 0, wasRenewal |-> FALSE]]
               /\ UNCHANGED <<admEpochCounter, admOwner, admBrowser, admLeaseEpoch>>

DesktopReclaim ==
    /\ svcEpochCounter <= MaxEpoch
    /\ admOwner' = None
    /\ admBrowser' = None
    /\ admLeaseEpoch' = 0
    /\ svcOwner' = None
    /\ svcBrowser' = None
    /\ svcLeaseEpoch' = 0
    /\ svcReclaimed' = TRUE
    /\ svcEpochCounter' = svcEpochCounter + 1
    /\ UNCHANGED <<admEpochCounter, wsLeaseEpoch, inflight>>

\* Each broker stamps its lease from its own clock read, so either one can expire first
AdmissionExpire ==
    /\ admOwner # None
    /\ admOwner' = None
    /\ admBrowser' = None
    /\ admLeaseEpoch' = 0
    /\ UNCHANGED <<admEpochCounter, svcEpochCounter, svcOwner, svcBrowser, svcLeaseEpoch,
                   svcReclaimed, wsLeaseEpoch, inflight>>

ServiceExpire ==
    /\ svcOwner # None
    /\ svcOwner' = None
    /\ svcBrowser' = None
    /\ svcLeaseEpoch' = 0
    /\ UNCHANGED <<admEpochCounter, admOwner, admBrowser, admLeaseEpoch, svcEpochCounter,
                   svcReclaimed, wsLeaseEpoch, inflight>>

Stutter == UNCHANGED vars

Next ==
    \/ \E c \in Clients, b \in Browsers : StartClaim(c, b)
    \/ \E c \in Clients : CompleteClaim(c)
    \/ DesktopReclaim
    \/ AdmissionExpire
    \/ ServiceExpire
    \/ Stutter

Spec == Init /\ [][Next]_vars

\* ---- Safety Invariants & Action Properties ----
\* Either lease may be gone, but once the admission owner's claim has settled, two live leases match.
SettledLeasesMatch ==
    (admOwner # None /\ svcOwner # None /\ ~inflight[admOwner].active) =>
        /\ admOwner = svcOwner
        /\ admBrowser = svcBrowser
        /\ admLeaseEpoch = svcLeaseEpoch

ServiceEpochBounded == svcLeaseEpoch <= MaxEpoch

\* A granted claim leaves its lease on both brokers, and any other outcome leaves it on neither.
ClaimSettlesBothBrokers ==
    [][\A c \in Clients : (inflight[c].active /\ ~inflight'[c].active) =>
        LET e == inflight[c].epoch
            onAdmission == admOwner' = c /\ admLeaseEpoch' = e
            onService == svcOwner' = c /\ svcLeaseEpoch' = e
        IN IF wsLeaseEpoch'[c] = e THEN onAdmission /\ onService ELSE ~onAdmission /\ ~onService]_vars
====
