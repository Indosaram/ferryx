---- MODULE DaemonHandoverTrace ----
(***************************************************************************)
(* Trace-validation harness for crates/ferryx-core/src/handover.rs.        *)
(* Loads an NDJSON execution trace via CommunityModules (Json + IOUtils)   *)
(* and validates every step against the Ferryx v5 handover state machine   *)
(* and idempotency ledger rules.                                           *)
(***************************************************************************)
EXTENDS Naturals, Sequences, TLC, Json, IOUtils

TracePath ==
    IF "TRACE_PATH" \in DOMAIN IOEnv THEN IOEnv.TRACE_PATH ELSE IOEnv.JSON

RawTrace == ndJsonDeserialize(TracePath)

States == {
    "active",
    "preparing",
    "frozen",
    "transferring",
    "commit_ready",
    "retired"
}

PreCommitStates == {
    "preparing",
    "frozen",
    "transferring",
    "commit_ready"
}

AllowedTransition(from, to) ==
    \/ (from = "active" /\ to = "preparing")
    \/ (from = "preparing" /\ to = "frozen")
    \/ (from = "frozen" /\ to = "transferring")
    \/ (from = "transferring" /\ to = "commit_ready")
    \/ (from = "commit_ready" /\ to = "retired")
    \/ (from \in PreCommitStates /\ to = "active")

VARIABLES
    idx,            \* 1-based cursor into RawTrace
    state,          \* Current validated HandoverState
    owner,          \* Current active owner ("pred" or "succ")
    retiredSeen,    \* TRUE once "retired" has been entered
    nextSeq,        \* Expected next monotonic frame sequence number
    frameLedger,    \* Map seq -> digest for accepted frames
    reqLedger       \* Map clientReqId -> fingerprint for registered requests

vars == <<idx, state, owner, retiredSeen, nextSeq, frameLedger, reqLedger>>

Init ==
    /\ Len(RawTrace) > 0
    /\ idx = 1
    /\ state = "active"
    /\ owner = "pred"
    /\ retiredSeen = FALSE
    /\ nextSeq = 0
    /\ frameLedger = [s \in {} |-> ""]
    /\ reqLedger = [r \in {} |-> ""]

\* Forward or rollback state transition that succeeded in Rust.
\* Note: in Rust (`handover.rs`), `rollback()` preserves `frame_receipt_ledger`,
\* while starting a new transaction via `prepare` begins with an empty ledger (`nextSeq = 0`).
OkStateTransition(ev) ==
    /\ ev.event \in {"prepare", "freeze", "start_transfer", "mark_commit_ready", "commit", "rollback"}
    /\ ev.ok = TRUE
    /\ ev.from = state
    /\ ev.to \in States
    /\ AllowedTransition(ev.from, ev.to)
    /\ ~retiredSeen
    /\ state' = ev.to
    /\ owner' = IF ev.to = "retired" THEN "succ" ELSE "pred"
    /\ retiredSeen' = (retiredSeen \/ ev.to = "retired")
    /\ IF ev.event = "prepare"
       THEN /\ ev.nextSeq = 0
            /\ nextSeq' = 0
            /\ frameLedger' = [s \in {} |-> ""]
       ELSE /\ ev.nextSeq = nextSeq
            /\ nextSeq' = nextSeq
            /\ frameLedger' = frameLedger
    /\ ev.owner = owner'
    /\ reqLedger' = reqLedger

\* Newly accepted frame during Transferring.
OkRecordFrame(ev) ==
    /\ ev.event = "record_frame"
    /\ ev.ok = TRUE
    /\ state = "transferring"
    /\ ev.from = state
    /\ ev.to = state
    /\ ev.frameSeq = nextSeq
    /\ ev.frameSeq \notin DOMAIN frameLedger
    /\ ev.nextSeq = nextSeq + 1
    /\ ev.owner = owner
    /\ nextSeq' = nextSeq + 1
    /\ frameLedger' = frameLedger @@ (ev.frameSeq :> ev.digest)
    /\ UNCHANGED <<state, owner, retiredSeen, reqLedger>>

