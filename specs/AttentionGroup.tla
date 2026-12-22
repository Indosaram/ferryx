---- MODULE AttentionGroup ----
(*
 * One session's attention group over time: the daemon's judgment, the panel feed that carries
 * it, and the desktop's fusion of it with local terminal evidence.
 *
 * Mirrors:
 *   crates/ferryx-hub/src/supervisor/panel_contract.rs
 *     attention_group -> GroupOf, effective_attention_group -> EffectiveOf
 *   src-tauri/src/agent_control/events.rs AgentEventBus::attention_record
 *     a frame's content and its observedAt stamp are read under one lock -> Publish
 *   ui/src/lib/sessionStatusStore.ts
 *     apply (a frame older than the held one is dropped, an equal one taken) -> Deliver
 *     derive (expired lease demotes working/needsYou; an optimistic ack shows seen), the only
 *     judgment of a row: no later reader judges it again -> DeriveOf
 *   src-tauri/src/paired_host/fleet_watcher.rs set_stale / set_fresh
 *     the held row is announced again with the same stamp -> HostLoss, HostReconnect
 *   ui/src/state/workspaceStore.ts attentionBySessionIdFor, ui/src/lib/attentionGroup.ts
 *     withAttention + groupOf -> ShownOf
 *   ui/src/lib/activity.ts summarizeActivities -> SumOf
 *
 * Abstractions:
 *   - A pane keeps the start of its last attention episode through later work, as
 *     workspaceStore keeps `episodeAtMs`: `sinceEp` is set on entering waiting or done only.
 *   - Time is an episode counter. `lastSeenEp` is the episode current when the daemon last
 *     recorded a read; a local attention entry's `sinceEp` the episode current when it began
 *     (`episodeAtMs`). A read covers the entry when lastSeenEp >= sinceEp.
 *   - `compl` abstracts completedAtMs against lastSeenAtMs: none, unseen or seen.
 *   - A paired host has its own clock. Its frames carry `lastSeenEp` as if that clock ran far
 *     ahead, so comparing it with the pane's `sinceEp` would be wrong.
 *   - `unreadDone` records, for properties only, that the frame was read off a finished turn
 *     nobody had looked at.
 *   - `lease` is none (null: never expires), live or expired at the moment the UI judges it.
 *     A paired session's lease never counts here, so it is always none.
 *   - The store also drops frames of an acknowledged episode once its optimistic ack is gone;
 *     those frames derive seen anyway, so the filter is not modelled.
 *   - Failure display and local completion timestamps are not modelled.
 *)
EXTENDS Naturals, FiniteSets

CONSTANTS MaxEpisode, MaxStamp

VARIABLES
    truth,     \* the daemon's current facts
    clock,     \* the newest observedAt the daemon handed out
    inflight,  \* frames published and not yet delivered, in any order
    snap,      \* the frame the UI holds
    local,     \* the pane's local activity entry
    acked,     \* episodes acknowledged on this device (sessionStatusStore dismissed acks)
    env,       \* host kind, reachability, pane
    ghost      \* uiReadEp: newest episode whose read the UI received

vars == <<truth, clock, inflight, snap, local, acked, env, ghost>>

Groups == {"needsYou", "unread", "working", "seen"}
Episodes == 1..MaxEpisode
Compls == {"none", "unseen", "seen"}
Leases == {"none", "live", "expired"}

----------------------------------------------------------------------------
\* Pure judgments, reused by AttentionGroupTrace through INSTANCE.

GroupOf(ax) ==
    IF ax.ownership = "supervisor"
    THEN IF ax.activity = "working" THEN "working" ELSE "seen"
    ELSE IF ax.demand # "none"
    THEN IF ax.read = "unread" THEN "needsYou" ELSE "seen"
    ELSE IF ax.activity = "working" THEN "working"
    ELSE IF ax.completion = "reported" /\ ax.read = "unread" THEN "unread"
    ELSE "seen"

EffectiveOf(ax, settled, snoozed) ==
    IF ax.demand # "none" THEN "needsYou"
    ELSE IF GroupOf(ax) = "unread" /\ (settled \/ snoozed) THEN "seen"
    ELSE GroupOf(ax)

\* sessionStatusStore derive: the group, read flag and completion the store hands on.
DeriveOf(s, isAcked) ==
    LET eff == IF s.lease = "expired" /\ s.group \in {"working", "needsYou"} THEN "seen" ELSE s.group
        ack == isAcked /\ eff # "working"
        g == IF ack THEN "seen" ELSE eff
    IN  IF g = s.group /\ ~(ack /\ s.compl = "unseen") THEN s
        ELSE [s EXCEPT !.group = g,
                       !.read = IF ack \/ g = "seen" THEN TRUE ELSE @,
                       !.compl = IF ack /\ @ = "unseen" THEN "seen" ELSE @]

