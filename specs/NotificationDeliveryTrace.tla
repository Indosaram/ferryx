---- MODULE NotificationDeliveryTrace ----
(*
 * Trace validation for NotificationDelivery against NDJSON traces from two producers:
 *
 *   - ui/src/lib/notificationCoordinator.trace.test.ts drives two real NotificationCoordinator
 *     instances (windows w1 = primary and w2) with fake timers and the real
 *     shouldNotifyForSession gate. Input events (advance, focus, frame, bell, ack, resolve) are
 *     recorded before they are applied; effect events (sound, dispatch, withdraw) are recorded
 *     by the fake bindings the coordinator calls.
 *   - src-tauri/src/notification/service.rs trace_export_notification_fence drives the real
 *     NotificationOrderFence and NotificationService with blocking-thread completion orders it
 *     chooses (alloc, dispatch_claim, dispatch_done, withdraw_done).
 *
 * Every effect must be one the specification expects at that point, every expected effect must
 * appear before the next input, and the trace must end with nothing outstanding; otherwise no
 * step is enabled and TLC reports a deadlock. Times are exact milliseconds here.
 *)
EXTENDS Naturals, Integers, Sequences, FiniteSets, Json, IOUtils, TLC

Trace == ndJsonDeserialize(IOEnv.TRACE_PATH)

Windows == {"w1", "w2"}
Primary == "w1"
Panes == {"p1", "p2"}
Owner == [p \in Panes |-> IF p = "p1" THEN "w2" ELSE "none"]
Attention == {"needsYou", "unread"}

BellThrottleMs == 1000
BellAgentSuppressionMs == 1500
DoneSettleMs == 2000

Max(a, b) == IF a >= b THEN a ELSE b

\* notificationLeader.ts shouldNotifyForSession.
Gate(w, p) == Owner[p] = w \/ (w = Primary /\ Owner[p] \in {w, "none"})

VARIABLES
    pc,
    now,       \* Date.now() of the fake clock
    focused,   \* [Windows -> BOOLEAN]: isWindowFocused of each coordinator
    cs,        \* [Windows -> [Panes -> coordinator state for that pane]]
    rNext,     \* NotificationOrderFence.next_seq
    rOps,      \* allocated fence operations not completed yet
    lastSub,   \* [Panes -> Nat]
    lastWd,    \* [Panes -> Nat]
    visible,   \* [Panes -> SUBSET Nat]: banners on the fake OS, by sequence
    viol       \* violations the recorded effects showed, one flag per named invariant

vars == <<pc, now, focused, cs, rNext, rOps, lastSub, lastWd, visible, viol>>

Fresh == [grp |-> "none", lastBell |-> -1, lastCompl |-> -1, timerAt |-> -1, sent |-> 0,
          chain |-> <<>>, pSound |-> FALSE, pDisp |-> ""]

Init ==
    /\ pc = 1
    /\ now = 0
    /\ focused = [w \in Windows |-> FALSE]
    /\ cs = [w \in Windows |-> [p \in Panes |-> Fresh]]
    /\ rNext = 1
    /\ rOps = {}
    /\ lastSub = [p \in Panes |-> 0]
    /\ lastWd = [p \in Panes |-> 0]
    /\ visible = [p \in Panes |-> {}]
    /\ viol = [dup |-> FALSE, lost |-> FALSE, stale |-> FALSE, left |-> FALSE]

\* enqueueForTarget: settled dispatches leave the head; a recall reaching the head after a newer
\* dispatch was counted is dropped. A recall left at the head is about to call the binding.
RECURSIVE Norm(_, _)
Norm(ch, sent) ==
    IF ch = <<>> THEN ch
    ELSE IF Head(ch).k = "D" /\ Head(ch).done THEN Norm(Tail(ch), sent)
    ELSE IF Head(ch).k = "W" /\ sent > Head(ch).n THEN Norm(Tail(ch), sent)
    ELSE ch

AwaitingWithdraw(c) == c.chain # <<>> /\ Head(c.chain).k = "W"

Quiet(c) == ~c.pSound /\ c.pDisp = "" /\ ~AwaitingWithdraw(c)

AllQuiet == \A w \in Windows : \A p \in Panes : ~cs[w][p].pSound /\ cs[w][p].pDisp = ""

Inputs == {"advance", "focus", "frame", "bell", "ack", "resolve"}

