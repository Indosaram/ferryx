---- MODULE SessionReplayGap ----
(*
 * Ferryx formal model for SessionProcessState lifecycle + ring-buffer eviction
 * and ReplayGap resync semantics.
 *
 * Mirrors:
 *   - crates/ferryx-core/src/ring_buffer.rs (ReplayGap, plan_ring_eviction)
 *   - crates/ferryx-core/src/protocol_kernels.rs (SessionProcessState, SessionLifecycleRegistryKernel)
 *)
EXTENDS Naturals, Integers, Sequences, FiniteSets

CONSTANTS
    MaxSeq,        \* Upper bound on next_seq for finite model checking
    Capacity       \* Maximum retained chunks/bytes (1 byte per chunk in abstract model)

SessionStates == {"Standby", "Running", "Hibernated", "Suspended"}

VARIABLES
    sessionState,       \* \in SessionStates
    active,             \* BOOLEAN: whether session is actively attached/focused
    idle,               \* BOOLEAN: whether idle_since is set
    nextSeq,            \* Nat >= 1: next sequence number to assign
    availableFrom,      \* Nat: oldest retained seq (0 if ring buffer empty)
    retainedBytes,      \* Nat <= Capacity
    requestedAfter,     \* Nat: last consumer replay cursor
    gapDetected,        \* BOOLEAN: TRUE iff last replay emitted a ReplayGap
    gapRequestedAfter,  \* Nat
    gapAvailableFrom    \* Nat

vars == <<
    sessionState, active, idle,
    nextSeq, availableFrom, retainedBytes,
    requestedAfter, gapDetected, gapRequestedAfter, gapAvailableFrom
>>

TypeOK ==
    /\ sessionState \in SessionStates
    /\ active \in BOOLEAN
    /\ idle \in BOOLEAN
    /\ nextSeq \in 1..MaxSeq
    /\ availableFrom \in 0..MaxSeq
    /\ retainedBytes \in 0..Capacity
    /\ requestedAfter \in 0..MaxSeq
    /\ gapDetected \in BOOLEAN
    /\ gapRequestedAfter \in 0..MaxSeq
    /\ gapAvailableFrom \in 0..MaxSeq

Init ==
    /\ sessionState = "Standby"
    /\ active = FALSE
    /\ idle = FALSE
    /\ nextSeq = 1
    /\ availableFrom = 0
    /\ retainedBytes = 0
    /\ requestedAfter = 0
    /\ gapDetected = FALSE
    /\ gapRequestedAfter = 0
    /\ gapAvailableFrom = 0

\* ---- Session lifecycle actions ----

MarkRunning ==
    /\ sessionState \in {"Standby", "Hibernated", "Suspended"}
    /\ sessionState' = "Running"
    /\ idle' = FALSE
    /\ UNCHANGED <<active, nextSeq, availableFrom, retainedBytes,
                   requestedAfter, gapDetected, gapRequestedAfter, gapAvailableFrom>>

SetActive(val) ==
    /\ val \in BOOLEAN
    /\ (val = TRUE => sessionState \in {"Standby", "Running"})
    /\ active' = val
    /\ UNCHANGED <<sessionState, idle, nextSeq, availableFrom, retainedBytes,
                   requestedAfter, gapDetected, gapRequestedAfter, gapAvailableFrom>>

MarkIdle ==
    /\ sessionState = "Running"
    /\ ~idle
    /\ idle' = TRUE
    /\ UNCHANGED <<sessionState, active, nextSeq, availableFrom, retainedBytes,
                   requestedAfter, gapDetected, gapRequestedAfter, gapAvailableFrom>>

MarkBusy ==
    /\ idle
    /\ idle' = FALSE
    /\ UNCHANGED <<sessionState, active, nextSeq, availableFrom, retainedBytes,
                   requestedAfter, gapDetected, gapRequestedAfter, gapAvailableFrom>>

Hibernate ==
    /\ sessionState = "Running"
    /\ ~active
    /\ idle
    /\ sessionState' = "Hibernated"
    /\ idle' = FALSE
    /\ UNCHANGED <<active, nextSeq, availableFrom, retainedBytes,
                   requestedAfter, gapDetected, gapRequestedAfter, gapAvailableFrom>>

Suspend ==
    /\ sessionState = "Running"
    /\ sessionState' = "Suspended"
    /\ active' = FALSE
    /\ idle' = FALSE
    /\ UNCHANGED <<nextSeq, availableFrom, retainedBytes,
                   requestedAfter, gapDetected, gapRequestedAfter, gapAvailableFrom>>

\* ---- Ring-buffer append / eviction & ReplayGap actions ----

PushChunk ==
    /\ nextSeq < MaxSeq
    /\ nextSeq' = nextSeq + 1
    /\ IF availableFrom = 0 THEN
           /\ availableFrom' = nextSeq
           /\ retainedBytes' = 1
       ELSE IF retainedBytes < Capacity THEN
           /\ availableFrom' = availableFrom
           /\ retainedBytes' = retainedBytes + 1
       ELSE
           /\ availableFrom' = availableFrom + 1
           /\ retainedBytes' = Capacity
    /\ UNCHANGED <<sessionState, active, idle,
                   requestedAfter, gapDetected, gapRequestedAfter, gapAvailableFrom>>

\* Consumer requests replay strictly after `cursor`.
\* Matches ReplayGap::compute(requested_after, available_from):
\*   if requested_after < available_from.saturating_sub(1) -> Some(ReplayGap)
ReplayRequest(cursor) ==
    /\ cursor \in 0..(nextSeq - 1)
    /\ requestedAfter' = cursor
    /\ IF availableFrom > 1 /\ cursor < availableFrom - 1 THEN
           /\ gapDetected' = TRUE
           /\ gapRequestedAfter' = cursor
           /\ gapAvailableFrom' = availableFrom
       ELSE
           /\ gapDetected' = FALSE
           /\ gapRequestedAfter' = 0
           /\ gapAvailableFrom' = 0
    /\ UNCHANGED <<sessionState, active, idle, nextSeq, availableFrom, retainedBytes>>

Stutter == UNCHANGED vars

Next ==
    \/ MarkRunning
    \/ SetActive(TRUE)
    \/ SetActive(FALSE)
    \/ MarkIdle
    \/ MarkBusy
    \/ Hibernate
    \/ Suspend
    \/ PushChunk
    \/ \E c \in 0..(nextSeq - 1) : ReplayRequest(c)
    \/ Stutter

Spec == Init /\ [][Next]_vars

\* ---- Safety invariants ----

NoHibernateActive ==
    ~(sessionState = "Hibernated" /\ active)

ReplayGapRangeValid ==
    gapDetected =>
        /\ gapRequestedAfter < gapAvailableFrom
        /\ gapAvailableFrom <= nextSeq

RetainedBytesWithinCapacity ==
    retainedBytes <= Capacity

SequenceMonotonic ==
    /\ nextSeq >= 1
    /\ (availableFrom = 0 \/ (availableFrom >= 1 /\ availableFrom <= nextSeq))

\* ---- Action properties ----

NoSilentByteDrop ==
    [][(requestedAfter' # requestedAfter \/ gapDetected' # gapDetected) =>
        (gapDetected' <=> (availableFrom' > 1 /\ requestedAfter' < availableFrom' - 1))]_vars

SeqAndAvailableMonotonic ==
    [][nextSeq' >= nextSeq /\ availableFrom' >= availableFrom]_vars

====
