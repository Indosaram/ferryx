---- MODULE NotificationDelivery ----
(*
 * Ferryx formal model for agent/bell notification delivery.
 *
 * Mirrors, per pane:
 *   - ui/src/lib/notificationCoordinator.ts (NotificationCoordinator)
 *       handleAgentStateChange: group edges (`group`/`previousGroup`), the DONE_SETTLE_MS settle
 *       timer, bell/agent suppression (1500 ms), leaving attention withdraws the banner;
 *       handleTerminalBell: bell throttle (1000 ms) and suppression after a completion;
 *       deliverDesktopNotification / withdrawForTarget: the per-pane chain and
 *       localSeqByTarget.sent (a recall overtaken by a newer dispatch is dropped);
 *   - ui/src/lib/notificationLeader.ts shouldNotifyForSession (which window notifies);
 *   - src-tauri/src/notification/service.rs NotificationOrderFence + dispatch_sequenced /
 *     withdraw_sequenced: next_seq stamped when the IPC intent is created, last_submitted_seq /
 *     last_withdrawn_seq watermarks, the delivery critical section, and the Linux
 *     `submit_fenced` registration window (slot registered, `superseded()` re-checked, shown),
 *     with every blocking-thread completion order.
 *
 * Abstractions (documented, not hidden):
 *   - Time is abstracted to saturating ages advanced by fair tick actions:
 *       bellAge  0: < 1000 ms since the last accepted bell, 1: < 1500 ms, 2: >= 1500 ms or never
 *       complAge 0: < 1500 ms since the last completion edge, 1: < 2000 ms, 2: >= 2000 ms or never
 *     The settle timer fires only once complAge = 2 (DONE_SETTLE_MS = 2000 > 1500).
 *     NotificationDeliveryTrace.tla checks the exact millisecond arithmetic against the code.
 *   - Every group frame carries the daemon's group; `seen` and `working` behave identically in
 *     the coordinator and are both "idle" here. The state word follows the group
 *     (unread -> done, needsYou -> waiting).
 *   - Notification permission is granted; the permission-retry branch (cancelledUpTo) is out of
 *     scope, as are mail notifications.
 *   - Session ownership is static (Owner); a window claim arriving late is the race the
 *     notificationLeader.ts doc already names and is not modelled.
 *   - Settings are enabled; a disabled setting only removes behaviours.
 *
 * DeliveryLock = TRUE is the shipped fence. DeliveryLock = FALSE is the fence before the lock:
 * the backend withdrawal then runs after the watermark lock is released, and TLC finds a stale
 * recall closing a newer banner (WithdrawNeverClosesNewer).
 *)
EXTENDS Naturals, FiniteSets, Sequences

CONSTANTS
    Panes,         \* pane targets (workspaceId, sessionId)
    Windows,       \* Ferryx windows
    Primary,       \* the primary window label
    Owner,         \* [Panes -> Windows \cup {"none"}]: the window whose store holds the pane
    MaxSeq,        \* bound on fence sequence numbers
    DeliveryLock   \* the fence serialises each decision with its backend effect

NoWin == "none"
Groups == {"idle", "needsYou", "unread"}
Attention == {"needsYou", "unread"}
Max(a, b) == IF a >= b THEN a ELSE b

\* Default ownership used by the cfg: p1 lives in the secondary window, p2 in no window's claim.
DefaultOwner == [p \in Panes |-> IF p = "p1" THEN "w2" ELSE NoWin]

ASSUME Primary \in Windows
ASSUME MaxSeq \in Nat
ASSUME DeliveryLock \in BOOLEAN
ASSUME \A p \in Panes : Owner[p] \in Windows \cup {NoWin}

\* notificationLeader.ts shouldNotifyForSession for window w:
\*   ownsSession || (isPrimary && !claimedByOtherWindow)
Gate(w, p) == Owner[p] = w \/ (w = Primary /\ Owner[p] \in {w, NoWin})