LiveLocal(l) ==
    /\ l.present
    /\ l.source = "screen"
    /\ l.state \in {"working", "waiting"}
    /\ l.seen # "yes"

\* attentionGroup.ts episodeMatchedRead.
MatchedRead(s, l, covers) ==
    /\ s.present
    /\ s.read
    /\ l.present
    /\ \/ (s.ep # 0 /\ s.ep = l.ep)
       \/ (l.ep = 0 /\ l.state = "waiting" /\ covers)

\* groupOf(withAttention(local, derived frame)) at one instant.
ShownOf(s, l, covers) ==
    LET srcState == IF l.present THEN l.state ELSE "none"
        srcSeen == l.present /\ l.seen = "yes"
        hasLocal == l.present /\ (l.source = "screen" \/ l.seen # "undef")
        matched == MatchedRead(s, l, covers)
        daemonAck == s.present /\ ~hasLocal /\ srcState # "working" /\ (s.group = "seen" \/ s.read)
        leaseLive == s.lease # "expired"
        fallback ==
            CASE srcState = "working" -> "working"
              [] srcState = "waiting" -> IF srcSeen THEN "seen" ELSE "needsYou"
              [] srcState = "done" -> IF srcSeen THEN "seen" ELSE "unread"
              [] OTHER -> "seen"
    IN  IF s.present /\ s.group \in {"needsYou", "unread"} THEN s.group
        ELSE IF s.present /\ s.group = "working" /\ leaseLive THEN "working"
        ELSE IF s.present /\ s.group = "seen" /\ LiveLocal(l) /\ ~matched
             THEN IF srcState = "working" THEN "working" ELSE "needsYou"
        ELSE IF s.present /\ s.ownership = "supervisor" /\ ~LiveLocal(l) THEN "seen"
        ELSE IF s.present
        THEN IF s.group = "seen" /\ (srcSeen \/ daemonAck \/ matched \/ (~hasLocal /\ s.read))
             THEN "seen"
             ELSE IF s.compl # "none"
             THEN IF s.compl = "unseen" THEN "unread" ELSE "seen"
             ELSE IF s.group = "seen" THEN "seen"
             ELSE fallback
        ELSE fallback

SumOf(shown, stale, group) ==
    IF shown = group /\ ~(stale /\ shown \in {"working", "needsYou"}) THEN 1 ELSE 0

----------------------------------------------------------------------------

Axes(t) ==
    [demand |-> t.demand, activity |-> t.activity, completion |-> t.completion,
     read |-> t.read, ownership |-> t.ownership]

Group == GroupOf(Axes(truth))
Effective == EffectiveOf(Axes(truth), FALSE, FALSE)

FrameOf(t, stamp) ==
    [present |-> TRUE, stamp |-> stamp, group |-> GroupOf(Axes(t)), read |-> t.read = "read",
     ep |-> t.ep, compl |-> t.compl,
     lastSeenEp |-> IF env.host = "paired" /\ t.lastSeenEp > 0 THEN MaxEpisode ELSE t.lastSeenEp,
     lease |-> IF env.host = "paired" THEN "none" ELSE t.lease,
     ownership |-> t.ownership, stale |-> FALSE,
     unreadDone |-> /\ t.ownership = "owner" /\ t.demand = "none" /\ t.activity = "stopped"
                    /\ t.completion = "reported" /\ t.read = "unread"]

NoFrame == [present |-> FALSE, stamp |-> 0, group |-> "seen", read |-> FALSE, ep |-> 0,
            compl |-> "none", lastSeenEp |-> 0, lease |-> "none", ownership |-> "owner",
            stale |-> FALSE, unreadDone |-> FALSE]
NoLocal == [present |-> FALSE, source |-> "agent", state |-> "done", seen |-> "undef", ep |-> 0,
            sinceEp |-> 0]

Derived == IF snap.present THEN DeriveOf(snap, snap.ep \in acked) ELSE snap
\* attentionGroup.ts readPostdatesEpisode: never across two clocks.
Covers == env.host = "local" /\ Derived.lastSeenEp >= local.sinceEp /\ local.sinceEp > 0
Shown == ShownOf(Derived, local, Covers)
StaleAttention == snap.present /\ snap.stale
SumWorking == SumOf(Shown, StaleAttention, "working")
SumWaiting == SumOf(Shown, StaleAttention, "needsYou")

TypeOK ==
    /\ truth.ep \in Episodes
    /\ truth.lease \in Leases
    /\ truth.compl \in Compls
    /\ clock \in 0..MaxStamp
    /\ \A f \in inflight : f.stamp \in 1..MaxStamp
    /\ snap.group \in Groups
    /\ acked \subseteq Episodes
    /\ ghost.uiReadEp \in 0..MaxEpisode

Init ==
    /\ truth = [demand |-> "none", activity |-> "stopped", completion |-> "none", read |-> "read",
                ownership |-> "owner", ep |-> 1, compl |-> "none", lastSeenEp |-> 0,
                lease |-> "none"]
    /\ clock = 0
    /\ inflight = {}
    /\ snap = NoFrame
    /\ local = NoLocal
    /\ acked = {}
    /\ env \in [host: {"local", "paired"}, stale: {FALSE}, pane: BOOLEAN]
    /\ ghost = [uiReadEp |-> 0]

\* The pane follows the agent at once; a new attention state starts a local episode.
\* ("screen", "undef") and ("screen", "no") behave identically in every operator.
SetLocal(state, seens) ==
    IF env.pane
    THEN \E pair \in ({"screen"} \X {"no"}) \cup ({"agent"} \X seens) :
            local' = [present |-> TRUE, source |-> pair[1], state |-> state, seen |-> pair[2], ep |-> 0,
                      sinceEp |-> IF state \in {"waiting", "done"} /\ ~(local.present /\ local.state = state)
                                  THEN truth'.ep
                                  ELSE IF local.present THEN local.sinceEp ELSE 0]
    ELSE UNCHANGED local

LiveLease == IF env.host = "paired" THEN "none" ELSE "live"

\* A turn runs or renews its lease; a reported completion stays until the next episode.
AgentWorks ==
    /\ truth.demand = "none"
    /\ ~(truth.activity = "working" /\ (truth.lease = "live" \/ env.host = "paired"))
    /\ truth' = [truth EXCEPT !.activity = "working", !.lease = LiveLease]
    /\ SetLocal("working", {"undef", "no"})
    /\ UNCHANGED <<clock, inflight, snap, acked, env, ghost>>

AgentIdles ==
    /\ truth.activity = "working"
    /\ truth' = [truth EXCEPT !.activity = "stopped", !.lease = "none"]
    /\ UNCHANGED <<clock, inflight, snap, local, acked, env, ghost>>

AgentCompletes ==
    /\ truth.ep < MaxEpisode
    /\ truth.demand = "none"
    /\ truth' = [truth EXCEPT !.ep = @ + 1, !.activity = "stopped", !.completion = "reported",
                              !.read = "unread", !.compl = "unseen", !.lease = "none"]
    /\ SetLocal("done", {"undef", "no"})
    /\ ghost' = [uiReadEp |-> 0]
    /\ UNCHANGED <<clock, inflight, snap, acked, env>>

