---- MODULE AttentionGroup ----
(*
 * Ferryx formal model of one session's attention group over time: the daemon's judgment and the
 * UI's fusion of that judgment with local terminal evidence.
 *
 * Mirrors:
 *   - crates/ferryx-hub/src/supervisor/panel_contract.rs
 *       attention_group           -> GroupOf
 *       effective_attention_group -> EffectiveOf
 *   - ui/src/lib/attentionGroup.ts
 *       attentionBySessionIdOf + withAttention + groupOf -> ShownOf
 *   - ui/src/lib/activity.ts
 *       summarizeActivities (stale paired sessions)     -> SumWorking / SumWaiting
 *
 * Abstractions (the trace producers map real values onto them):
 *   - Timestamps: `compl` is "none" (no completedAtMs), "unseen" (completedAtMs with no
 *     lastSeenAtMs or after it) or "seen". `lease` is whether the snapshot's lease is live at the
 *     moment the UI judges it; a paired session has no lease on this machine, so it is always live.
 *   - Episodes: a new completion or a new prompt opens a new, unread episode (the daemon's read
 *     store, src-tauri/src/remote/agent_control_service.rs `read_for`).
 *   - Snapshots reach the UI in order (one feed). A snapshot can lag behind the daemon and behind
 *     local evidence, which updates at once: that lag is the "older snapshot arriving late".
 *   - Local evidence carries no completedAtMs/lastSeenAtMs, no failure and no outcome `error`.
 *     Failure display is not modelled.
 *
 * Decision: an open demand under supervisor ownership has the group `seen` (the hub handles it)
 * and the effective group `needsYou` (demands wake). SupervisorOwnedNeverNeedsYou constrains
 * the group, DemandWakes the effective group; the supervisor taking a session over is an allowed
 * way out of needsYou besides read, answer and a new episode.
 *)
EXTENDS Naturals

CONSTANT MaxEpisode

VARIABLES
    truth,  \* the daemon's current facts for the session
    snap,   \* the snapshot the UI currently holds
    local,  \* the pane's local activity entry
    env,    \* host kind, paired-host reachability, whether a local pane exists
    ghost   \* uiReadEp: the newest episode the UI received a read snapshot for

vars == <<truth, snap, local, env, ghost>>

Groups == {"needsYou", "unread", "working", "seen"}
Demands == {"none", "question"}
Activities == {"working", "stopped"}
Ownerships == {"owner", "supervisor"}
Episodes == 1..MaxEpisode
Compls == {"none", "unseen", "seen"}

----------------------------------------------------------------------------
\* Pure judgments, shared with AttentionGroupTrace through INSTANCE.

\* attention_group(axes)
GroupOf(ax) ==
    IF ax.ownership = "supervisor"
    THEN IF ax.activity = "working" THEN "working" ELSE "seen"
    ELSE IF ax.demand # "none"
    THEN IF ax.read = "unread" THEN "needsYou" ELSE "seen"
    ELSE IF ax.activity = "working" THEN "working"
    ELSE IF ax.completion = "reported" /\ ax.read = "unread" THEN "unread"
    ELSE "seen"

\* effective_attention_group(axes, settled_for_episode, snoozed_active)
EffectiveOf(ax, settled, snoozed) ==
    IF ax.demand # "none" THEN "needsYou"
    ELSE IF GroupOf(ax) = "unread" /\ (settled \/ snoozed) THEN "seen"
    ELSE GroupOf(ax)

\* Local screen/title evidence of live work the owner has not looked at.
LiveLocal(l) ==
    /\ l.present
    /\ l.source = "screen"
    /\ l.state \in {"working", "waiting"}
    /\ l.seen # "yes"

\* The snapshot's read is for the same episode the local entry names.
EpisodeMatchedRead(s, l) ==
    /\ s.present
    /\ s.read
    /\ s.ep # 0
    /\ l.present
    /\ s.ep = l.ep

