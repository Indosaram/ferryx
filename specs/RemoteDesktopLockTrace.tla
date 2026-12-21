---- MODULE RemoteDesktopLockTrace ----
(*
 * Trace-validation harness for RemoteDesktopLock against NDJSON execution traces
 * emitted by crates/ferryx-core/tests/trace_export_protocols.rs.
 *)
EXTENDS Naturals, Integers, Sequences, Json, IOUtils, TLC

Trace == ndJsonDeserialize(IOEnv.TRACE_PATH)

VARIABLES
    pc,
    currentEpoch,
    locked,
    lockedEpoch,
    lockedHost,
    staleWriteViolation,
    wrongHostViolation

vars == <<
    pc, currentEpoch, locked, lockedEpoch, lockedHost,
    staleWriteViolation, wrongHostViolation
>>

Init ==
    /\ pc = 1
    /\ currentEpoch = 0
    /\ locked = FALSE
    /\ lockedEpoch = 0
    /\ lockedHost = "None"
    /\ staleWriteViolation = FALSE
    /\ wrongHostViolation = FALSE

ApplyEvent(e) ==
    /\ e.step = pc
    /\ pc' = pc + 1
    /\ CASE e.event = "init_lock" ->
            /\ e.current_epoch >= 0
            /\ e.locked = FALSE
            /\ e.locked_epoch = 0
            /\ e.host = "None"
            /\ currentEpoch' = e.current_epoch
            /\ locked' = FALSE
            /\ lockedEpoch' = 0
            /\ lockedHost' = "None"
            /\ UNCHANGED <<staleWriteViolation, wrongHostViolation>>
       [] e.event = "acquire" ->
            LET canAcquire == (e.epoch >= currentEpoch /\ (~locked \/ e.epoch > lockedEpoch))
                expectedCurrentEpoch == IF canAcquire THEN e.epoch ELSE currentEpoch
                expectedLocked == IF canAcquire THEN TRUE ELSE locked
                expectedLockedEpoch == IF canAcquire THEN e.epoch ELSE lockedEpoch
                badStale == (e.accepted # canAcquire
                             \/ e.current_epoch # expectedCurrentEpoch
                             \/ e.locked # expectedLocked
                             \/ e.locked_epoch # expectedLockedEpoch)
            IN
            /\ staleWriteViolation' = (staleWriteViolation \/ badStale)
            /\ currentEpoch' = e.current_epoch
            /\ locked' = e.locked
            /\ lockedEpoch' = e.locked_epoch
            /\ lockedHost' = IF canAcquire /\ e.accepted THEN e.host ELSE lockedHost
            /\ UNCHANGED <<wrongHostViolation>>
       [] e.event = "mutate" ->
            LET epochOk == (locked /\ e.epoch = lockedEpoch)
                hostOk == (locked /\ e.host = lockedHost)
                badStale == (e.accepted /\ ~epochOk)
                             \/ (e.current_epoch # currentEpoch)
                             \/ (e.locked # locked)
                             \/ (e.locked_epoch # lockedEpoch)
                badHost == (e.accepted /\ epochOk /\ ~hostOk)
            IN
            /\ staleWriteViolation' = (staleWriteViolation \/ badStale)
            /\ wrongHostViolation' = (wrongHostViolation \/ badHost)
            /\ UNCHANGED <<currentEpoch, locked, lockedEpoch, lockedHost>>
       [] e.event = "release" ->
            LET epochOk == (locked /\ e.epoch = lockedEpoch)
                hostOk == (locked /\ e.host = lockedHost)
                shouldClear == (epochOk /\ hostOk)
                expectedLocked == IF shouldClear THEN FALSE ELSE locked
                expectedLockedEpoch == IF expectedLocked THEN lockedEpoch ELSE 0
                badStale == (e.accepted /\ ~epochOk)
                             \/ (e.current_epoch # currentEpoch)
                             \/ (e.locked # expectedLocked)
                             \/ (e.locked_epoch # expectedLockedEpoch)
                badHost == (e.accepted /\ epochOk /\ ~hostOk)
            IN
            /\ staleWriteViolation' = (staleWriteViolation \/ badStale)
            /\ wrongHostViolation' = (wrongHostViolation \/ badHost)
            /\ currentEpoch' = e.current_epoch
            /\ locked' = e.locked
            /\ lockedEpoch' = e.locked_epoch
            /\ lockedHost' = IF shouldClear /\ e.accepted THEN "None" ELSE lockedHost
       [] e.event = "clear_if_epoch" ->
            LET epochOk == (locked /\ e.epoch = lockedEpoch)
                hostOk == (locked /\ e.host = lockedHost)
                shouldClear == (epochOk /\ hostOk)
                expectedLocked == IF shouldClear THEN FALSE ELSE locked
                expectedLockedEpoch == IF expectedLocked THEN lockedEpoch ELSE 0
                badStale == (e.accepted /\ ~epochOk)
                             \/ (e.current_epoch # currentEpoch)
                             \/ (e.locked # expectedLocked)
                             \/ (e.locked_epoch # expectedLockedEpoch)
                badHost == (e.accepted /\ epochOk /\ ~hostOk)
            IN
            /\ staleWriteViolation' = (staleWriteViolation \/ badStale)
            /\ wrongHostViolation' = (wrongHostViolation \/ badHost)
            /\ currentEpoch' = e.current_epoch
            /\ locked' = e.locked
            /\ lockedEpoch' = e.locked_epoch
            /\ lockedHost' = IF shouldClear /\ e.accepted THEN "None" ELSE lockedHost

Next ==
    IF pc <= Len(Trace) THEN
        ApplyEvent(Trace[pc])
    ELSE
        UNCHANGED vars

Spec == Init /\ [][Next]_vars

NoStaleMutation == ~staleWriteViolation
PairedHostRouting == ~wrongHostViolation
EpochMonotonic == locked => (lockedEpoch = currentEpoch)

====