AgentAsks ==
    /\ truth.ep < MaxEpisode
    /\ truth.demand = "none"
    /\ truth' = [truth EXCEPT !.ep = @ + 1, !.demand = "question", !.activity = "stopped",
                              !.read = "unread", !.lease = LiveLease]
    /\ SetLocal("waiting", {"undef", "no"})
    /\ ghost' = [uiReadEp |-> 0]
    /\ UNCHANGED <<clock, inflight, snap, acked, env>>

ReadTruth(t) == [t EXCEPT !.read = "read", !.lastSeenEp = t.ep,
                          !.compl = IF @ = "unseen" THEN "seen" ELSE @]

\* The owner opens the tab on this device: the pane is seen, the store acks the episode the UI
\* shows, and the daemon records the read only when that is still its current episode.
UserReadsHere ==
    /\ snap.present
    /\ acked' = acked \cup {snap.ep}
    /\ local' = IF local.present THEN [local EXCEPT !.seen = "yes"] ELSE local
    /\ truth' = IF snap.ep = truth.ep THEN ReadTruth(truth) ELSE truth
    /\ UNCHANGED <<clock, inflight, snap, env, ghost>>

\* The owner reads the episode on another device.
UserReadsElsewhere ==
    /\ truth.read = "unread"
    /\ truth' = ReadTruth(truth)
    /\ UNCHANGED <<clock, inflight, snap, local, acked, env, ghost>>

