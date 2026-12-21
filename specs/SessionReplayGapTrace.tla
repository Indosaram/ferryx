---- MODULE SessionReplayGapTrace ----
(*
 * Trace-validation harness for SessionReplayGap against NDJSON execution traces
 * emitted by crates/ferryx-core/tests/trace_export_protocols.rs.
 *)
EXTENDS Naturals, Integers, Sequences, Json, IOUtils, TLC

Trace == ndJsonDeserialize(IOEnv.TRACE_PATH)

VARIABLES
    pc,
    sessionState,
    active,
    idle,
    nextSeq,
    availableFrom,
    retainedBytes,
    capacity,
    gapDetected,
    gapRequestedAfter,
    gapAvailableFrom,
    silentDrop,
    hibernateActiveViolation,
    rangeViolation

vars == <<
    pc, sessionState, active, idle,
    nextSeq, availableFrom, retainedBytes, capacity,
    gapDetected, gapRequestedAfter, gapAvailableFrom,
    silentDrop, hibernateActiveViolation, rangeViolation
>>

Init ==
    /\ pc = 1
    /\ sessionState = "Standby"
    /\ active = FALSE
    /\ idle = FALSE
    /\ nextSeq = 1
    /\ availableFrom = 0
    /\ retainedBytes = 0
    /\ capacity = 0
    /\ gapDetected = FALSE
    /\ gapRequestedAfter = 0
    /\ gapAvailableFrom = 0
    /\ silentDrop = FALSE
    /\ hibernateActiveViolation = FALSE
    /\ rangeViolation = FALSE

ApplyEvent(e) ==
    /\ e.step = pc
    /\ pc' = pc + 1
    /\ CASE e.event = "init_ring" ->
            /\ e.capacity > 0
            /\ e.next_seq = 1
            /\ e.available_from = 0
            /\ e.retained_bytes = 0
            /\ capacity' = e.capacity
            /\ nextSeq' = 1
            /\ availableFrom' = 0
            /\ retainedBytes' = 0
            /\ UNCHANGED <<sessionState, active, idle,
                           gapDetected, gapRequestedAfter, gapAvailableFrom,
                           silentDrop, hibernateActiveViolation, rangeViolation>>
       [] e.event = "mark_running" ->
            /\ sessionState \in {"Standby", "Hibernated", "Suspended"}
            /\ e.state = "Running"
            /\ sessionState' = "Running"
            /\ idle' = FALSE
            /\ UNCHANGED <<active, nextSeq, availableFrom, retainedBytes, capacity,
                           gapDetected, gapRequestedAfter, gapAvailableFrom,
                           silentDrop, hibernateActiveViolation, rangeViolation>>
       [] e.event = "set_active" ->
            /\ e.active \in BOOLEAN
            /\ active' = e.active
            /\ hibernateActiveViolation' = (hibernateActiveViolation \/ (sessionState = "Hibernated" /\ e.active))
            /\ UNCHANGED <<sessionState, idle, nextSeq, availableFrom, retainedBytes, capacity,
                           gapDetected, gapRequestedAfter, gapAvailableFrom,
                           silentDrop, rangeViolation>>
       [] e.event = "mark_idle" ->
            /\ sessionState = "Running"
            /\ e.idle = TRUE
            /\ idle' = TRUE
            /\ UNCHANGED <<sessionState, active, nextSeq, availableFrom, retainedBytes, capacity,
                           gapDetected, gapRequestedAfter, gapAvailableFrom,
                           silentDrop, hibernateActiveViolation, rangeViolation>>
       [] e.event = "mark_busy" ->
            /\ idle
            /\ e.idle = FALSE
            /\ idle' = FALSE
            /\ UNCHANGED <<sessionState, active, nextSeq, availableFrom, retainedBytes, capacity,
                           gapDetected, gapRequestedAfter, gapAvailableFrom,
                           silentDrop, hibernateActiveViolation, rangeViolation>>
       [] e.event = "hibernate" ->
            /\ sessionState = "Running"
            /\ e.state = "Hibernated"
            /\ sessionState' = "Hibernated"
            /\ idle' = FALSE
            /\ hibernateActiveViolation' = (hibernateActiveViolation \/ active)
            /\ UNCHANGED <<active, nextSeq, availableFrom, retainedBytes, capacity,
                           gapDetected, gapRequestedAfter, gapAvailableFrom,
                           silentDrop, rangeViolation>>
       [] e.event = "suspend" ->
            /\ sessionState = "Running"
            /\ e.state = "Suspended"
            /\ sessionState' = "Suspended"
            /\ active' = FALSE
            /\ idle' = FALSE
            /\ UNCHANGED <<nextSeq, availableFrom, retainedBytes, capacity,
                           gapDetected, gapRequestedAfter, gapAvailableFrom,
                           silentDrop, hibernateActiveViolation, rangeViolation>>
       [] e.event = "push_chunk" ->
            /\ e.next_seq = nextSeq + 1
            /\ e.capacity = capacity
            /\ e.retained_bytes >= 0
            /\ e.retained_bytes <= capacity
            /\ IF availableFrom = 0
               THEN e.available_from = nextSeq
               ELSE /\ e.available_from >= availableFrom
                    /\ e.available_from <= e.next_seq
            /\ nextSeq' = e.next_seq
            /\ availableFrom' = e.available_from
            /\ retainedBytes' = e.retained_bytes
            /\ UNCHANGED <<sessionState, active, idle, capacity,
                           gapDetected, gapRequestedAfter, gapAvailableFrom,
                           silentDrop, hibernateActiveViolation, rangeViolation>>
       [] e.event = "replay" ->
            LET needGap == (availableFrom > 1 /\ e.requested_after < availableFrom - 1)
                badSilent == (needGap /\ ~e.gap_detected)
                badRange == (e.requested_after >= nextSeq)
                             \/ (~needGap /\ e.gap_detected)
                             \/ (e.gap_detected /\
                                 ~(e.gap_requested_after < e.gap_available_from
                                   /\ e.gap_available_from <= nextSeq
                                   /\ e.gap_requested_after = e.requested_after
                                   /\ e.gap_available_from = availableFrom))
                             \/ (~e.gap_detected /\
                                 ~(e.gap_requested_after = 0 /\ e.gap_available_from = 0))
            IN
            /\ gapDetected' = e.gap_detected
            /\ gapRequestedAfter' = e.gap_requested_after
            /\ gapAvailableFrom' = e.gap_available_from
            /\ silentDrop' = (silentDrop \/ badSilent)
            /\ rangeViolation' = (rangeViolation \/ badRange)
            /\ UNCHANGED <<sessionState, active, idle, nextSeq, availableFrom, retainedBytes, capacity,
                           hibernateActiveViolation>>

Next ==
    IF pc <= Len(Trace) THEN
        ApplyEvent(Trace[pc])
    ELSE
        UNCHANGED vars

Spec == Init /\ [][Next]_vars

NoSilentByteDrop == ~silentDrop
NoHibernateActive == ~hibernateActiveViolation
ReplayGapRangeValid == ~rangeViolation
RetainedBytesWithinCapacity == capacity = 0 \/ retainedBytes <= capacity

====
