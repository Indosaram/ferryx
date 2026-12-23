---- MODULE BadgeConsistency ----
(*
 * Ferryx formal model for the Dock badge count.
 *
 * Two parts that share nothing but the count, so each behaviour is one or the other (`phase`)
 * and the state space is their sum, not their product.
 *
 * "projection" mirrors ui/src/lib/attentionProjection.ts selectUnifiedInboxItems +
 * selectUnifiedAttentionCounts: `Projected` follows the code's loops: a fleet session gives a
 * row when it is unread, or needsYou with live demand (`isDemandLive`); a decision gives a row
 * when its session is in the fleet, its demand is live and it is not working; rows merge by
 * session. `Expected` states the count independently.
 *
 * "backend" mirrors how that count reaches the Dock, with `truth` standing for the projected
 * count:
 *   - ui/src/App.tsx UnifiedAttentionEffects + ui/src/lib/tauri.ts setBadgeCount: every page
 *     takes a generation above every earlier page's (a counter in web storage) and stamps its
 *     writes with it and a rising clientSeq. The IPC transport delivers in any order (`net` is
 *     a set), also after the page was replaced or its window closed. A window that does not
 *     lead may send a wrong count (`SendLagging`) and may stay behind forever.
 *   - src-tauri/src/notification/badge.rs BadgeWriteOrder: the newest write per window by
 *     (page, seq) is kept; a closed window's writes are dropped; the leader is the focused
 *     window, else the last focused survivor once the previous leader closed, else Primary;
 *     the shown count is the leader's, else Primary's, else a focused survivor's, else any
 *     open window's, else 0. One apply runs at a time; a failed one is due again only after a
 *     later write or window event. The backend learns nothing from a page reload.
 *
 * Bounds (BadgeConsistency.cfg): three windows, so "Primary before any other window" differs
 * from "any other window"; at most MaxSends writes and MaxPages reloads or reopenings per
 * behaviour; counts 0..1 in the backend (a right and a wrong one).
 *
 * Out of scope: Dock drawing (Windows reports `supported: false`), loss of web storage, and a
 * window that closes before any of its writes arrived and is rebuilt under the same label.
 *)
EXTENDS Integers, Sequences, FiniteSets

CONSTANTS
    Sessions,
    Windows,
    Primary,
    MaxSends,   \* writes sent in one behaviour
    MaxPages    \* reloads and reopenings in one behaviour

ASSUME Primary \in Windows

Groups == {"needsYou", "unread", "working", "seen"}
Counts == 0..1
NoWindow == "none"
NoCount == -1

VARIABLES
    phase,      \* "projection" or "backend"
    group,      \* the session's attention group
    stale,      \* unreachable paired host, or an expired local working lease
    closed,     \* the session left the fleet
    decision,   \* the hub holds an escalated decision for the session
    truth,      \* the count an up-to-date window projects
    alive,      \* per window: it is open
    page,       \* per window: the generation of its page
    seq,        \* per window: the clientSeq of its last write
    dirty,      \* per window: its badge effect has not run since the last change
    sends,
    pages,      \* reloads and reopenings so far
    net,        \* writes sent and not yet handled by the backend
    latest,     \* backend: per window, the newest write [page, seq, count]
    focused,    \* backend: the focused app window, or NoWindow
    history,    \* backend: open windows that have been focused, the most recent last
    heir,       \* backend: the leader while unfocused, after the previous one closed
    wanted,     \* backend: the count the Dock should show (NoCount before first write)
    due,        \* backend: an apply should start
    synced,     \* backend: the Dock accepted the current target
    inFlight,   \* backend: the running apply [count, current]
    badge,      \* what the Dock shows
    successor,  \* ghost: the window that must lead after the leader closed
    poked       \* ghost: a write or window event arrived since the last apply started

sessionVars == <<group, stale, closed, decision>>
pageVars == <<truth, alive, page, seq, dirty, sends, pages>>
selectVars == <<latest, focused, history, heir, wanted, successor>>
applyVars == <<due, synced, inFlight, badge, poked>>
vars == <<phase, group, stale, closed, decision, truth, alive, page, seq, dirty, sends, pages,
          net, latest, focused, history, heir, wanted, due, synced, inFlight, badge, successor,
          poked>>

FleetRow(s) == ~closed[s] /\ (group[s] = "unread" \/ (group[s] = "needsYou" /\ ~stale[s]))
DecisionRow(s) == decision[s] /\ ~closed[s] /\ ~stale[s] /\ group[s] # "working"
Projected == Cardinality({s \in Sessions : FleetRow(s) \/ DecisionRow(s)})