\* Violations an event exposes, judged on the state before it.
Viol(e) ==
    [dup |-> viol.dup \/ (e.event = "dispatch" /\
                (cs[e.window][e.pane].pSound \/ cs[e.window][e.pane].pDisp # e.source)),
     lost |-> viol.lost \/ (e.event \in Inputs /\
                \E w \in Windows : \E p \in Panes : AwaitingWithdraw(cs[w][p])),
     stale |-> viol.stale \/ (e.event = "dispatch_done" /\ e.shown /\
                (e.seq <= lastWd[e.pane] \/ \E o \in rOps : o.s = e.seq /\ ~o.claimed
                                              /\ e.seq <= Max(lastSub[e.pane], lastWd[e.pane]))),
     left |-> viol.left \/ (e.event = "withdraw_done" /\ e.applied /\ e.visible > 0)]

\* withdrawForTarget
WithdrawC(c) ==
    [c EXCEPT !.timerAt = -1,
              !.chain = Norm(Append(c.chain, [k |-> "W", n |-> c.sent, done |-> FALSE]), c.sent)]

\* handleAgentStateChange with a daemon group frame, in window w.
FrameC(c, w, p, g, sup) ==
    LET prev == c.grp
        left == prev \in Attention /\ g \notin Attention
        isEdge == g \in Attention /\ prev # g
        fires == isEdge /\ ~sup
        bellSup == c.lastBell >= 0 /\ now - c.lastBell < BellAgentSuppressionMs
        gate == fires /\ ~focused[w] /\ ~bellSup
        immediate == gate /\ g = "needsYou" /\ Gate(w, p)
        t == IF g # "unread" THEN -1
             ELSE IF fires THEN (IF gate THEN now + DoneSettleMs ELSE -1)
             ELSE c.timerAt
        ch == IF left
              THEN Norm(Append(c.chain, [k |-> "W", n |-> c.sent, done |-> FALSE]), c.sent)
              ELSE c.chain
    IN [c EXCEPT !.grp = g,
                 !.timerAt = t,
                 !.lastCompl = IF fires THEN now ELSE c.lastCompl,
                 !.chain = ch,
                 !.pSound = immediate,
                 !.pDisp = IF immediate THEN "agent" ELSE ""]

\* handleTerminalBell in window w.
BellC(c, w, p) ==
    LET throttled == c.lastBell >= 0 /\ now - c.lastBell < BellThrottleMs
        suppressed == c.timerAt >= 0
                      \/ (c.lastCompl >= 0 /\ now - c.lastCompl < BellAgentSuppressionMs)
        accept == ~throttled /\ ~suppressed
        gate == accept /\ ~focused[w] /\ Gate(w, p)
    IN [c EXCEPT !.lastBell = IF accept THEN now ELSE c.lastBell,
                 !.pSound = gate,
                 !.pDisp = IF gate THEN "bell" ELSE ""]

\* The settle timer fires while the fake clock moves to newNow; notify() re-checks focus and
\* leadership.
FireC(c, w, p, newNow) ==
    IF c.timerAt >= 0 /\ c.timerAt <= newNow
    THEN LET due == ~focused[w] /\ Gate(w, p) IN
         [c EXCEPT !.timerAt = -1, !.pSound = due, !.pDisp = IF due THEN "agent" ELSE ""]
    ELSE c

RustUnchanged == UNCHANGED <<rNext, rOps, lastSub, lastWd, visible>>

ApplyEvent(e) ==
    /\ e.step = pc
    /\ viol' = Viol(e)
    /\ pc' = pc + 1
    /\ CASE e.event = "advance" ->
            /\ AllQuiet
            /\ e.now >= now
            /\ now' = e.now
            /\ cs' = [w \in Windows |-> [p \in Panes |-> FireC(cs[w][p], w, p, e.now)]]
            /\ UNCHANGED focused
            /\ RustUnchanged
       [] e.event = "focus" ->
            /\ AllQuiet
            /\ focused' = [focused EXCEPT ![e.window] = e.focused]
            /\ UNCHANGED <<now, cs>>
            /\ RustUnchanged
       [] e.event = "frame" ->
            /\ AllQuiet
            /\ cs' = [w \in Windows |->
                        [cs[w] EXCEPT ![e.pane] =
                            FrameC(cs[w][e.pane], w, e.pane, e.group, e.suppressed)]]
            /\ UNCHANGED <<now, focused>>
            /\ RustUnchanged
       [] e.event = "bell" ->
            /\ AllQuiet
            /\ cs' = [w \in Windows |-> [cs[w] EXCEPT ![e.pane] = BellC(cs[w][e.pane], w, e.pane)]]
            /\ UNCHANGED <<now, focused>>
            /\ RustUnchanged
       [] e.event = "ack" ->
            /\ AllQuiet
            /\ cs' = [cs EXCEPT ![e.window][e.pane] = WithdrawC(@)]
            /\ UNCHANGED <<now, focused>>
            /\ RustUnchanged
       [] e.event = "resolve" ->
            /\ AllQuiet
            /\ LET c == cs[e.window][e.pane] IN
               \E i \in 1..Len(c.chain) :
                    /\ c.chain[i].k = "D"
                    /\ c.chain[i].n = e.n
                    /\ ~c.chain[i].done
                    /\ cs' = [cs EXCEPT ![e.window][e.pane] =
                                [c EXCEPT !.chain = Norm([c.chain EXCEPT ![i].done = TRUE],
                                                         c.sent)]]
            /\ UNCHANGED <<now, focused>>
            /\ RustUnchanged
       [] e.event = "sound" ->
            /\ cs[e.window][e.pane].pSound
            /\ cs' = [cs EXCEPT ![e.window][e.pane].pSound = FALSE]
            /\ UNCHANGED <<now, focused>>
            /\ RustUnchanged
       [] e.event = "dispatch" ->
            /\ LET c == cs[e.window][e.pane] IN
               /\ cs' = IF c.pSound \/ c.pDisp # e.source THEN cs ELSE [cs EXCEPT ![e.window][e.pane] =
                           [c EXCEPT !.pDisp = "",
                                     !.sent = c.sent + 1,
                                     !.chain = Norm(Append(c.chain, [k |-> "D", n |-> c.sent + 1,
                                                                     done |-> ~e.held]),
                                                    c.sent + 1)]]
            /\ UNCHANGED <<now, focused>>
            /\ RustUnchanged
       [] e.event = "withdraw" ->
            /\ LET c == cs[e.window][e.pane] IN
               /\ AwaitingWithdraw(c)
               /\ cs' = [cs EXCEPT ![e.window][e.pane] =
                           [c EXCEPT !.chain = Norm(Tail(c.chain), c.sent)]]
            /\ UNCHANGED <<now, focused>>
            /\ RustUnchanged
       [] e.event = "alloc" ->
            /\ e.seq = rNext
            /\ e.kind \in {"dispatch", "withdraw"}
            /\ rNext' = rNext + 1
            /\ rOps' = rOps \cup {[k |-> e.kind, p |-> e.pane, s |-> e.seq, claimed |-> FALSE]}
            /\ UNCHANGED <<now, focused, cs, lastSub, lastWd, visible>>
       [] e.event = "dispatch_claim" ->
            /\ \E o \in rOps :
                 /\ o.k = "dispatch" /\ o.p = e.pane /\ o.s = e.seq /\ ~o.claimed
                 /\ e.seq > Max(lastSub[e.pane], lastWd[e.pane])
                 /\ lastSub' = [lastSub EXCEPT ![e.pane] = e.seq]
                 /\ rOps' = (rOps \ {o}) \cup {[o EXCEPT !.claimed = TRUE]}
            /\ UNCHANGED <<now, focused, cs, rNext, lastWd, visible>>
       [] e.event = "dispatch_done" ->
            /\ \E o \in rOps :
                 /\ o.k = "dispatch" /\ o.p = e.pane /\ o.s = e.seq
                 /\ LET stale == ~o.claimed /\ e.seq <= Max(lastSub[e.pane], lastWd[e.pane])
                        shown == ~stale /\ lastWd[e.pane] < e.seq
                        vis == IF shown THEN visible[e.pane] \cup {e.seq} ELSE visible[e.pane]
                    IN
                    /\ lastSub' = IF stale \/ o.claimed THEN lastSub
                                  ELSE [lastSub EXCEPT ![e.pane] = e.seq]
                    /\ visible' = [visible EXCEPT ![e.pane] = vis]
                 /\ rOps' = rOps \ {o}
            /\ UNCHANGED <<now, focused, cs, rNext, lastWd>>
       [] e.event = "withdraw_done" ->
            /\ \E o \in rOps :
                 /\ o.k = "withdraw" /\ o.p = e.pane /\ o.s = e.seq
                 /\ LET applied == lastSub[e.pane] <= e.seq
                        vis == IF applied THEN {} ELSE visible[e.pane]
                    IN
                    /\ lastWd' = IF applied THEN [lastWd EXCEPT ![e.pane] = Max(@, e.seq)]
                                 ELSE lastWd
                    /\ visible' = [visible EXCEPT ![e.pane] = vis]
                 /\ rOps' = rOps \ {o}
            /\ UNCHANGED <<now, focused, cs, rNext, lastSub>>

Next ==
    IF pc <= Len(Trace) THEN
        ApplyEvent(Trace[pc])
    ELSE
        /\ AllQuiet
        /\ rOps = {}
        /\ viol' = [viol EXCEPT !.lost = @ \/ \E w \in Windows : \E p \in Panes : AwaitingWithdraw(cs[w][p])]
        /\ UNCHANGED <<pc, now, focused, cs, rNext, rOps, lastSub, lastWd, visible>>

Spec == Init /\ [][Next]_vars

\* ---- Properties of the accepted execution ----

NoBannerAfterWithdraw == ~viol.left /\ \A p \in Panes : \A s \in visible[p] : s > lastWd[p]
NoDuplicatePerEdge == ~viol.dup
RecallReachesOs == ~viol.lost
NoStaleResurrection == ~viol.stale

SingleNotifier == \A p \in Panes : Cardinality({w \in Windows : cs[w][p].pDisp # ""}) <= 1

NoBannerWhileFocused == \A w \in Windows : \A p \in Panes : cs[w][p].pDisp # "" => ~focused[w]

====