\* Duplicate frame replay with matching (frameSeq, digest): ACK replayed, ledger unchanged.
OkDuplicateFrame(ev) ==
    /\ ev.event = "frame_duplicate"
    /\ ev.ok = TRUE
    /\ state = "transferring"
    /\ ev.from = state
    /\ ev.to = state
    /\ IF ev.frameSeq \in DOMAIN frameLedger
       THEN frameLedger[ev.frameSeq] = ev.digest
       ELSE FALSE
    /\ ev.nextSeq = nextSeq
    /\ ev.owner = owner
    /\ UNCHANGED <<state, owner, retiredSeen, nextSeq, frameLedger, reqLedger>>

\* Conflicting frame with same seq but differing digest: rejected cleanly.
RejectedFrameConflict(ev) ==
    /\ ev.event = "frame_conflict"
    /\ ev.ok = FALSE
    /\ state = "transferring"
    /\ ev.from = state
    /\ ev.to = state
    /\ IF ev.frameSeq \in DOMAIN frameLedger
       THEN frameLedger[ev.frameSeq] # ev.digest
       ELSE FALSE
    /\ ev.nextSeq = nextSeq
    /\ ev.owner = owner
    /\ UNCHANGED <<state, owner, retiredSeen, nextSeq, frameLedger, reqLedger>>

\* Client request registration or identical idempotent reuse.
OkRequestRegister(ev) ==
    /\ ev.event = "request_register"
    /\ ev.ok = TRUE
    /\ ev.from = state
    /\ ev.to = state
    /\ ev.owner = owner
    /\ ev.nextSeq = nextSeq
    /\ IF ev.clientReqId \in DOMAIN reqLedger
       THEN reqLedger[ev.clientReqId] = ev.fingerprint
       ELSE TRUE
    /\ reqLedger' =
        IF ev.clientReqId \in DOMAIN reqLedger
        THEN reqLedger
        ELSE reqLedger @@ (ev.clientReqId :> ev.fingerprint)
    /\ UNCHANGED <<state, owner, retiredSeen, nextSeq, frameLedger>>

\* Client request conflict with differing fingerprint: rejected cleanly.
RejectedRequestConflict(ev) ==
    /\ ev.event = "request_conflict"
    /\ ev.ok = FALSE
    /\ ev.from = state
    /\ ev.to = state
    /\ ev.owner = owner
    /\ ev.nextSeq = nextSeq
    /\ IF ev.clientReqId \in DOMAIN reqLedger
       THEN reqLedger[ev.clientReqId] # ev.fingerprint
       ELSE FALSE
    /\ UNCHANGED <<state, owner, retiredSeen, nextSeq, frameLedger, reqLedger>>

\* Rejected illegal state transition or rollback from Retired/Active:
\* state must remain unchanged and the attempted target must be disallowed.
RejectedIllegalTransition(ev) ==
    /\ ev.event = "illegal_transition"
    /\ ev.ok = FALSE
    /\ ev.from = state
    /\ ev.to = state
    /\ ev.owner = owner
    /\ ev.nextSeq = nextSeq
    /\ "target" \in DOMAIN ev
    /\ ev.target \in States
    /\ ~AllowedTransition(ev.from, ev.target)
    /\ UNCHANGED <<state, owner, retiredSeen, nextSeq, frameLedger, reqLedger>>

ValidateEvent(ev) ==
    /\ ev.step = idx
    /\ \/ OkStateTransition(ev)
       \/ OkRecordFrame(ev)
       \/ OkDuplicateFrame(ev)
       \/ RejectedFrameConflict(ev)
       \/ OkRequestRegister(ev)
       \/ RejectedRequestConflict(ev)
       \/ RejectedIllegalTransition(ev)

Step ==
    /\ idx <= Len(RawTrace)
    /\ ValidateEvent(RawTrace[idx])
    /\ idx' = idx + 1

Next ==
    \/ Step
    \/ (idx > Len(RawTrace) /\ UNCHANGED vars)

Spec == Init /\ [][Next]_vars /\ WF_vars(Step)

TraceSafety ==
    /\ state \in States
    /\ owner \in {"pred", "succ"}
    /\ (retiredSeen => (state = "retired" /\ owner = "succ"))
    /\ (state = "retired" => owner = "succ")
    /\ (state # "retired" => owner = "pred")

EventuallyFinished == <>(idx > Len(RawTrace))

====
