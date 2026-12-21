---- MODULE DaemonHandover ----
(***************************************************************************
 * Formal TLA+ specification of the Ferryx v5 Daemon Handover transaction
 * state machine, mirroring crates/ferryx-core/src/handover.rs.
 *
 * Models:
 *   - Predecessor and successor daemons
 *   - HandoverState: Active, Preparing, Frozen, Transferring,
 *                    CommitReady, Retired
 *   - Pre-commit crash/rollback from every pre-commit state to Active
 *   - Client request idempotency ledger (client_request_id -> fp)
 *   - Frame receipt idempotency ledger (frame_seq -> payload_digest)
 *
 * Safety invariants:
 *   - SingleActiveOwner
 *   - RetiredIsTerminal
 *   - NoFdLossOnPreCommitRollback
 *   - FrameIdempotencyConsistency
 *
 * Action properties:
 *   - FrameLedgerImmutablePreRollback
 *   - NextSeqMonotonicPreRollback
 *
 * Liveness property:
 *   - EventualCompletionOrRollback (under weak fairness)
 ***************************************************************************)
EXTENDS Naturals, FiniteSets, TLC

CONSTANTS
    ExpectedFds,   \* Set of logical FD roles expected to transfer
    MaxFrames,     \* Number of frames to transfer (sequences 0..MaxFrames-1)
    Digests,       \* Set of possible payload digests
    RequestIds,    \* Set of client request IDs
    Fingerprints   \* Set of request fingerprints

States == {
    "Active",
    "Preparing",
    "Frozen",
    "Transferring",
    "CommitReady",
    "Retired"
}

PreCommitStates == {
    "Preparing",
    "Frozen",
    "Transferring",
    "CommitReady"
}

None == "none"

VARIABLES
    state,                  \* Current HandoverState
    activeOwner,            \* Currently authoritative owner daemon ("pred" or "succ")
    retiredSeen,            \* Ghost history flag: TRUE once Retired has been entered
    predFds,                \* FDs held by predecessor daemon
    succFds,                \* FDs staged/held by successor daemon
    commitNonceSet,         \* TRUE once a non-empty commit nonce is bound in CommitReady
    nextSeq,                \* Next expected monotonic frame sequence number
    frameLedger,            \* Map 0..MaxFrames-1 -> Digests \cup {None}
    reqLedger               \* Map RequestIds -> Fingerprints \cup {None}

vars == <<
    state, activeOwner, retiredSeen,
    predFds, succFds, commitNonceSet,
    nextSeq, frameLedger, reqLedger >>

TypeOK ==
    /\ state \in States
    /\ activeOwner \in {"pred", "succ"}
    /\ retiredSeen \in BOOLEAN
    /\ predFds \subseteq ExpectedFds
    /\ succFds \subseteq ExpectedFds
    /\ commitNonceSet \in BOOLEAN
    /\ nextSeq \in 0..MaxFrames
    /\ frameLedger \in [0..(MaxFrames - 1) -> Digests \cup {None}]
    /\ reqLedger \in [RequestIds -> Fingerprints \cup {None}]

Init ==
    /\ state = "Active"
    /\ activeOwner = "pred"
    /\ retiredSeen = FALSE
    /\ predFds = ExpectedFds
    /\ succFds = {}
    /\ commitNonceSet = FALSE
    /\ nextSeq = 0
    /\ frameLedger = [s \in 0..(MaxFrames - 1) |-> None]
    /\ reqLedger = [r \in RequestIds |-> None]

(***************************************************************************)
(* Core state machine transitions (matching HandoverState::can_transition) *)
(***************************************************************************)

Prepare ==
    /\ state = "Active"
    /\ state' = "Preparing"
    /\ UNCHANGED <<activeOwner, retiredSeen,
                   predFds, succFds, commitNonceSet,
                   nextSeq, frameLedger, reqLedger>>

Freeze ==
    /\ state = "Preparing"
    /\ state' = "Frozen"
    /\ UNCHANGED <<activeOwner, retiredSeen,
                   predFds, succFds, commitNonceSet,
                   nextSeq, frameLedger, reqLedger>>

StartTransfer ==
    /\ state = "Frozen"
    /\ state' = "Transferring"
    /\ UNCHANGED <<activeOwner, retiredSeen,
                   predFds, succFds, commitNonceSet,
                   nextSeq, frameLedger, reqLedger>>

\* Accept the next in-order frame and stage its FD roles on successor
\* while predecessor retains all original FDs until irreversible commit.
SendFrame(d, fd) ==
    /\ state = "Transferring"
    /\ nextSeq < MaxFrames
    /\ d \in Digests
    /\ fd \in ExpectedFds
    /\ frameLedger[nextSeq] = None
    /\ frameLedger' = [frameLedger EXCEPT ![nextSeq] = d]
    /\ nextSeq' = nextSeq + 1
    /\ succFds' = succFds \cup {fd}
    /\ UNCHANGED <<state, activeOwner, retiredSeen,
                   predFds, commitNonceSet, reqLedger>>