\* The one window whose coordinator may notify for pane p.
Leader(p) == CHOOSE w \in Windows : Gate(w, p)

NoEdge == [owed |-> "none", s |-> 0, n |-> 0, cov |-> FALSE]

VARIABLES
    focusedWin,     \* Windows \cup {NoWin}: the OS-focused Ferryx window
    grp,            \* [Panes -> Groups]: coordinator lastGroup
    bellAge,        \* [Panes -> 0..2]
    complAge,       \* [Panes -> 0..2]
    timer,          \* [Panes -> BOOLEAN]: settle timer armed
    sent,           \* [Panes -> Nat]: localSeqByTarget.sent
    chain,          \* [Panes -> Seq(item)]: per-pane chain; s = 0 is a recall not yet issued
    nextSeq,        \* NotificationOrderFence.next_seq
    ops,            \* in-flight blocking-thread operations
    lastSub,        \* [Panes -> Nat]: last_submitted_seq
    lastWd,         \* [Panes -> Nat]: last_withdrawn_seq
    visible,        \* [Panes -> SUBSET Nat]: banners on screen, by sequence
    slots,          \* [Panes -> SUBSET [s, c]]: Linux waiter slots registered, not yet shown
    lock,           \* 0, or the sequence of the dispatch holding the delivery lock
    edge,           \* [Panes -> record]: obligation of the latest attention edge (history)
    dupFlag,        \* a bell notified inside an agent completion's suppression window
    focusFlag,      \* a notification was raised while the leader window was focused
    sameGroupFlag,  \* a repeat of the same group raised a notification
    suppressedFlag, \* a notificationSuppressed frame raised a notification
    badClose        \* a withdrawal closed a banner or slot newer than itself

vars == <<focusedWin, grp, bellAge, complAge, timer, sent, chain, nextSeq, ops, lastSub,
          lastWd, visible, slots, lock, edge, dupFlag, focusFlag, sameGroupFlag,
          suppressedFlag, badClose>>

Focused(p) == focusedWin = Leader(p)

\* Sequences an environment action may still cause: recalls queued but not issued, armed timers.
PendingAlloc ==
    Cardinality(UNION {{<<p, i>> : i \in {j \in 1..Len(chain[p]) :
                                            chain[p][j].k = "W" /\ chain[p][j].s = 0}} :
                       p \in Panes})
    + Cardinality({p \in Panes : timer[p]})

Budget == nextSeq + PendingAlloc <= MaxSeq

TypeOK ==
    /\ focusedWin \in Windows \cup {NoWin}
    /\ grp \in [Panes -> Groups]
    /\ bellAge \in [Panes -> 0..2]
    /\ complAge \in [Panes -> 0..2]
    /\ timer \in [Panes -> BOOLEAN]
    /\ sent \in [Panes -> Nat]
    /\ nextSeq \in 1..(MaxSeq + 1)
    /\ lastSub \in [Panes -> 0..MaxSeq]
    /\ lastWd \in [Panes -> 0..MaxSeq]
    /\ \A p \in Panes : visible[p] \subseteq 1..MaxSeq
    /\ lock \in 0..MaxSeq
    /\ \A o \in ops : o.k \in {"D", "W"} /\ o.p \in Panes /\ o.s \in 1..MaxSeq

Init ==
    /\ focusedWin = NoWin
    /\ grp = [p \in Panes |-> "idle"]
    /\ bellAge = [p \in Panes |-> 2]
    /\ complAge = [p \in Panes |-> 2]
    /\ timer = [p \in Panes |-> FALSE]
    /\ sent = [p \in Panes |-> 0]
    /\ chain = [p \in Panes |-> <<>>]
    /\ nextSeq = 1
    /\ ops = {}
    /\ lastSub = [p \in Panes |-> 0]
    /\ lastWd = [p \in Panes |-> 0]
    /\ visible = [p \in Panes |-> {}]
    /\ slots = [p \in Panes |-> {}]
    /\ lock = 0
    /\ edge = [p \in Panes |-> NoEdge]
    /\ dupFlag = FALSE
    /\ focusFlag = FALSE
    /\ sameGroupFlag = FALSE
    /\ suppressedFlag = FALSE
    /\ badClose = FALSE

