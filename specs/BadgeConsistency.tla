---- MODULE BadgeConsistency ----
(*
 * Ferryx formal model for the Dock badge count.
 *
 * Mirrors:
 *   - ui/src/lib/attentionProjection.ts selectUnifiedInboxItems + selectUnifiedAttentionCounts:
 *     `Projected` follows the code's loops: a fleet session gives a row when it is unread, or
 *     needsYou with live demand (`isDemandLive`); a decision gives a row when its session is in
 *     the fleet, its demand is live and it is not working; rows merge by session.
 *     `Expected` states the count independently, and `ProjectionMatchesDefinition` checks them.
 *   - ui/src/App.tsx UnifiedAttentionEffects + ui/src/lib/tauri.ts setBadgeCount: every window
 *     sends its count after each change, stamped with its own rising clientSeq. The IPC
 *     transport delivers in any order (`net` is a set). Windows observe changes at their own
 *     pace: one that does not lead may send any count at any time (`SendLagging`: a throttled
 *     webview, late peer items) and may stay behind forever. Only the leader's view has to
 *     catch up, which is why the backend picks one window's count instead of the last arrival.
 *   - src-tauri/src/notification/badge.rs BadgeWriteOrder: the backend keeps each window's
 *     newest write and drops one that is not newer; the badge leader is the focused window,
 *     else Primary, taken from native focus events, so only one window ever leads; the shown
 *     count is the leader's newest, or Primary's while the leader has none. One apply runs at
 *     a time and a target that changes meanwhile is applied after it.
 *
 * Out of scope: IPC failures, Dock drawing (Windows reports `supported: false`), window close
 * (a closed window's entry is removed the same way the focus fallback works), page reload (the
 * backend resets that window's clientSeq; covered by Rust and UI tests).
 *)
EXTENDS Integers, FiniteSets

CONSTANTS
    Sessions,
    Windows,
    Primary,
    MaxSeq      \* model bound on each window's clientSeq; keeps the state space finite

ASSUME Primary \in Windows

Groups == {"needsYou", "unread", "working", "seen"}
Counts == 0..Cardinality(Sessions)
NoWindow == "none"
NoCount == -1

VARIABLES
    group,      \* the session's attention group
    stale,      \* unreachable paired host, or an expired local working lease
    closed,     \* the session left the fleet
    decision,   \* the hub holds an escalated decision for the session
    dirty,      \* per window: its badge effect has not run since the last change
    nextSeq,    \* per window: the clientSeq its next write gets
    net,        \* writes sent and not yet handled by the backend
    latest,     \* backend: per window, the newest write [seq, count] (seq 0 = none)
    focused,    \* backend: the focused app window, or NoWindow
    wanted,     \* backend: the count the Dock should show (NoCount before first write)
    needsApply, \* backend: wanted changed since the last apply started
    inFlight,   \* backend: counts whose apply is currently running
    badge       \* the count the native side last applied

vars == <<group, stale, closed, decision, dirty, nextSeq, net, latest, focused, wanted,
          needsApply, inFlight, badge>>
sessionVars == <<group, stale, closed, decision>>

FleetRow(s) == ~closed[s] /\ (group[s] = "unread" \/ (group[s] = "needsYou" /\ ~stale[s]))
DecisionRow(s) == decision[s] /\ ~closed[s] /\ ~stale[s] /\ group[s] # "working"
Projected == Cardinality({s \in Sessions : FleetRow(s) \/ DecisionRow(s)})

\* A session counts once when it finished unread, or when it waits on the owner (needsYou or
\* an open decision on a session that is not working) and its host can be reached.
Waits(s) == group[s] = "needsYou" \/ (decision[s] /\ group[s] # "working")
Counted(s) == ~closed[s] /\ (group[s] = "unread" \/ (Waits(s) /\ ~stale[s]))
Expected == Cardinality({s \in Sessions : Counted(s)})

TargetOf(l, f) ==
    IF l[Leader(f)].seq > 0 THEN l[Leader(f)].count
    ELSE IF l[Primary].seq > 0 THEN l[Primary].count
    ELSE wanted

Leader(f) == IF f = NoWindow THEN Primary ELSE f

Quiescent ==
    /\ ~dirty[Leader(focused)]
    /\ net = {}
    /\ inFlight = {}
    /\ ~needsApply

Write == [w : Windows, seq : 1..MaxSeq, count : Counts]

TypeOK ==
    /\ group \in [Sessions -> Groups]
    /\ stale \in [Sessions -> BOOLEAN]
    /\ closed \in [Sessions -> BOOLEAN]
    /\ decision \in [Sessions -> BOOLEAN]
    /\ dirty \in [Windows -> BOOLEAN]
    /\ nextSeq \in [Windows -> 1..MaxSeq]
    /\ net \subseteq Write
    /\ latest \in [Windows -> [seq : 0..MaxSeq, count : Counts]]
    /\ focused \in Windows \cup {NoWindow}
    /\ wanted \in Counts \cup {NoCount}
    /\ needsApply \in BOOLEAN
    /\ inFlight \subseteq Counts
    /\ badge \in Counts

Init ==
    /\ group \in [Sessions -> Groups]
    /\ stale \in [Sessions -> BOOLEAN]
    /\ closed = [s \in Sessions |-> FALSE]
    /\ decision = [s \in Sessions |-> FALSE]
    /\ dirty = [w \in Windows |-> TRUE]
    /\ nextSeq = [w \in Windows |-> 1]
    /\ net = {}
    /\ latest = [w \in Windows |-> [seq |-> 0, count |-> 0]]
    /\ focused = NoWindow
    /\ wanted = NoCount
    /\ needsApply = FALSE
    /\ inFlight = {}
    /\ badge = 0

Changed ==
    /\ dirty' = [w \in Windows |-> TRUE]
    /\ UNCHANGED <<nextSeq, net, latest, focused, wanted, needsApply, inFlight, badge>>

SetGroup(s, g) ==
    /\ ~closed[s] /\ g # group[s]
    /\ group' = [group EXCEPT ![s] = g]
    /\ UNCHANGED <<stale, closed, decision>>
    /\ Changed

ToggleStale(s) ==
    /\ ~closed[s]
    /\ stale' = [stale EXCEPT ![s] = ~@]
    /\ UNCHANGED <<group, closed, decision>>
    /\ Changed

ToggleDecision(s) ==
    /\ decision' = [decision EXCEPT ![s] = ~@]
    /\ UNCHANGED <<group, stale, closed>>
    /\ Changed

Close(s) ==
    /\ ~closed[s]
    /\ closed' = [closed EXCEPT ![s] = TRUE]
    /\ UNCHANGED <<group, stale, decision>>
    /\ Changed

\* A window's effect sends its projected count, stamped with its next clientSeq.
Send(w) ==
    /\ dirty[w]
    /\ nextSeq[w] < MaxSeq
    /\ dirty' = [dirty EXCEPT ![w] = FALSE]
    /\ net' = net \cup {[w |-> w, seq |-> nextSeq[w], count |-> Projected]}
    /\ nextSeq' = [nextSeq EXCEPT ![w] = @ + 1]
    /\ UNCHANGED <<latest, focused, wanted, needsApply, inFlight, badge>>
    /\ UNCHANGED sessionVars

\* A window that does not lead reports whatever its lagging view holds; it stays dirty until it
\* catches up.
SendLagging(w, c) ==
    /\ w # Leader(focused)
    /\ nextSeq[w] < MaxSeq
    /\ dirty' = [dirty EXCEPT ![w] = TRUE]
    /\ net' = net \cup {[w |-> w, seq |-> nextSeq[w], count |-> c]}
    /\ nextSeq' = [nextSeq EXCEPT ![w] = @ + 1]
    /\ UNCHANGED <<latest, focused, wanted, needsApply, inFlight, badge>>
    /\ UNCHANGED sessionVars

\* The backend handles a write, in whatever order the transport delivers them.
Arrive(m) ==
    /\ net' = net \ {m}
    /\ IF m.seq > latest[m.w].seq
       THEN LET l == [latest EXCEPT ![m.w] = [seq |-> m.seq, count |-> m.count]]
                t == TargetOf(l, focused)
            IN
            /\ latest' = l
            /\ wanted' = t
            /\ needsApply' = (needsApply \/ t # wanted)
       ELSE UNCHANGED <<latest, wanted, needsApply>>
    /\ UNCHANGED <<dirty, nextSeq, focused, inFlight, badge>>
    /\ UNCHANGED sessionVars

Focus(w) ==
    /\ focused # w
    /\ LET t == TargetOf(latest, w) IN
       /\ focused' = w
       /\ wanted' = t
       /\ needsApply' = (needsApply \/ t # wanted)
    /\ UNCHANGED <<dirty, nextSeq, net, latest, inFlight, badge>>
    /\ UNCHANGED sessionVars

Blur(w) ==
    /\ focused = w
    /\ LET t == TargetOf(latest, NoWindow) IN
       /\ focused' = NoWindow
       /\ wanted' = t
       /\ needsApply' = (needsApply \/ t # wanted)
    /\ UNCHANGED <<dirty, nextSeq, net, latest, inFlight, badge>>
    /\ UNCHANGED sessionVars

BeginApply ==
    /\ inFlight = {}
    /\ needsApply
    /\ wanted \in Counts
    /\ inFlight' = inFlight \cup {wanted}
    /\ needsApply' = FALSE
    /\ UNCHANGED <<dirty, nextSeq, net, latest, focused, wanted, badge>>
    /\ UNCHANGED sessionVars

FinishApply ==
    /\ \E c \in inFlight :
        /\ inFlight' = inFlight \ {c}
        /\ badge' = c
    /\ UNCHANGED <<dirty, nextSeq, net, latest, focused, wanted, needsApply>>
    /\ UNCHANGED sessionVars

Next ==
    \/ \E s \in Sessions, g \in Groups : SetGroup(s, g)
    \/ \E s \in Sessions : ToggleStale(s) \/ ToggleDecision(s) \/ Close(s)
    \/ \E w \in Windows : Send(w) \/ Focus(w) \/ Blur(w)
    \/ \E w \in Windows, c \in Counts : SendLagging(w, c)
    \/ \E m \in net : Arrive(m)
    \/ BeginApply
    \/ FinishApply

Spec == Init /\ [][Next]_vars

\* The code's projection gives the count the definition states.
ProjectionMatchesDefinition == Projected = Expected

\* Once the leader has caught up and updates settle, the Dock shows exactly that count, whichever window leads.
BadgeSettles == Quiescent => badge = Expected

\* Every session seen with no open decision, or closed: the Dock is empty.
ZeroWhenAllSeenOrClosed ==
    (Quiescent /\ \A s \in Sessions : closed[s] \/ (group[s] = "seen" /\ ~decision[s])) => badge = 0

\* A closed session never leaves a count behind.
ClosedNoResidual ==
    Quiescent => badge <= Cardinality({s \in Sessions : ~closed[s]})

====