MarkCommitReady ==
    /\ state = "Transferring"
    /\ nextSeq = MaxFrames
    /\ state' = "CommitReady"
    /\ succFds' = ExpectedFds
    /\ commitNonceSet' = TRUE
    /\ UNCHANGED <<activeOwner, retiredSeen,
                   predFds, nextSeq, frameLedger, reqLedger>>

\* Irreversible commit: ownership transfers atomically from predecessor to successor.
Commit ==
    /\ state = "CommitReady"
    /\ commitNonceSet = TRUE
    /\ succFds = ExpectedFds
    /\ state' = "Retired"
    /\ activeOwner' = "succ"
    /\ retiredSeen' = TRUE
    /\ predFds' = {}
    /\ UNCHANGED <<succFds, commitNonceSet,
                   nextSeq, frameLedger, reqLedger>>

\* Crash or abort rollback from any pre-commit state back to Active.
\* Staged successor FDs are closed; predecessor retains all original FDs.
CrashOrRollback ==
    /\ state \in PreCommitStates
    /\ state' = "Active"
    /\ activeOwner' = "pred"
    /\ predFds' = ExpectedFds
    /\ succFds' = {}
    /\ commitNonceSet' = FALSE
    /\ nextSeq' = 0
    /\ frameLedger' = [s \in 0..(MaxFrames - 1) |-> None]
    /\ UNCHANGED <<retiredSeen, reqLedger>>

(***************************************************************************)
(* Client request idempotency                                              *)
(***************************************************************************)

\* Register a new client_request_id -> fingerprint in the idempotency ledger.
RegisterRequest(r, fp) ==
    /\ r \in RequestIds
    /\ fp \in Fingerprints
    /\ reqLedger[r] = None
    /\ reqLedger' = [reqLedger EXCEPT ![r] = fp]
    /\ UNCHANGED <<state, activeOwner, retiredSeen,
                   predFds, succFds, commitNonceSet,
                   nextSeq, frameLedger>>

Next ==
    \/ Prepare
    \/ Freeze
    \/ StartTransfer
    \/ \E d \in Digests, fd \in ExpectedFds : SendFrame(d, fd)
    \/ MarkCommitReady
    \/ Commit
    \/ CrashOrRollback
    \/ \E r \in RequestIds, fp \in Fingerprints : RegisterRequest(r, fp)

\* Weak fairness on forward progress guarantees every pre-commit handover
\* either commits to Retired or rolls back to Active.
Fairness ==
    /\ WF_vars(Freeze)
    /\ WF_vars(StartTransfer)
    /\ WF_vars(\E d \in Digests, fd \in ExpectedFds : SendFrame(d, fd))
    /\ WF_vars(MarkCommitReady)
    /\ WF_vars(Commit)

Spec == Init /\ [][Next]_vars /\ Fairness

(***************************************************************************)
(* Safety invariants                                                       *)
(***************************************************************************)

\* Exactly one daemon is the active owner.
SingleActiveOwner ==
    IF state = "Retired"
    THEN activeOwner = "succ"
    ELSE activeOwner = "pred"

\* Retired is irreversible and terminal.
RetiredIsTerminal ==
    retiredSeen => (state = "Retired" /\ activeOwner = "succ")

\* Before commit completes, the predecessor daemon never loses any expected FD.
NoFdLossOnPreCommitRollback ==
    (state # "Retired") => (predFds = ExpectedFds)

\* Frame receipt ledger maintains contiguous monotonic sequences.
FrameIdempotencyConsistency ==
    /\ \A s \in 0..(MaxFrames - 1) :
        (s < nextSeq) <=> (frameLedger[s] # None)
    /\ \A s \in 0..(MaxFrames - 1) :
        (s < nextSeq) => (frameLedger[s] \in Digests)

(***************************************************************************)
(* Action properties                                                       *)
(***************************************************************************)

FrameLedgerImmutablePreRollback ==
    [][(state' # "Active") =>
        \A s \in 0..(MaxFrames - 1) :
            (frameLedger[s] # None) => (frameLedger'[s] = frameLedger[s])]_vars

NextSeqMonotonicPreRollback ==
    [][(state' # "Active") => (nextSeq' >= nextSeq)]_vars

(***************************************************************************)
(* Liveness property                                                       *)
(***************************************************************************)

EventualCompletionOrRollback ==
    (state \in PreCommitStates) ~> (state \in {"Active", "Retired"})

====