\* deliverDesktopNotification: the sound plays and cmd_notification_dispatch is invoked in the
\* caller's turn, which stamps the fence sequence; the chain keeps a step waiting on it.
IssueDispatch(p) ==
    /\ sent' = [sent EXCEPT ![p] = @ + 1]
    /\ nextSeq' = nextSeq + 1
    /\ ops' = ops \cup {[k |-> "D", p |-> p, s |-> nextSeq, ph |-> "issued"]}
    /\ chain' = [chain EXCEPT ![p] = Append(@, [k |-> "D", n |-> sent[p] + 1, s |-> nextSeq])]

\* withdrawForTarget: the recall is queued behind every older step for the pane.
EnqueueWithdraw(p) ==
    /\ chain' = [chain EXCEPT ![p] = Append(@, [k |-> "W", n |-> sent[p], s |-> 0])]
    /\ UNCHANGED <<sent, nextSeq, ops>>

ExemptIfOwed(e) == IF e.owed = "owed" THEN NoEdge ELSE e

----------------------------------------------------------------------------
\* Environment

\* handleAgentStateChange with a daemon group frame.
Frame(p, g, sup) ==
    LET prev == grp[p]
        left == prev \in Attention /\ g \notin Attention
        isEdge == g \in Attention /\ prev # g
        fires == isEdge /\ ~sup
        bellSup == bellAge[p] < 2
        gate == fires /\ ~Focused(p) /\ ~bellSup
        immediate == gate /\ g = "needsYou"
        arm == gate /\ g = "unread"
    IN
    /\ Budget
    /\ grp' = [grp EXCEPT ![p] = g]
    /\ timer' = [timer EXCEPT ![p] = IF g # "unread" THEN FALSE
                                     ELSE IF fires THEN arm ELSE @]
    /\ complAge' = IF fires THEN [complAge EXCEPT ![p] = 0] ELSE complAge
    /\ IF left THEN EnqueueWithdraw(p)
       ELSE IF immediate THEN IssueDispatch(p)
       ELSE UNCHANGED <<sent, chain, nextSeq, ops>>
    /\ edge' = [edge EXCEPT ![p] =
           IF fires
           THEN IF gate
                THEN [owed |-> "owed",
                      s |-> IF immediate THEN nextSeq ELSE 0,
                      n |-> IF immediate THEN 1 ELSE 0,
                      cov |-> FALSE]
                ELSE NoEdge
           \* Leaving attention, or any non-unread frame cancelling the settle timer, retires
           \* the pending banner (the settle-window exception of NoMissedEdge).
           ELSE IF left \/ (g # "unread" /\ timer[p]) THEN ExemptIfOwed(@)
           ELSE @]
    /\ dupFlag' = dupFlag \/ (bellSup /\ (immediate \/ arm))
    /\ sameGroupFlag' = sameGroupFlag \/ (prev = g /\ (immediate \/ arm))
    /\ suppressedFlag' = suppressedFlag \/ (sup /\ (immediate \/ arm))
    /\ focusFlag' = focusFlag \/ ((immediate \/ arm) /\ Focused(p))
    /\ UNCHANGED <<focusedWin, bellAge, lastSub, lastWd, visible, slots, lock,
                   badClose>>