\* groupOf(withAttention(local, attentionBySessionIdOf(snapshot))) at one instant.
ShownOf(s, l) ==
    LET srcState == IF l.present THEN l.state ELSE "none"
        srcSeen == l.present /\ l.seen = "yes"
        hasLocal == l.present /\ (l.source = "screen" \/ l.seen # "undef")
        matched == EpisodeMatchedRead(s, l)
        daemonAck == s.present /\ ~hasLocal /\ srcState # "working" /\ s.read
        fallback ==
            CASE srcState = "working" -> "working"
              [] srcState = "waiting" -> IF srcSeen THEN "seen" ELSE "needsYou"
              [] srcState = "done" -> IF srcSeen THEN "seen" ELSE "unread"
              [] OTHER -> "seen"
    IN  IF s.present /\ s.group \in {"needsYou", "unread"} THEN s.group
        ELSE IF s.present /\ s.group = "working" /\ s.lease THEN "working"
        ELSE IF s.present
        THEN IF s.group = "seen" /\ LiveLocal(l) /\ ~matched
             THEN IF srcState = "working" THEN "working" ELSE "needsYou"
             ELSE IF s.group = "seen" /\ (daemonAck \/ matched) THEN "seen"
             ELSE IF s.compl # "none"
             THEN IF s.compl = "unseen" THEN "unread" ELSE "seen"
             ELSE IF s.group = "seen" THEN "seen"
             ELSE fallback
        ELSE fallback

\* summarizeActivities over the one session: a stale paired session's live group counts nowhere.
SumOf(shown, stale, group) ==
    IF shown = group /\ ~(stale /\ shown \in {"working", "needsYou"}) THEN 1 ELSE 0

----------------------------------------------------------------------------

Axes(t) ==
    [demand |-> t.demand, activity |-> t.activity, completion |-> t.completion,
     read |-> t.read, ownership |-> t.ownership]

Group == GroupOf(Axes(truth))
Effective == EffectiveOf(Axes(truth), truth.settled, truth.snoozed)

SnapOf(t) ==
    [present |-> TRUE, group |-> GroupOf(Axes(t)), read |-> t.read = "read", ep |-> t.ep,
     compl |-> t.compl, lease |-> IF env.host = "paired" THEN TRUE ELSE t.lease]

NoSnap == [present |-> FALSE, group |-> "seen", read |-> FALSE, ep |-> 0, compl |-> "none", lease |-> FALSE]
NoLocal == [present |-> FALSE, source |-> "agent", state |-> "done", seen |-> "undef", ep |-> 0]

Shown == ShownOf(snap, local)
StaleAttention == env.stale /\ snap.present
SumWorking == SumOf(Shown, StaleAttention, "working")
SumWaiting == SumOf(Shown, StaleAttention, "needsYou")

TypeOK ==
    /\ truth \in [demand: Demands, activity: Activities, completion: {"reported", "none"},
                  read: {"read", "unread"}, ownership: Ownerships, ep: Episodes, compl: Compls,
                  lease: BOOLEAN, settled: BOOLEAN, snoozed: BOOLEAN]
    /\ snap \in [present: BOOLEAN, group: Groups, read: BOOLEAN, ep: 0..MaxEpisode, compl: Compls,
                 lease: BOOLEAN]
    /\ local \in [present: BOOLEAN, source: {"agent", "screen"}, state: {"working", "waiting", "done"},
                  seen: {"undef", "no", "yes"}, ep: 0..MaxEpisode]
    /\ env \in [host: {"local", "paired"}, stale: BOOLEAN, pane: BOOLEAN]
    /\ ghost \in [uiReadEp: 0..MaxEpisode]

Init ==
    /\ truth = [demand |-> "none", activity |-> "stopped", completion |-> "none", read |-> "read",
                ownership |-> "owner", ep |-> 1, compl |-> "none", lease |-> FALSE,
                settled |-> FALSE, snoozed |-> FALSE]
    /\ snap = NoSnap
    /\ local = NoLocal
    /\ env \in [host: {"local", "paired"}, stale: {FALSE}, pane: BOOLEAN]
    /\ ghost = [uiReadEp |-> 0]

\* The pane's activity entry follows the agent at once; its producer may or may not know the episode.
SetLocal(state, seens, ep) ==
    IF env.pane
    THEN \E src \in {"agent", "screen"}, sn \in seens, le \in {0, ep} :
            local' = [present |-> TRUE, source |-> src, state |-> state, seen |-> sn, ep |-> le]
    ELSE UNCHANGED local

\* An agent report: a turn runs (or a running turn renews its lease).
AgentWorks ==
    /\ truth.demand = "none"
    /\ ~(truth.activity = "working" /\ truth.lease)
    /\ truth' = [truth EXCEPT !.activity = "working", !.completion = "none", !.lease = TRUE]
    /\ SetLocal("working", {"undef", "no"}, truth.ep)
    /\ UNCHANGED <<snap, env, ghost>>

\* An agent report: the turn stopped without reporting a completion.
AgentIdles ==
    /\ truth.activity = "working"
    /\ truth' = [truth EXCEPT !.activity = "stopped", !.lease = FALSE]
    /\ UNCHANGED <<snap, local, env, ghost>>

\* A new episode: the turn completed.
AgentCompletes ==
    /\ truth.ep < MaxEpisode
    /\ truth.demand = "none"
    /\ LET nt == [truth EXCEPT !.ep = @ + 1, !.activity = "stopped", !.completion = "reported",
                               !.read = "unread", !.compl = "unseen", !.lease = FALSE,
                               !.settled = FALSE, !.snoozed = FALSE]
       IN /\ truth' = nt
          /\ SetLocal("done", {"undef", "no", "yes"}, nt.ep)
    /\ UNCHANGED <<snap, env, ghost>>

\* A new episode: the agent asks the owner.
AgentAsks ==
    /\ truth.ep < MaxEpisode
    /\ truth.demand = "none"
    /\ LET nt == [truth EXCEPT !.ep = @ + 1, !.demand = "question", !.activity = "stopped",
                               !.read = "unread", !.lease = FALSE, !.settled = FALSE,
                               !.snoozed = FALSE]
       IN /\ truth' = nt
          /\ SetLocal("waiting", {"undef", "no"}, nt.ep)
    /\ UNCHANGED <<snap, env, ghost>>

\* The owner reads the episode (tab activation and the daemon's read store).
UserReads ==
    /\ truth.read = "unread"
    /\ truth' = [truth EXCEPT !.read = "read", !.compl = IF @ = "unseen" THEN "seen" ELSE @]
    /\ local' = IF local.present THEN [local EXCEPT !.seen = "yes"] ELSE local
    /\ UNCHANGED <<snap, env, ghost>>

\* The owner answers the demand; the agent resumes.
UserAnswers ==
    /\ truth.demand # "none"
    /\ truth' = [truth EXCEPT !.demand = "none", !.activity = "working", !.completion = "none",
                              !.lease = TRUE]
    /\ SetLocal("working", {"undef", "no"}, truth.ep)
    /\ UNCHANGED <<snap, env, ghost>>

Settle ==
    /\ ~truth.settled
    /\ truth' = [truth EXCEPT !.settled = TRUE]
    /\ UNCHANGED <<snap, local, env, ghost>>

ToggleSnooze ==
    /\ truth' = [truth EXCEPT !.snoozed = ~@]
    /\ UNCHANGED <<snap, local, env, ghost>>

SupervisorTakes ==
    /\ truth.ownership = "owner"
    /\ truth' = [truth EXCEPT !.ownership = "supervisor"]
    /\ UNCHANGED <<snap, local, env, ghost>>

SupervisorReleases ==
    /\ truth.ownership = "supervisor"
    /\ truth' = [truth EXCEPT !.ownership = "owner"]
    /\ UNCHANGED <<snap, local, env, ghost>>

\* Time passes the daemon's lease; every snapshot carries a lease no later than the daemon's.
LeaseExpires ==
    /\ env.host = "local"
    /\ truth.lease
    /\ truth' = [truth EXCEPT !.lease = FALSE]
    /\ snap' = [snap EXCEPT !.lease = FALSE]
    /\ UNCHANGED <<local, env, ghost>>

\* Time passes an older snapshot's lease while the daemon has renewed its own.
SnapLeaseExpires ==
    /\ env.host = "local"
    /\ snap.present
    /\ snap.lease
    /\ snap' = [snap EXCEPT !.lease = FALSE]
    /\ UNCHANGED <<truth, local, env, ghost>>

Deliver(s) ==
    /\ snap' = s
    /\ ghost' = [uiReadEp |-> IF s.read THEN s.ep ELSE ghost.uiReadEp]

\* The daemon's current judgment reaches the UI.
Publish ==
    /\ ~env.stale
    /\ SnapOf(truth) # snap
    /\ Deliver(SnapOf(truth))
    /\ UNCHANGED <<truth, local, env>>

HostLoss ==
    /\ env.host = "paired"
    /\ ~env.stale
    /\ env' = [env EXCEPT !.stale = TRUE]
    /\ UNCHANGED <<truth, snap, local, ghost>>

HostReconnect ==
    /\ env.stale
    /\ env' = [env EXCEPT !.stale = FALSE]
    /\ Deliver(SnapOf(truth))
    /\ UNCHANGED <<truth, local>>

Next ==
    \/ AgentWorks
    \/ AgentIdles
    \/ AgentCompletes
    \/ AgentAsks
    \/ UserReads
    \/ UserAnswers
    \/ Settle
    \/ ToggleSnooze
    \/ SupervisorTakes
    \/ SupervisorReleases
    \/ LeaseExpires
    \/ SnapLeaseExpires
    \/ Publish
    \/ HostLoss
    \/ HostReconnect

Spec == Init /\ [][Next]_vars /\ WF_vars(Publish) /\ WF_vars(HostReconnect)

----------------------------------------------------------------------------
\* Safety

\* Once the UI holds a read for the current episode, it never shows it unread again.
NoResurrectedSeen == ghost.uiReadEp = truth.ep => Shown # "unread"

\* A stale paired session never counts as working or needsYou in the summary.
StaleNeverLive == StaleAttention => SumWorking = 0 /\ SumWaiting = 0

\* An expired working lease alone never draws working; only local working evidence can.
ExpiredLeaseNotWorking ==
    (snap.present /\ snap.group = "working" /\ ~snap.lease /\ Shown = "working")
        => (local.present /\ local.state = "working")

\* A seen snapshot of an older episode never hides live local working or waiting.
LocalWorkBeatsOldSeen ==
    (snap.present /\ snap.group = "seen" /\ LiveLocal(local) /\ ~EpisodeMatchedRead(snap, local))
        => Shown \in {"working", "needsYou"}

SupervisorOwnedNeverNeedsYou == truth.ownership = "supervisor" => Group \in {"working", "seen"}

\* A demand is needsYou in the effective group whatever the triage.
DemandWakes == truth.demand # "none" => Effective = "needsYou"

\* needsYou is left only by a read, an answer, a new episode or the supervisor taking over.
NeedsYouLeavesOnlyByResolution ==
    [][(Group = "needsYou" /\ GroupOf(Axes(truth')) # "needsYou")
        => \/ truth'.read = "read"
           \/ truth'.demand = "none"
           \/ truth'.ep # truth.ep
           \/ truth'.ownership = "supervisor"]_vars

\* Once the shown episode is read, answered or superseded, the UI eventually stops drawing it
\* as needsYou.
NeedsYouEventuallyLeaves ==
    \A e \in Episodes :
        (snap.present /\ snap.group = "needsYou" /\ snap.ep = e
            /\ (truth.ep # e \/ truth.read = "read" \/ truth.demand = "none"))
        ~> (snap.group # "needsYou" \/ snap.ep # e)

====
