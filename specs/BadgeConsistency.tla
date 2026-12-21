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
 * Leadership hands over only while the old leader has nothing in flight: two windows cannot
 * order their IPCs against each other, so an old leader's IPC that completes after the new
 * leader's would leave its older count (a known gap; it needs a backend ordering stamp).
 * IPC failures are out of scope: they are reported and leave the Dock until the next change.
 * Drawing is out of scope (Windows reports `supported: false`); the model covers the count.
 *)
EXTENDS Naturals, FiniteSets, Sequences

CONSTANTS
    Sessions,
    Windows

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
    badge       \* the count the native side last applied

vars == <<group, stale, closed, leader, dirty, inflight, pending, badge>>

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
    /\ \A w \in Windows : inflight[w] \in Seq(Counts) /\ Len(inflight[w]) <= 1
    /\ \A w \in Windows : pending[w] \in Seq(Counts) /\ Len(pending[w]) <= 1
    /\ badge \in Counts

Init ==
    /\ group \in [Sessions -> Groups]
    /\ stale \in [Sessions -> BOOLEAN]
    /\ closed = [s \in Sessions |-> FALSE]
    /\ leader \in Windows
    /\ dirty = TRUE
    /\ inflight = [w \in Windows |-> <<>>]
    /\ pending = [w \in Windows |-> <<>>]
    /\ badge \in Counts

SetGroup(s, g) ==
    /\ ~closed[s]
    /\ g # group[s]
    /\ group' = [group EXCEPT ![s] = g]
    /\ dirty' = TRUE
    /\ UNCHANGED <<stale, closed, leader, inflight, pending, badge>>

ToggleStale(s) ==
    /\ ~closed[s]
    /\ stale' = [stale EXCEPT ![s] = ~@]
    /\ dirty' = TRUE
    /\ UNCHANGED <<group, closed, leader, inflight, pending, badge>>

Close(s) ==
    /\ ~closed[s]
    /\ closed' = [closed EXCEPT ![s] = TRUE]
    /\ dirty' = TRUE
    /\ UNCHANGED <<group, stale, leader, inflight, pending, badge>>

\* The leader's effect hands the current count to its write queue.
Push ==
    /\ dirty
    /\ dirty' = FALSE
    /\ IF inflight[leader] = <<>>
       THEN /\ inflight' = [inflight EXCEPT ![leader] = <<Expected>>]
            /\ UNCHANGED pending
       ELSE /\ pending' = [pending EXCEPT ![leader] = <<Expected>>]
            /\ UNCHANGED inflight
    /\ UNCHANGED <<group, stale, closed, leader, badge>>

RemoveAt(q, i) == SubSeq(q, 1, i - 1) \o SubSeq(q, i + 1, Len(q))

\* Any in-flight IPC may finish first; the native side applies its count when it does.
Complete(w, i) ==
    /\ i \in 1..Len(inflight[w])
    /\ badge' = inflight[w][i]
    /\ LET rest == RemoveAt(inflight[w], i) IN
       IF rest = <<>> /\ pending[w] # <<>> /\ w = leader
       THEN /\ inflight' = [inflight EXCEPT ![w] = pending[w]]
            /\ pending' = [pending EXCEPT ![w] = <<>>]
       ELSE /\ inflight' = [inflight EXCEPT ![w] = rest]
            /\ pending' = IF rest = <<>>
                          THEN [pending EXCEPT ![w] = <<>>]
                          ELSE pending
    /\ UNCHANGED <<group, stale, closed, leader, dirty>>

HandOver(w) ==
    /\ w # leader
    /\ Idle(leader)
    /\ leader' = w
    /\ dirty' = TRUE
    /\ UNCHANGED <<group, stale, closed, inflight, pending, badge>>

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
