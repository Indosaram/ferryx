---- MODULE BadgeConsistency ----
(*
 * Ferryx formal model for the Dock badge count.
 *
 * Mirrors:
 *   - ui/src/lib/attentionProjection.ts selectUnifiedInboxItems + selectUnifiedAttentionCounts:
 *     dockBadge counts every open session in `needsYou` or `unread`; a stale session (a paired
 *     session its host watcher can't reach, or a local session whose working lease expired)
 *     loses its demand (`needsYou`), while its reported completion (`unread`) still counts.
 *     A closed session is not in any input, so it counts nowhere.
 *   - ui/src/App.tsx UnifiedAttentionEffects: only the app-state leader window pushes the count,
 *     and it pushes again whenever the count or the leadership changes (`dirty`).
 *   - ui/src/lib/attentionProjection.ts createBadgeWriteQueue: at most one
 *     cmd_notification_set_badge_count IPC per window in flight, newest pending count kept,
 *     a pending count dropped once the window is no longer the leader.
 *   - src-tauri/src/ipc/notifications.rs cmd_notification_set_badge_count: invokes run on
 *     blocking threads and may complete in any order (Complete picks any in-flight entry).
 *
 *   - src-tauri/src/ipc/notifications.rs BadgeWriteOrder: each write takes a sequence number,
 *     shared by every window, when it reaches the backend; a write older than the last applied
 *     one is dropped and reported `stale`. Leadership may move while the old leader still has a
 *     write in flight, so that write can finish after the new leader's; the fence drops it.
 *     A write reaches the backend when it is sent (Push / Complete hand-off).
 * IPC failures are out of scope: they are reported and leave the Dock until the next change.
 * Drawing is out of scope (Windows reports `supported: false`); the model covers the count.
 *)
EXTENDS Naturals, FiniteSets, Sequences

CONSTANTS
    Sessions,
    Windows,
    MaxSeq      \* model bound on sequence numbers, keeps the state space finite

Groups == {"needsYou", "unread", "working", "seen"}
Counts == 0..Cardinality(Sessions)

VARIABLES
    group,      \* the session's attention group
    stale,      \* unreachable paired host, or an expired local working lease
    closed,     \* the session is gone from every projection input
    leader,     \* the window that owns the app-global badge
    dirty,      \* the leader's badge effect has not run since the last change
    inflight,   \* per window: counts whose IPC has been sent and not completed
    pending,    \* per window: the newest count waiting for the in-flight IPC (<<>> or <<n>>)
    badge,      \* the count the native side last applied
    nextSeq,    \* the backend's next write sequence number
    applied     \* the sequence number of the last applied write

vars == <<group, stale, closed, leader, dirty, inflight, pending, badge, nextSeq, applied>>

Counted(s) ==
    /\ ~closed[s]
    /\ \/ group[s] = "unread"
       \/ group[s] = "needsYou" /\ ~stale[s]

Expected == Cardinality({s \in Sessions : Counted(s)})

Idle(w) == inflight[w] = <<>> /\ pending[w] = <<>>

Quiescent == ~dirty /\ \A w \in Windows : Idle(w)

TypeOK ==
    /\ group \in [Sessions -> Groups]
    /\ stale \in [Sessions -> BOOLEAN]
    /\ closed \in [Sessions -> BOOLEAN]
    /\ leader \in Windows
    /\ dirty \in BOOLEAN
    /\ \A w \in Windows : Len(inflight[w]) <= 1
    /\ \A w \in Windows : \A i \in 1..Len(inflight[w]) :
           inflight[w][i].count \in Counts /\ inflight[w][i].seq < nextSeq
    /\ \A w \in Windows : pending[w] \in Seq(Counts) /\ Len(pending[w]) <= 1
    /\ badge \in Counts
    /\ applied < nextSeq /\ nextSeq <= MaxSeq

Init ==
    /\ group \in [Sessions -> Groups]
    /\ stale \in [Sessions -> BOOLEAN]
    /\ closed = [s \in Sessions |-> FALSE]
    /\ leader \in Windows
    /\ dirty = TRUE
    /\ inflight = [w \in Windows |-> <<>>]
    /\ pending = [w \in Windows |-> <<>>]
    /\ badge \in Counts
    /\ nextSeq = 1
    /\ applied = 0

SetGroup(s, g) ==
    /\ ~closed[s]
    /\ g # group[s]
    /\ group' = [group EXCEPT ![s] = g]
    /\ dirty' = TRUE
    /\ UNCHANGED <<stale, closed, leader, inflight, pending, badge>>
    /\ UNCHANGED <<nextSeq, applied>>

ToggleStale(s) ==
    /\ ~closed[s]
    /\ stale' = [stale EXCEPT ![s] = ~@]
    /\ dirty' = TRUE
    /\ UNCHANGED <<group, closed, leader, inflight, pending, badge>>
    /\ UNCHANGED <<nextSeq, applied>>

Close(s) ==
    /\ ~closed[s]
    /\ closed' = [closed EXCEPT ![s] = TRUE]
    /\ dirty' = TRUE
    /\ UNCHANGED <<group, stale, leader, inflight, pending, badge>>
    /\ UNCHANGED <<nextSeq, applied>>

\* The leader's effect hands the current count to its write queue.
Push ==
    /\ dirty
    /\ nextSeq < MaxSeq
    /\ dirty' = FALSE
    /\ IF inflight[leader] = <<>>
       THEN /\ inflight' = [inflight EXCEPT ![leader] = <<[count |-> Expected, seq |-> nextSeq]>>]
            /\ nextSeq' = nextSeq + 1
            /\ UNCHANGED pending
       ELSE /\ pending' = [pending EXCEPT ![leader] = <<Expected>>]
            /\ UNCHANGED <<inflight, nextSeq>>
    /\ UNCHANGED <<group, stale, closed, leader, badge, applied>>

RemoveAt(q, i) == SubSeq(q, 1, i - 1) \o SubSeq(q, i + 1, Len(q))

\* Any in-flight IPC may finish first; the backend applies it unless a newer write was applied.
\* A waiting count is sent (and sequenced) only if the window is still the leader.
Complete(w, i) ==
    /\ i \in 1..Len(inflight[w])
    /\ LET write == inflight[w][i]
           rest == RemoveAt(inflight[w], i)
           resend == rest = <<>> /\ pending[w] # <<>> /\ w = leader /\ nextSeq < MaxSeq
       IN
       /\ IF write.seq >= applied
          THEN badge' = write.count /\ applied' = write.seq
          ELSE UNCHANGED <<badge, applied>>
       /\ IF resend
          THEN /\ inflight' = [inflight EXCEPT ![w] = <<[count |-> pending[w][1], seq |-> nextSeq]>>]
               /\ nextSeq' = nextSeq + 1
               /\ pending' = [pending EXCEPT ![w] = <<>>]
          ELSE /\ inflight' = [inflight EXCEPT ![w] = rest]
               /\ pending' = IF rest = <<>> THEN [pending EXCEPT ![w] = <<>>] ELSE pending
               /\ UNCHANGED nextSeq
       \* The bound cut off a resend: keep the effect owed so the state never counts as settled.
       /\ dirty' = (dirty \/ (rest = <<>> /\ pending[w] # <<>> /\ w = leader /\ ~resend))
    /\ UNCHANGED <<group, stale, closed, leader>>

HandOver(w) ==
    /\ w # leader
    /\ leader' = w
    /\ dirty' = TRUE
    /\ UNCHANGED <<group, stale, closed, inflight, pending, badge>>
    /\ UNCHANGED <<nextSeq, applied>>

Next ==
    \/ \E s \in Sessions, g \in Groups : SetGroup(s, g)
    \/ \E s \in Sessions : ToggleStale(s)
    \/ \E s \in Sessions : Close(s)
    \/ Push
    \/ \E w \in Windows : \E i \in 1..Len(inflight[w]) : Complete(w, i)
    \/ \E w \in Windows : HandOver(w)

Spec == Init /\ [][Next]_vars

\* Once updates settle, the Dock shows exactly the count the projection defines.
BadgeSettles == Quiescent => badge = Expected

\* Every session seen or closed: the Dock is empty.
ZeroWhenAllSeenOrClosed ==
    (Quiescent /\ \A s \in Sessions : closed[s] \/ group[s] = "seen") => badge = 0

\* A closed session never leaves a count behind.
ClosedNoResidual ==
    Quiescent => badge <= Cardinality({s \in Sessions : ~closed[s]})

\* The write queue keeps one IPC per window in flight, so completion order cannot matter.
AtMostOneInFlight == \A w \in Windows : Len(inflight[w]) <= 1

====