\* handleTerminalBell. A throttled or suppressed bell changes nothing, so it is a stutter.
Bell(p) ==
    LET accept == bellAge[p] > 0 /\ ~timer[p] /\ complAge[p] > 0
        notify == accept /\ ~Focused(p)
    IN
    /\ Budget
    /\ accept
    /\ bellAge' = [bellAge EXCEPT ![p] = 0]
    /\ IF notify THEN IssueDispatch(p) ELSE UNCHANGED <<sent, chain, nextSeq, ops>>
    /\ dupFlag' = dupFlag \/ (notify /\ (timer[p] \/ complAge[p] = 0))
    /\ focusFlag' = focusFlag \/ (notify /\ Focused(p))
    /\ UNCHANGED <<focusedWin, grp, complAge, timer, lastSub, lastWd, visible, slots, lock,
                   edge, sameGroupFlag, suppressedFlag, badClose>>

\* The user acknowledges the pane in its focused window: withdrawForSession.
Ack(p) ==
    /\ Focused(p)
    /\ Budget
    /\ timer' = [timer EXCEPT ![p] = FALSE]
    /\ EnqueueWithdraw(p)
    /\ edge' = [edge EXCEPT ![p] = ExemptIfOwed(@)]
    /\ UNCHANGED <<focusedWin, grp, bellAge, complAge, lastSub, lastWd, visible, slots, lock,
                   dupFlag, focusFlag, sameGroupFlag, suppressedFlag, badClose>>

Focus(w) ==
    /\ w # focusedWin
    /\ focusedWin' = w
    /\ UNCHANGED <<grp, bellAge, complAge, timer, sent, chain, nextSeq, ops, lastSub, lastWd,
                   visible, slots, lock, edge, dupFlag, focusFlag, sameGroupFlag,
                   suppressedFlag, badClose>>

----------------------------------------------------------------------------
\* Coordinator internals

\* The settle timer fires; notify() re-checks focus.
Fire(p) ==
    /\ timer[p]
    /\ complAge[p] = 2
    /\ timer' = [timer EXCEPT ![p] = FALSE]
    /\ IF ~Focused(p)
       THEN /\ IssueDispatch(p)
            /\ edge' = [edge EXCEPT ![p] = [@ EXCEPT !.s = nextSeq, !.n = @ + 1]]
       ELSE /\ UNCHANGED <<sent, chain, nextSeq, ops>>
            /\ edge' = [edge EXCEPT ![p] = ExemptIfOwed(@)]
    /\ UNCHANGED <<focusedWin, grp, bellAge, complAge, lastSub, lastWd, visible, slots, lock,
                   dupFlag, focusFlag, sameGroupFlag, suppressedFlag, badClose>>

BellTick(p) ==
    /\ bellAge[p] < 2
    /\ bellAge' = [bellAge EXCEPT ![p] = @ + 1]
    /\ UNCHANGED <<focusedWin, grp, complAge, timer, sent, chain, nextSeq, ops, lastSub, lastWd,
                   visible, slots, lock, edge, dupFlag, focusFlag, sameGroupFlag,
                   suppressedFlag, badClose>>

ComplTick(p) ==
    /\ complAge[p] < 2
    /\ complAge' = [complAge EXCEPT ![p] = IF timer[p] THEN @ + 1 ELSE 2]
    /\ UNCHANGED <<focusedWin, grp, bellAge, timer, sent, chain, nextSeq, ops, lastSub, lastWd,
                   visible, slots, lock, edge, dupFlag, focusFlag, sameGroupFlag,
                   suppressedFlag, badClose>>

OpDone(s) == ~\E o \in ops : o.s = s

\* enqueueForTarget: the head step runs once everything before it settled. A recall reaching the
\* head after a newer dispatch was counted is dropped: that dispatch is the recall.
ChainStep(p) ==
    /\ chain[p] # <<>>
    /\ LET h == Head(chain[p]) IN
       IF h.s = 0
       THEN IF sent[p] > h.n
            THEN /\ chain' = [chain EXCEPT ![p] = Tail(@)]
                 /\ UNCHANGED <<nextSeq, ops>>
            ELSE /\ chain' = [chain EXCEPT ![p][1].s = nextSeq]
                 /\ nextSeq' = nextSeq + 1
                 /\ ops' = ops \cup {[k |-> "W", p |-> p, s |-> nextSeq, ph |-> "issued"]}
       ELSE /\ OpDone(h.s)
            /\ chain' = [chain EXCEPT ![p] = Tail(@)]
            /\ UNCHANGED <<nextSeq, ops>>
    /\ UNCHANGED <<focusedWin, grp, bellAge, complAge, timer, sent, lastSub, lastWd, visible,
                   slots, lock, edge, dupFlag, focusFlag, sameGroupFlag, suppressedFlag,
                   badClose>>