UserAnswers ==
    /\ truth.demand # "none"
    /\ truth' = [truth EXCEPT !.demand = "none", !.activity = "working", !.lease = LiveLease]
    /\ SetLocal("working", {"undef", "no"})
    /\ UNCHANGED <<clock, inflight, snap, acked, env, ghost>>

Ownership ==
    /\ truth' = [truth EXCEPT !.ownership = IF @ = "owner" THEN "supervisor" ELSE "owner"]
    /\ UNCHANGED <<clock, inflight, snap, local, acked, env, ghost>>

\* Time passes a lease the daemon holds; the frames already out carry their own deadline.
LeaseExpires ==
    /\ env.host = "local"
    /\ truth.lease = "live"
    /\ truth' = [truth EXCEPT !.lease = "expired"]
    /\ UNCHANGED <<clock, inflight, snap, local, acked, env, ghost>>

\* Time passes the held frame's lease.
FrameLeaseExpires ==
    /\ snap.lease = "live"
    /\ snap' = [snap EXCEPT !.lease = "expired"]
    /\ UNCHANGED <<truth, clock, inflight, local, acked, env, ghost>>

\* A reader takes the content and its stamp in one step (attention_record).
Publish ==
    /\ ~env.stale
    /\ clock < MaxStamp
    /\ Cardinality(inflight) < 2
    /\ clock' = clock + 1
    /\ inflight' = inflight \cup {FrameOf(truth, clock + 1)}
    /\ UNCHANGED <<truth, snap, local, acked, env, ghost>>

\* sessionStatusStore apply and applyPanelEvent: only a strictly older frame is dropped.
Accepts(f) == f.stamp >= snap.stamp

\* Any published frame may arrive, late ones included. It carries the watcher's current stale flag.
Deliver ==
    \E f \in inflight :
        /\ inflight' = inflight \ {f}
        /\ IF Accepts(f)
           THEN /\ snap' = [f EXCEPT !.stale = env.stale]
                /\ ghost' = [uiReadEp |-> IF f.read THEN f.ep ELSE ghost.uiReadEp]
           ELSE UNCHANGED <<snap, ghost>>
        /\ UNCHANGED <<truth, clock, local, acked, env>>

\* The watcher announces the row it holds again, under the same stamp, with its new stale flag.
Announce(stale) ==
    LET f == [snap EXCEPT !.stale = stale]
    IN  snap' = IF snap.present /\ Accepts(f) THEN f ELSE snap

HostLoss ==
    /\ env.host = "paired"
    /\ ~env.stale
    /\ env' = [env EXCEPT !.stale = TRUE]
    /\ Announce(TRUE)
    /\ UNCHANGED <<truth, clock, inflight, local, acked, ghost>>

HostReconnect ==
    /\ env.stale
    /\ env' = [env EXCEPT !.stale = FALSE]
    /\ Announce(FALSE)
    /\ UNCHANGED <<truth, clock, inflight, local, acked, ghost>>

Next ==
    \/ AgentWorks \/ AgentIdles \/ AgentCompletes \/ AgentAsks
    \/ UserReadsHere \/ UserReadsElsewhere \/ UserAnswers \/ Ownership
    \/ LeaseExpires \/ FrameLeaseExpires
    \/ Publish \/ Deliver \/ HostLoss \/ HostReconnect

\* The feed is fair while it is up; a lost host may never come back.
Spec == Init /\ [][Next]_vars /\ WF_vars(Publish) /\ WF_vars(Deliver)

----------------------------------------------------------------------------
\* Safety

\* Plan form: once the current episode is read, it is never shown unread until a new episode,
\* for a read made here (the ack covers the delay) or one the UI has received.
NoResurrectedSeen ==
    (truth.read = "read" /\ (truth.ep \in acked \/ ghost.uiReadEp = truth.ep)) => Shown # "unread"

StaleNeverLive == (env.stale /\ snap.present) => SumWorking = 0 /\ SumWaiting = 0

StaleFollowsHost == snap.present => snap.stale = env.stale

\* A read made on another device clears the pane's local question, on this machine's sessions.
RemoteReadClearsLocalQuestion ==
    (/\ snap.present /\ Derived.group = "seen" /\ Derived.read /\ env.host = "local"
     /\ LiveLocal(local) /\ local.state = "waiting"
     /\ Derived.lastSeenEp >= local.sinceEp /\ local.sinceEp > 0)
        => Shown = "seen"

\* A read older than the pane's question, or timed by another clock, never hides it.
OldReadKeepsNewQuestion ==
    (/\ snap.present /\ Derived.group = "seen" /\ LiveLocal(local) /\ local.state = "waiting"
     /\ (env.host = "paired" \/ local.sinceEp > Derived.lastSeenEp))
        => Shown = "needsYou"

