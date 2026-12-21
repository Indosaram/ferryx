---- MODULE RemoteDesktopLock ----
(*
 * Ferryx formal model for RemoteDesktopLock epoch fencing and paired-host routing.
 *
 * Mirrors crates/ferryx-core/src/protocol_kernels.rs:
 *   - RemoteDesktopLock::acquire
 *   - RemoteDesktopLock::validate_epoch
 *   - RemoteDesktopLock::release
 *   - RemoteDesktopLock::clear_if_epoch
 *
 * Guarantees stale remote sessions (older epoch) or unpaired hosts cannot
 * mutate or release an active desktop-locked session.
 *)
EXTENDS Naturals

CONSTANTS
    MaxEpoch,
    Hosts

HostOrNone == Hosts \cup {"None"}

VARIABLES
    currentEpoch,    \* 0..MaxEpoch
    locked,          \* BOOLEAN
    lockedEpoch,     \* 0..MaxEpoch (valid when locked = TRUE)
    lockedHost       \* \in HostOrNone

vars == <<currentEpoch, locked, lockedEpoch, lockedHost>>

TypeOK ==
    /\ currentEpoch \in 0..MaxEpoch
    /\ locked \in BOOLEAN
    /\ lockedEpoch \in 0..MaxEpoch
    /\ lockedHost \in HostOrNone

Init ==
    /\ currentEpoch = 0
    /\ locked = FALSE
    /\ lockedEpoch = 0
    /\ lockedHost = "None"

Acquire(host, epoch) ==
    /\ host \in Hosts
    /\ epoch \in 1..MaxEpoch
    /\ epoch >= currentEpoch
    /\ (~locked \/ epoch > lockedEpoch)
    /\ currentEpoch' = epoch
    /\ locked' = TRUE
    /\ lockedEpoch' = epoch
    /\ lockedHost' = host

Mutate(host, epoch) ==
    /\ host \in Hosts
    /\ epoch \in 1..MaxEpoch
    /\ locked
    /\ epoch = lockedEpoch
    /\ host = lockedHost
    /\ UNCHANGED vars

Release(host, epoch) ==
    /\ host \in Hosts
    /\ epoch \in 1..MaxEpoch
    /\ locked
    /\ epoch = lockedEpoch
    /\ host = lockedHost
    /\ locked' = FALSE
    /\ lockedHost' = "None"
    /\ UNCHANGED <<currentEpoch, lockedEpoch>>

ClearIfEpoch(host, epoch) ==
    /\ host \in Hosts
    /\ epoch \in 1..MaxEpoch
    /\ IF locked /\ epoch = lockedEpoch /\ host = lockedHost THEN
           /\ locked' = FALSE
           /\ lockedHost' = "None"
           /\ UNCHANGED <<currentEpoch, lockedEpoch>>
       ELSE
           /\ UNCHANGED vars

Stutter == UNCHANGED vars

Next ==
    \/ \E h \in Hosts, e \in 1..MaxEpoch : Acquire(h, e)
    \/ \E h \in Hosts, e \in 1..MaxEpoch : Mutate(h, e)
    \/ \E h \in Hosts, e \in 1..MaxEpoch : Release(h, e)
    \/ \E h \in Hosts, e \in 1..MaxEpoch : ClearIfEpoch(h, e)
    \/ Stutter

Spec == Init /\ [][Next]_vars

\* ---- Safety invariants ----

EpochMatchesLock ==
    locked => (lockedEpoch = currentEpoch)

LockHasHost ==
    locked => (lockedHost # "None")

UnlockClearsHost ==
    (~locked) => (lockedHost = "None")

LockedEpochBounded ==
    locked => (lockedEpoch >= 1 /\ lockedEpoch <= MaxEpoch)

\* ---- Action properties ----

EpochNeverDecreases ==
    [][currentEpoch' >= currentEpoch]_vars

StrictEpochTakeover ==
    [][(locked /\ locked' /\ lockedEpoch' # lockedEpoch) => (lockedEpoch' > lockedEpoch)]_vars

NoHostChangeWithoutEpochBump ==
    [][(locked /\ locked' /\ lockedHost' # lockedHost) => (lockedEpoch' > lockedEpoch)]_vars

====