----------------------------------------------------------------------------
\* Rust NotificationOrderFence on blocking threads, any completion order

LockFree == ~DeliveryLock \/ lock = 0

\* dispatch_sequenced: watermark check, then the claim of last_submitted_seq.
Claim(o) ==
    /\ o.k = "D"
    /\ o.ph = "issued"
    /\ LockFree
    /\ IF o.s <= Max(lastSub[o.p], lastWd[o.p])
       THEN /\ ops' = ops \ {o}
            /\ UNCHANGED <<lastSub, lock>>
       ELSE /\ lastSub' = [lastSub EXCEPT ![o.p] = o.s]
            /\ ops' = (ops \ {o}) \cup {[o EXCEPT !.ph = "claimed"]}
            /\ lock' = IF DeliveryLock THEN o.s ELSE lock
    /\ UNCHANGED <<focusedWin, grp, bellAge, complAge, timer, sent, chain, nextSeq, lastWd,
                   visible, slots, edge, dupFlag, focusFlag, sameGroupFlag, suppressedFlag,
                   badClose>>

\* submit_fenced (Linux): the waiter slot is registered before the banner is shown.
Register(o) ==
    /\ o.ph = "claimed"
    /\ slots' = [slots EXCEPT ![o.p] = @ \cup {[s |-> o.s, c |-> FALSE]}]
    /\ ops' = (ops \ {o}) \cup {[o EXCEPT !.ph = "registered"]}
    /\ UNCHANGED <<focusedWin, grp, bellAge, complAge, timer, sent, chain, nextSeq, lastSub,
                   lastWd, visible, lock, edge, dupFlag, focusFlag, sameGroupFlag,
                   suppressedFlag, badClose>>

\* superseded() re-check, show(), and the cancel check after show().
Show(o) ==
    /\ o.ph = "registered"
    /\ LET cancelled == [s |-> o.s, c |-> TRUE] \in slots[o.p]
           superseded == lastWd[o.p] >= o.s
           shown == ~cancelled /\ ~superseded
       IN
       /\ slots' = [slots EXCEPT ![o.p] = {x \in @ : x.s # o.s}]
       /\ ops' = ops \ {o}
       /\ lock' = IF DeliveryLock THEN 0 ELSE lock
       /\ visible' = IF shown THEN [visible EXCEPT ![o.p] = @ \cup {o.s}] ELSE visible
       /\ edge' = IF shown /\ edge[o.p].owed = "owed" /\ edge[o.p].s # 0 /\ o.s >= edge[o.p].s
                  THEN [edge EXCEPT ![o.p] = IF ~timer[o.p] THEN NoEdge ELSE [@ EXCEPT !.owed = "shown", !.s = 0]]
                  ELSE edge
    /\ UNCHANGED <<focusedWin, grp, bellAge, complAge, timer, sent, chain, nextSeq, lastSub,
                   lastWd, dupFlag, focusFlag, sameGroupFlag, suppressedFlag, badClose>>

\* backend.withdraw: closes the pane's banners and cancels its registered slots.
CloseBanners(p, s) ==
    /\ badClose' = badClose \/ (\E b \in visible[p] : b > s) \/ (\E x \in slots[p] : x.s > s)
    /\ visible' = [visible EXCEPT ![p] = {}]
    /\ slots' = [slots EXCEPT ![p] = {[s |-> x.s, c |-> TRUE] : x \in @}]