\* A session counts once when it finished unread, or when it waits on the owner (needsYou or
\* an open decision on a session that is not working) and its host can be reached.
Waits(s) == group[s] = "needsYou" \/ (decision[s] /\ group[s] # "working")
Counted(s) == ~closed[s] /\ (group[s] = "unread" \/ (Waits(s) /\ ~stale[s]))
Expected == Cardinality({s \in Sessions : Counted(s)})

Leader(f, h) == IF f # NoWindow THEN f ELSE IF h # NoWindow THEN h ELSE Primary
Has(l, w) == l[w].count # NoCount
Last(s) == IF s = <<>> THEN NoWindow ELSE s[Len(s)]
Without(s, w) == SelectSeq(s, LAMBDA x : x # w)

\* The window whose count is shown, or NoWindow.
ShownWindow(l, f, h, past) ==
    LET counted == SelectSeq(past, LAMBDA x : Has(l, x)) IN
    IF Has(l, Leader(f, h)) THEN Leader(f, h)
    ELSE IF Has(l, Primary) THEN Primary
    ELSE IF counted # <<>> THEN Last(counted)
    ELSE IF \E w \in Windows : Has(l, w) THEN CHOOSE w \in Windows : Has(l, w)
    ELSE NoWindow

TargetOf(l, f, h, past) ==
    LET w == ShownWindow(l, f, h, past) IN
    IF w # NoWindow THEN l[w].count
    ELSE IF wanted = NoCount THEN NoCount
    ELSE 0

\* Every accepted write and window event ends here.
Retarget(l, f, h, past) ==
    LET t == TargetOf(l, f, h, past)
        changed == t # wanted
        current == synced /\ ~changed
    IN
    /\ latest' = l
    /\ focused' = f
    /\ heir' = h
    /\ history' = past
    /\ wanted' = t
    /\ synced' = current
    /\ due' = (due \/ ~current)
    /\ inFlight' = IF changed THEN {[a EXCEPT !.current = FALSE] : a \in inFlight} ELSE inFlight
    /\ poked' = TRUE
    /\ UNCHANGED badge

NoWrite == [page |-> 0, seq |-> 0, count |-> NoCount]
Newer(m) == \/ m.page > latest[m.w].page
            \/ m.page = latest[m.w].page /\ m.seq > latest[m.w].seq

Write == [w : Windows, page : Nat, seq : 1..MaxSends, count : Counts]

TypeOK ==
    /\ phase \in {"projection", "backend"}
    /\ group \in [Sessions -> Groups]
    /\ stale \in [Sessions -> BOOLEAN]
    /\ closed \in [Sessions -> BOOLEAN]
    /\ decision \in [Sessions -> BOOLEAN]
    /\ truth \in Counts
    /\ alive \in [Windows -> BOOLEAN]
    /\ dirty \in [Windows -> BOOLEAN]
    /\ sends \in 0..MaxSends
    /\ pages \in 0..MaxPages
    /\ \A m \in net : m \in Write
    /\ focused \in Windows \cup {NoWindow}
    /\ heir \in Windows \cup {NoWindow}
    /\ wanted \in Counts \cup {NoCount}
    /\ due \in BOOLEAN
    /\ synced \in BOOLEAN
    /\ \A a \in inFlight : a.count \in Counts /\ a.current \in BOOLEAN
    /\ badge \in Counts

WindowOrder == CHOOSE s \in [1..Cardinality(Windows) -> Windows] :
    \A i, j \in DOMAIN s : i # j => s[i] # s[j]

Init ==
    /\ phase \in {"projection", "backend"}
    /\ IF phase = "projection"
       THEN /\ group \in [Sessions -> Groups]
            /\ stale \in [Sessions -> BOOLEAN]
       ELSE /\ group = [s \in Sessions |-> "seen"]
            /\ stale = [s \in Sessions |-> FALSE]
    /\ closed = [s \in Sessions |-> FALSE]
    /\ decision = [s \in Sessions |-> FALSE]
    /\ truth = 1
    /\ alive = [w \in Windows |-> TRUE]
    /\ page = [w \in Windows |-> CHOOSE i \in DOMAIN WindowOrder : WindowOrder[i] = w]
    /\ seq = [w \in Windows |-> 0]
    /\ dirty = [w \in Windows |-> TRUE]
    /\ sends = 0
    /\ pages = 0
    /\ net = {}
    /\ latest = [w \in Windows |-> NoWrite]
    /\ focused = NoWindow
    /\ history = <<>>
    /\ heir = NoWindow
    /\ wanted = NoCount
    /\ due = FALSE
    /\ synced = TRUE
    /\ inFlight = {}
    /\ badge = 0
    /\ successor = NoWindow
    /\ poked = FALSE

SessionStep ==
    /\ phase = "projection"
    /\ UNCHANGED <<phase, pageVars, net, selectVars, applyVars>>

SetGroup(s, g) ==
    /\ ~closed[s] /\ g # group[s]
    /\ group' = [group EXCEPT ![s] = g]
    /\ UNCHANGED <<stale, closed, decision>>
    /\ SessionStep

ToggleStale(s) ==
    /\ ~closed[s]
    /\ stale' = [stale EXCEPT ![s] = ~@]
    /\ UNCHANGED <<group, closed, decision>>
    /\ SessionStep

ToggleDecision(s) ==
    /\ decision' = [decision EXCEPT ![s] = ~@]
    /\ UNCHANGED <<group, stale, closed>>
    /\ SessionStep

Close(s) ==
    /\ ~closed[s]
    /\ closed' = [closed EXCEPT ![s] = TRUE]
    /\ UNCHANGED <<group, stale, decision>>
    /\ SessionStep

\* The projected count changes; every window has to catch up.
ChangeTruth ==
    /\ truth' = 1 - truth
    /\ dirty' = [w \in Windows |-> TRUE]
    /\ UNCHANGED <<alive, page, seq, sends, pages, net, selectVars, applyVars>>

Post(w, c) ==
    /\ alive[w]
    /\ sends < MaxSends
    /\ sends' = sends + 1
    /\ seq' = [seq EXCEPT ![w] = @ + 1]
    /\ net' = net \cup {[w |-> w, page |-> page[w], seq |-> seq[w] + 1, count |-> c]}
    /\ UNCHANGED <<truth, alive, page, pages, selectVars, applyVars>>

Send(w) ==
    /\ dirty[w]
    /\ dirty' = [dirty EXCEPT ![w] = FALSE]
    /\ Post(w, truth)

\* A window that neither leads nor is shown reports what its lagging view holds; it stays
\* dirty until it catches up.
SendLagging(w) ==
    /\ w # Leader(focused, heir)
    /\ w # ShownWindow(latest, focused, heir, history)
    /\ dirty' = [dirty EXCEPT ![w] = TRUE]
    /\ Post(w, 1 - truth)

NextPage == Cardinality(Windows) + pages + 1

\* A new page: a reload of an open window, or a closed window built again.
LoadPage(w) ==
    /\ pages < MaxPages
    /\ pages' = pages + 1
    /\ alive' = [alive EXCEPT ![w] = TRUE]
    /\ page' = [page EXCEPT ![w] = NextPage]
    /\ seq' = [seq EXCEPT ![w] = 0]
    /\ dirty' = [dirty EXCEPT ![w] = TRUE]
    /\ UNCHANGED <<truth, sends, net, selectVars, applyVars>>

CloseWindow(w) ==
    /\ alive[w]
    /\ alive' = [alive EXCEPT ![w] = FALSE]
    /\ LET past == Without(history, w)
           f == IF focused = w THEN NoWindow ELSE focused
           led == Leader(focused, heir) = w
           h == IF led THEN Last(past) ELSE heir
       IN
       /\ successor' = IF led THEN Last(past) ELSE successor
       /\ Retarget([latest EXCEPT ![w].count = NoCount], f, h, past)
    /\ UNCHANGED <<truth, page, seq, dirty, sends, pages, net>>

\* The backend handles a write, in whatever order the transport delivers them. A window closed
\* and not built again is not alive; its stamp stays for a rebuilt one.
Arrive(m) ==
    /\ net' = net \ {m}
    /\ IF alive[m.w] /\ Newer(m)
       THEN /\ Retarget([latest EXCEPT ![m.w] = [page |-> m.page, seq |-> m.seq, count |-> m.count]],
                        focused, heir, history)
            /\ UNCHANGED successor
       ELSE UNCHANGED <<selectVars, applyVars>>
    /\ UNCHANGED pageVars

Focus(w) ==
    /\ alive[w] /\ focused # w
    /\ successor' = NoWindow
    /\ Retarget(latest, w, NoWindow, Append(Without(history, w), w))
    /\ UNCHANGED <<pageVars, net>>

Blur(w) ==
    /\ focused = w
    /\ Retarget(latest, NoWindow, heir, history)
    /\ UNCHANGED <<pageVars, net, successor>>

BeginApply ==
    /\ inFlight = {}
    /\ due /\ ~synced
    /\ inFlight' = inFlight \cup {[count |-> wanted, current |-> TRUE]}
    /\ due' = FALSE
    /\ poked' = FALSE
    /\ UNCHANGED <<pageVars, net, selectVars, synced, badge>>

FinishApply ==
    /\ \E a \in inFlight :
        /\ inFlight' = inFlight \ {a}
        /\ badge' = a.count
        /\ synced' = a.current
    /\ UNCHANGED <<pageVars, net, selectVars, due, poked>>

FailApply ==
    /\ \E a \in inFlight : inFlight' = inFlight \ {a}
    /\ UNCHANGED <<pageVars, net, selectVars, due, synced, badge, poked>>

Next ==
    \/ \E s \in Sessions, g \in Groups : SetGroup(s, g)
    \/ \E s \in Sessions : ToggleStale(s) \/ ToggleDecision(s) \/ Close(s)
    \/ /\ phase = "backend"
       /\ UNCHANGED <<phase, sessionVars>>
       /\ \/ ChangeTruth
          \/ \E w \in Windows :
                Send(w) \/ SendLagging(w) \/ LoadPage(w) \/ CloseWindow(w) \/ Focus(w) \/ Blur(w)
          \/ \E m \in net : Arrive(m)
          \/ BeginApply
          \/ FinishApply
          \/ FailApply

Spec == Init /\ [][Next]_vars

\* The code's projection gives the count the definition states.
ProjectionMatchesDefinition == phase = "projection" => Projected = Expected

\* Nothing waits: the projection gives 0. Closed sessions never count.
ZeroWhenAllSeenOrClosed ==
    (phase = "projection" /\ \A s \in Sessions : closed[s] \/ (group[s] = "seen" /\ ~decision[s]))
        => Projected = 0
ClosedNoResidual ==
    phase = "projection" => Projected <= Cardinality({s \in Sessions : ~closed[s]})

CaughtUp(w) == w = NoWindow \/ ~alive[w] \/ ~dirty[w]

Quiescent ==
    /\ net = {}
    /\ inFlight = {}
    /\ synced
    /\ CaughtUp(Leader(focused, heir))
    /\ CaughtUp(ShownWindow(latest, focused, heir, history))

\* Once the shown window has caught up and updates settle, the Dock shows its count, or 0 when
\* no window has one.
BadgeSettles ==
    Quiescent => badge = IF \E w \in Windows : Has(latest, w) THEN truth ELSE 0

\* The leader's count, else the primary's, else nothing is left to show.
FallbackOrder ==
    LET l == Leader(focused, heir) IN
    /\ Has(latest, l) => wanted = latest[l].count
    /\ (~Has(latest, l) /\ Has(latest, Primary)) => wanted = latest[Primary].count
    /\ (\A w \in Windows : ~Has(latest, w)) => wanted \in {NoCount, 0}

OneApplyAtATime == Cardinality(inFlight) <= 1

ClosedNeverCounted == \A w \in Windows : ~alive[w] => ~Has(latest, w)

\* After the leader closed, the last focused survivor's count shows until something is focused.
CloseFallsBackToLastFocused ==
    (focused = NoWindow /\ successor # NoWindow /\ Has(latest, successor))
        => wanted = latest[successor].count

\* Neither the leader nor the primary has a count: the last focused window that has one shows.
LastFocusedShowsLast ==
    LET counted == SelectSeq(history, LAMBDA w : Has(latest, w)) IN
    (~Has(latest, Leader(focused, heir)) /\ ~Has(latest, Primary) /\ counted # <<>>)
        => wanted = latest[Last(counted)].count

\* Only a closed leader leaves an heir, and the next focus ends it.
HeirOnlyAfterLeaderClosed == heir \in {NoWindow, successor}

\* Closing a window that does not lead leaves the leader alone.
CloseKeepsOtherLeader ==
    [][\A w \in Windows : (alive[w] /\ ~alive'[w] /\ Leader(focused, heir) # w)
        => Leader(focused', heir') = Leader(focused, heir)]_vars

\* A failed apply never counts as applied.
NoFalseApplied ==
    (synced /\ inFlight = {}) => badge = IF wanted = NoCount THEN 0 ELSE wanted

\* A write or window event after a failed apply leaves a retry due.
EventRetriesFailure == poked => (synced \/ due)

====