\* A finished turn nobody looked at is drawn unread until it is looked at here.
UnseenCompletionShowsUnread ==
    (snap.present /\ snap.unreadDone /\ snap.ep \notin acked) => Shown = "unread"

SupervisorSnapshotNeverPings ==
    (snap.present /\ snap.ownership = "supervisor" /\ ~LiveLocal(local))
        => Shown \in {"working", "seen"}

\* An unread demand of the owner's session needs them, whatever finished before it.
UnreadDemandNeedsYou ==
    (truth.demand # "none" /\ truth.read = "unread" /\ truth.ownership = "owner")
        => Group = "needsYou"

\* Opening a pane whose frame is of an older episode records no read of the current one.
OldReadNeverMarksCurrent ==
    [][(UserReadsHere /\ snap.ep # truth.ep) => truth'.read = truth.read]_vars

\* A lease that runs out ends a claim, not a completion: a pane that shows evidence of its own and
\* has not looked keeps the unseen completion unread.
ExpiredLeaseKeepsUnseenCompletion ==
    (/\ snap.present /\ snap.lease = "expired" /\ snap.group \in {"working", "needsYou"}
     /\ snap.compl = "unseen" /\ snap.ownership = "owner" /\ snap.ep \notin acked
     /\ local.present /\ (local.source = "screen" \/ local.seen # "undef") /\ local.seen # "yes"
     /\ ~LiveLocal(local) /\ ~MatchedRead(Derived, local, Covers))
        => Shown = "unread"

\* A pane with no evidence of its own follows a read the row records, even over an old completion.
NoEvidenceFollowsRead ==
    (/\ snap.present /\ Derived.group = "seen" /\ Derived.read
     /\ ~(local.present /\ (local.source = "screen" \/ local.seen # "undef")))
        => Shown = "seen"

\* An expired lease alone never draws working; only fresh local working evidence can.
ExpiredLeaseNotWorking ==
    (snap.present /\ snap.lease = "expired" /\ Shown = "working")
        => (local.present /\ local.state = "working")

\* Fresh local working is drawn working over any frame that asks nothing of the owner (a stale
\* failure included), and a seen older frame never hides live local waiting.
LocalWorkBeatsOldSeen ==
    /\ (LiveLocal(local) /\ local.state = "working" /\ Derived.group \notin {"needsYou", "unread"})
        => Shown = "working"
    /\ (snap.present /\ Derived.group = "seen" /\ LiveLocal(local)
        /\ ~MatchedRead(Derived, local, Covers)) => Shown \in {"working", "needsYou"}

SupervisorOwnedNeverNeedsYou == truth.ownership = "supervisor" => Group \in {"working", "seen"}

DemandWakes ==
    \A settled, snoozed \in BOOLEAN :
        truth.demand # "none" => EffectiveOf(Axes(truth), settled, snoozed) = "needsYou"

\* Triage hides only an unread completion, and only while settled or snoozed.
TriageHidesOnlyUnread ==
    \A settled, snoozed \in BOOLEAN :
        truth.demand = "none" =>
            EffectiveOf(Axes(truth), settled, snoozed) =
                IF Group = "unread" /\ (settled \/ snoozed) THEN "seen" ELSE Group

\* A running turn of an owner's session is working whatever its last completion.
RunningTurnIsWorking ==
    (truth.activity = "working" /\ truth.ownership # "supervisor" /\ truth.demand = "none")
        => Group = "working"

\* The store never replaces its frame with an older one.
NoStaleFrameAccepted == [][snap'.stamp >= snap.stamp]_vars

NeedsYouLeavesOnlyByResolution ==
    [][(Group = "needsYou" /\ GroupOf(Axes(truth')) # "needsYou")
        => \/ truth'.read = "read"
           \/ truth'.demand = "none"
           \/ truth'.ep # truth.ep
           \/ truth'.ownership = "supervisor"]_vars

\* Liveness on what the owner sees: a needsYou session whose question was read, answered or
\* superseded stops being drawn needsYou, unless its host is unreachable or its stamps ran out.
Resolved == truth.read = "read" \/ truth.demand = "none"
NeedsYouEventuallyLeaves ==
    \A e \in Episodes :
        (Shown = "needsYou" /\ truth.ep = e /\ Resolved)
            ~> (Shown # "needsYou" \/ truth.ep # e \/ env.stale \/ clock = MaxStamp)

====