\* withdraw_sequenced: a recall older than an accepted dispatch is dropped.
Settle(o) ==
    /\ o.k = "W"
    /\ o.ph = "issued"
    /\ LockFree
    /\ IF lastSub[o.p] > o.s
       THEN /\ ops' = ops \ {o}
            /\ UNCHANGED <<lastWd, visible, slots, badClose>>
       ELSE /\ lastWd' = [lastWd EXCEPT ![o.p] = Max(@, o.s)]
            /\ IF DeliveryLock
               THEN /\ ops' = ops \ {o}
                    /\ CloseBanners(o.p, o.s)
               ELSE /\ ops' = (ops \ {o}) \cup {[o EXCEPT !.ph = "settled"]}
                    /\ UNCHANGED <<visible, slots, badClose>>
    /\ UNCHANGED <<focusedWin, grp, bellAge, complAge, timer, sent, chain, nextSeq, lastSub,
                   lock, edge, dupFlag, focusFlag, sameGroupFlag, suppressedFlag>>

\* Without the delivery lock the backend call runs after the watermark lock is released.
Close(o) ==
    /\ o.ph = "settled"
    /\ ops' = ops \ {o}
    /\ CloseBanners(o.p, o.s)
    /\ UNCHANGED <<focusedWin, grp, bellAge, complAge, timer, sent, chain, nextSeq, lastSub,
                   lastWd, lock, edge, dupFlag, focusFlag, sameGroupFlag, suppressedFlag>>

RustStep == \E o \in ops : Claim(o) \/ Register(o) \/ Show(o) \/ Settle(o) \/ Close(o)

----------------------------------------------------------------------------

Env ==
    \/ \E p \in Panes, g \in Groups, sup \in BOOLEAN : Frame(p, g, sup)
    \/ \E p \in Panes : Bell(p) \/ Ack(p)
    \/ \E w \in Windows \cup {NoWin} : Focus(w)

System ==
    \/ \E p \in Panes : Fire(p) \/ BellTick(p) \/ ComplTick(p) \/ ChainStep(p)
    \/ RustStep

Next == Env \/ System

\* Real-system guarantees: each pane's timer and async dispatch chain advance independently
\* without starvation by another pane, and queued blocking-thread operations drain.
Fairness ==
    /\ \A p \in Panes : WF_vars(ComplTick(p) \/ Fire(p) \/ ChainStep(p))
    /\ WF_vars(\E o \in ops : Claim(o) \/ Register(o) \/ Show(o) \/ Settle(o) \/ Close(o))

Spec == Init /\ [][Next]_vars /\ Fairness

----------------------------------------------------------------------------
\* Safety

\* After a withdrawal settles, no banner for an older (or equal) sequence is visible.
NoBannerAfterWithdraw == \A p \in Panes : \A s \in visible[p] : s > lastWd[p]

\* A recall never closes the banner of a dispatch newer than itself.
WithdrawNeverClosesNewer == ~badClose

\* One edge: at most one agent banner and sound; a bell up to 1500 ms before the agent's edge
\* is the same completion, so that edge stays silent; a bell inside the completion's window too.
NoDuplicatePerEdge ==
    /\ ~dupFlag
    /\ \A p \in Panes : edge[p].n <= 1 /\ (edge[p].cov => edge[p].n = 0)

\* With several windows open, exactly one window's coordinator passes the ownership gate.
SingleNotifier == \A p \in Panes : Cardinality({w \in Windows : Gate(w, p)}) = 1

NoBannerWhileFocused == ~focusFlag

NoNotifyOnSameGroup == ~sameGroupFlag

SuppressedRestoreSilent == ~suppressedFlag

\* Liveness: an edge into needsYou/unread while unfocused, enabled and leader eventually shows a
\* banner, unless it was suppressed (bell, focus at fire time), retired by leaving attention,
\* an acknowledgement, or a frame cancelling the settle timer.
NoMissedEdge == \A p \in Panes : (edge[p].owed = "owed") ~> (edge[p].owed # "owed")

====
