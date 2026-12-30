//! Phone-push policy, kept pure so the hub tests exercise the real filter, mute, dedupe,
//! batch-window and surface-arbitration logic. The gateway (`src-tauri`) owns delivery and
//! persistence; it asks this module whether an alert may surface and what to send.
//!
//! Approved policy A6 supersedes the earlier decision-only plan D13: new `panel.decision`
//! escalations push through [`DecisionGate::admit`], and a session's attention edges (a turn
//! that finished unread, an error demand; [`classify_attention_edge`]) push as `Finished` and
//! `Error` alerts. Retries and recoveries never push. A `panel.session` frame whose attention
//! group is no longer `needsYou` withdraws that session's held decision push.
//!
//! Every alert episode reaches each subscription through at most one surface
//! ([`DecisionGate::claim_alert_surface`]): a foreground in-app chip or a background push, never
//! both. Loudness ([`AlertLoudness`]) is independent of severity: it only decides how hard the
//! OS interrupts, never which badge or state the alert carries.

use std::collections::{HashMap, VecDeque};
use std::time::Instant;

pub use ferryx_hub_proto::supervisor::push_policy::{
    arbitrate_alert_surface, classify_attention_edge, classify_frame, decision_deep_link,
    pane_chat_deep_link, session_deep_link, supervisor_chat_deep_link, Admission, AlertKind,
    AlertLoudness, AlertSurface, AttentionEdge, ChatReplyPush, DecisionGate, HeldAlert, PanelFrame,
    PanelPresence, PresenceFlags, RecipientPresence, ReportPush, Skip, SuppressReason,
    WindowVerdict, DECISION_BATCH_WINDOW, DESKTOP_FOCUS_STALE, PANEL_DEEP_LINK,
    PANEL_PRESENCE_STALE, SESSION_PANEL_DEEP_LINK,
};

/// Threads with an unanswered user turn remembered at once. Past the bound the memory restarts;
/// a reply whose user turn was forgotten is not pushed.
const TRACKED_CHAT_THREADS: usize = 1024;

/// Unanswered user turns remembered per thread.
const TRACKED_TURNS_PER_THREAD: usize = 16;

/// Pairs the hub's chat events (`supervisor_chat::chat_bus`) into reply pushes: one per completed
/// assistant turn whose user turn this generation saw and that came from elsewhere: a paired
/// device (`device:<id>` origin), another machine, or an outbox delivering for one. A turn sent at
/// the holder's own desktop (origin = this machine) never pushes. A reply nobody asked for in this
/// generation (a turn that was already running when it opened) and a delegated child thread's
/// reply (the supervisor asked, not a person) never push; a failed turn pushes nothing either.
/// A reply is paired with its user turn by `requestId` when both carry one, else the oldest.
///
/// Only the lease holder runs a generation, so a standby never pairs (or pushes) a reply twice.
/// A reply also stays quiet while a client shows the panel ([`Self::observe`]'s `panel_shown`),
/// the same check every other push obeys.
#[derive(Debug, Default)]
pub struct ChatReplyWatch {
    pending: HashMap<String, VecDeque<PendingTurn>>,
    /// This machine's id as the hub stamps a send made at its own desktop.
    local_origin: String,
}

#[derive(Debug)]
struct PendingTurn {
    request_id: Option<String>,
    asked_at: Instant,
    /// Sent from another device, machine or outbox: its reply may push.
    remote: bool,
}

impl ChatReplyWatch {
    pub fn new() -> Self {
        Self::default()
    }

    /// A watch on the holder `local_origin`: the machine id the hub stamps a send made at its own
    /// desktop with (`supervisor_chat::ops::installed_machine_id`).
    pub fn for_machine(local_origin: impl Into<String>) -> Self {
        Self {
            local_origin: local_origin.into(),
            ..Self::default()
        }
    }

    /// Feeds one chat event seen at `now`. Returns the push for a reply that should alert, `None`
    /// for everything else (including a reply while a client already shows the panel).
    pub fn observe(
        &mut self,
        event: &crate::chat_stream::ChatStreamEvent,
        now: Instant,
        panel_shown: bool,
    ) -> Option<ChatReplyPush> {
        if event.parent_thread_id.is_some() {
            return None;
        }
        match event.event_type.as_str() {
            "turn_user" => {
                if !self.pending.contains_key(&event.thread_id)
                    && self.pending.len() >= TRACKED_CHAT_THREADS
                {
                    self.pending.clear();
                }
                let turns = self.pending.entry(event.thread_id.clone()).or_default();
                if turns.len() >= TRACKED_TURNS_PER_THREAD {
                    turns.pop_front();
                }
                turns.push_back(PendingTurn {
                    request_id: event.request_id.clone(),
                    asked_at: now,
                    remote: event.origin_machine_id.as_deref() != Some(self.local_origin.as_str()),
                });
                None
            }
            "turn_assistant" => {
                let asked = self.take(&event.thread_id, event.request_id.as_deref())?;
                if panel_shown || !asked.remote {
                    return None;
                }
                Some(ChatReplyPush {
                    thread_id: event.thread_id.clone(),
                    title: "Supervisor replied",
                    body: "Open Ferryx to read the reply.",
                    url: supervisor_chat_deep_link(&event.thread_id),
                    turn: now.saturating_duration_since(asked.asked_at),
                })
            }
            "turn_error" | "turn_cancelled" => {
                self.take(&event.thread_id, event.request_id.as_deref());
                None
            }
            _ => None,
        }
    }

    /// The pending user turn `request_id` answers. A reply naming a `requestId` no pending turn
    /// carries pairs with nothing, so it never pushes on another turn's behalf.
    fn take(&mut self, thread_id: &str, request_id: Option<&str>) -> Option<PendingTurn> {
        let turns = self.pending.get_mut(thread_id)?;
        let index = turns
            .iter()
            .position(|turn| turn.request_id.as_deref() == request_id)?;
        let taken = turns.remove(index);
        if turns.is_empty() {
            self.pending.remove(thread_id);
        }
        taken
    }
}

/// Whether and what to push for `notice`: nothing while a client already shows the panel (the
/// report is in front of the owner), otherwise one push naming the outcome and the goal title.
pub fn report_push(
    notice: &super::goal_report::ReportNotice,
    panel_shown: bool,
) -> Option<ReportPush> {
    if panel_shown {
        return None;
    }
    let title = match notice.state {
        super::RunState::Completed => "Goal completed",
        super::RunState::Degraded => "Goal failed",
        super::RunState::AwaitingOwner => "Goal needs you",
        super::RunState::Ready
        | super::RunState::Dispatching
        | super::RunState::Running
        | super::RunState::WaitingChildren
        | super::RunState::WaitingEvent
        | super::RunState::Verifying
        | super::RunState::Paused
        | super::RunState::DeliveryUncertain
        | super::RunState::Cancelled => return None,
    };
    Some(ReportPush {
        title: title.to_owned(),
        body: notice.title.clone(),
        url: PANEL_DEEP_LINK,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::time::Duration;

    #[test]
    fn a_chat_push_opens_its_thread_with_the_id_percent_encoded() {
        assert_eq!(
            supervisor_chat_deep_link("thr-123"),
            "/?panel=chat&thread=thr-123"
        );
        assert_eq!(
            supervisor_chat_deep_link("thr a/b"),
            "/?panel=chat&thread=thr+a%2Fb"
        );
    }

    /// A hub chat event as the bus sends it (built from its wire form, so fields a later hub adds
    /// with defaults do not break the test).
    fn chat_event(
        kind: &str,
        thread_id: &str,
        parent: Option<&str>,
    ) -> crate::chat_stream::ChatStreamEvent {
        serde_json::from_value(json!({
            "eventType": kind,
            "threadId": thread_id,
            "parentThreadId": parent,
            "turnId": null,
            "role": null,
            "content": null,
            "stampId": null,
            "createdAt": "2026-12-16T00:00:00Z",
        }))
        .unwrap()
    }

    fn chat_turn(
        kind: &str,
        request_id: &str,
        origin: &str,
    ) -> crate::chat_stream::ChatStreamEvent {
        let mut event = chat_event(kind, "thr", None);
        event.request_id = Some(request_id.to_owned());
        event.origin_machine_id = Some(origin.to_owned());
        event
    }

    #[test]
    fn only_a_turn_sent_from_another_device_or_machine_pushes_its_reply() {
        let mut watch = ChatReplyWatch::for_machine("mach-holder");
        let t0 = Instant::now();
        let device = ferryx_hub_proto::supervisor_chat::device_origin("dev-1");
        let mut feed = |kind: &str, request_id: &str, origin: &str, shown: bool| {
            watch.observe(&chat_turn(kind, request_id, origin), t0, shown)
        };
        feed("turn_user", "r-desk", "mach-holder", false);
        feed("turn_user", "r-phone", &device, false);
        feed("turn_user", "r-peer", "mach-b", false);
        // The phone's reply lands first: it is paired by requestId, not with the desk's turn.
        assert!(feed("turn_assistant", "r-phone", "mach-holder", false).is_some());
        assert_eq!(
            feed("turn_assistant", "r-desk", "mach-holder", false),
            None,
            "a send at the holder's own desktop stays quiet even when it is not focused"
        );
        assert!(
            feed("turn_assistant", "r-peer", "mach-holder", false).is_some(),
            "a send from another machine or its outbox pushes"
        );
        feed("turn_user", "r-2", &device, false);
        assert_eq!(
            feed("turn_assistant", "r-2", "mach-holder", true),
            None,
            "a shown panel still suppresses a device's reply"
        );
    }

    #[test]
    fn a_chat_reply_pushes_once_with_its_thread_link_and_turn_length() {
        let mut watch = ChatReplyWatch::new();
        let t0 = Instant::now();
        assert_eq!(
            watch.observe(&chat_event("turn_user", "thr-123", None), t0, false),
            None
        );
        let push = watch
            .observe(
                &chat_event("turn_assistant", "thr-123", None),
                t0 + Duration::from_secs(75),
                false,
            )
            .expect("a reply to a seen user turn pushes");
        assert_eq!(push.url, "/?panel=chat&thread=thr-123");
        assert_eq!(push.thread_id, "thr-123");
        assert_eq!(push.turn, Duration::from_secs(75));
        assert_eq!(
            watch.observe(&chat_event("turn_assistant", "thr-123", None), t0, false),
            None,
            "the same user turn never pushes twice"
        );
    }

    #[test]
    fn a_reply_with_an_unknown_request_id_pushes_nothing_and_spends_no_turn() {
        let mut watch = ChatReplyWatch::for_machine("mach-holder");
        let t0 = Instant::now();
        let device = ferryx_hub_proto::supervisor_chat::device_origin("dev-1");
        watch.observe(&chat_turn("turn_user", "r-phone", &device), t0, false);
        assert_eq!(
            watch.observe(
                &chat_turn("turn_assistant", "r-unknown", "mach-holder"),
                t0,
                false
            ),
            None,
            "a reply is never paired with a turn it does not answer"
        );
        assert!(
            watch
                .observe(
                    &chat_turn("turn_assistant", "r-phone", "mach-holder"),
                    t0,
                    false
                )
                .is_some(),
            "the phone's turn is still pending for its own reply"
        );
    }

    #[test]
    fn a_chat_reply_without_a_seen_user_turn_does_not_push() {
        let mut watch = ChatReplyWatch::new();
        assert_eq!(
            watch.observe(
                &chat_event("turn_assistant", "thr-1", None),
                Instant::now(),
                false
            ),
            None
        );
    }

    #[test]
    fn chat_replies_stay_quiet_while_the_panel_shows_for_children_and_after_errors() {
        let mut watch = ChatReplyWatch::new();
        let t0 = Instant::now();
        watch.observe(&chat_event("turn_user", "thr-1", None), t0, false);
        assert_eq!(
            watch.observe(&chat_event("turn_assistant", "thr-1", None), t0, true),
            None,
            "a client shows the panel"
        );
        assert_eq!(
            watch.observe(&chat_event("turn_assistant", "thr-1", None), t0, false),
            None,
            "the suppressed reply spent its user turn"
        );

        watch.observe(&chat_event("turn_user", "thr-c", Some("thr-1")), t0, false);
        assert_eq!(
            watch.observe(
                &chat_event("turn_assistant", "thr-c", Some("thr-1")),
                t0,
                false
            ),
            None,
            "a delegated child thread never pushes"
        );

        watch.observe(&chat_event("turn_user", "thr-2", None), t0, false);
        watch.observe(&chat_event("turn_error", "thr-2", None), t0, false);
        assert_eq!(
            watch.observe(&chat_event("turn_assistant", "thr-2", None), t0, false),
            None,
            "a failed turn is not answered by a later stray reply"
        );
    }

    #[test]
    fn chat_reply_memory_is_bounded() {
        let mut watch = ChatReplyWatch::new();
        let t0 = Instant::now();
        for _ in 0..(TRACKED_TURNS_PER_THREAD + 4) {
            watch.observe(&chat_event("turn_user", "thr-busy", None), t0, false);
        }
        assert_eq!(watch.pending["thr-busy"].len(), TRACKED_TURNS_PER_THREAD);
        for index in 0..TRACKED_CHAT_THREADS {
            watch.observe(
                &chat_event("turn_user", &format!("thr-{index}"), None),
                t0,
                false,
            );
        }
        assert!(watch.pending.len() <= TRACKED_CHAT_THREADS);
    }

    fn frame(session_ref: &str, prompt_id: &str) -> Value {
        json!({
            "type": "panel.decision",
            "sessionRef": session_ref,
            "decision": {
                "sessionRef": session_ref,
                "prompt": {
                    "promptId": prompt_id, "kind": "approval", "question": "Run it?",
                    "command": null, "options": ["Yes", "No"], "screenRevision": null
                },
                "recommendedIndex": 1,
                "reason": "Remote database.",
                "createdAtMs": 1
            }
        })
    }

    #[test]
    fn the_batch_window_is_the_hubs_own_thirty_seconds() {
        assert_eq!(
            DECISION_BATCH_WINDOW.as_secs() as i64,
            crate::lanes::dispatch::BATCH_WINDOW_SECS
        );
        assert_eq!(DECISION_BATCH_WINDOW, Duration::from_secs(30));
    }

    #[test]
    fn only_a_decision_frame_with_a_matching_escalation_can_push() {
        assert_eq!(
            classify_frame(&frame("mac:s1", "p1")),
            PanelFrame::Decision {
                session_ref: "mac:s1".into(),
                prompt_id: "p1".into()
            }
        );
        // Recovery retries, finished sessions, rules and unknown frames never push.
        for kind in [
            "panel.action",
            "panel.session",
            "panel.rules",
            "supervisorChanged",
        ] {
            let mut other = frame("mac:s1", "p1");
            other["type"] = json!(kind);
            assert_eq!(classify_frame(&other), PanelFrame::Ignore, "{kind}");
        }
        // A card that recommends nothing (a spend offer) still reaches the phone, only to be read:
        // the push carries a link to the card, never an answer.
        let mut unrecommended = frame("mac:s1", "p1");
        unrecommended["decision"]
            .as_object_mut()
            .unwrap()
            .remove("recommendedIndex");
        assert_eq!(
            classify_frame(&unrecommended),
            PanelFrame::Decision {
                session_ref: "mac:s1".into(),
                prompt_id: "p1".into()
            }
        );
        // A card for another session than the frame names would deep-link to the wrong card.
        let mut crossed = frame("mac:s1", "p1");
        crossed["decision"]["sessionRef"] = json!("mac:s2");
        assert_eq!(classify_frame(&crossed), PanelFrame::Ignore);
        // Malformed refs and escalations are ignored, not guessed at.
        assert_eq!(classify_frame(&frame("no-colon", "p1")), PanelFrame::Ignore);
        let mut unusable = frame("mac:s1", "p1");
        unusable["decision"] = json!({"reason": "x"});
        assert_eq!(classify_frame(&unusable), PanelFrame::Ignore);
        // A withdrawn card re-arms its session.
        assert_eq!(
            classify_frame(
                &json!({"type": "panel.decision", "sessionRef": "mac:s1", "decision": null})
            ),
            PanelFrame::Resolved {
                session_ref: "mac:s1".into()
            }
        );
    }

    #[test]
    fn the_deep_link_names_the_card_and_survives_colons_and_spaces() {
        assert_eq!(
            decision_deep_link("mac:s1"),
            "/?panel=decision&session=mac%3As1"
        );
        assert_eq!(
            decision_deep_link("a b:c&d"),
            "/?panel=decision&session=a+b%3Ac%26d"
        );
        assert_eq!(PANEL_DEEP_LINK, "/?panel=decision");
    }

    fn session_frame(session_ref: &str, group: Option<&str>) -> Value {
        let mut session = json!({"sessionRef": session_ref, "state": "blocked"});
        if let Some(group) = group {
            session["attention"] = json!({
                "axes": {"demand": "question", "activity": "stopped", "completion": "none",
                         "read": "read", "ownership": "owner"},
                "group": group,
            });
        }
        json!({"type": "panel.session", "sessionRef": session_ref, "session": session})
    }

    #[test]
    fn a_session_frame_matters_only_when_it_leaves_needs_you() {
        for group in ["unread", "working", "seen"] {
            assert_eq!(
                classify_frame(&session_frame("mac:s1", Some(group))),
                PanelFrame::LeftNeedsYou {
                    session_ref: "mac:s1".into()
                },
                "{group}"
            );
        }
        assert_eq!(
            classify_frame(&session_frame("mac:s1", Some("needsYou"))),
            PanelFrame::Ignore
        );
        // An older peer sends no attention: nothing to judge, nothing withdrawn.
        assert_eq!(
            classify_frame(&session_frame("mac:s1", None)),
            PanelFrame::Ignore
        );
        assert_eq!(
            classify_frame(&session_frame("no-colon", Some("seen"))),
            PanelFrame::Ignore
        );
        let mut crossed = session_frame("mac:s1", Some("seen"));
        crossed["sessionRef"] = json!("mac:s2");
        assert_eq!(classify_frame(&crossed), PanelFrame::Ignore);
        let mut unknown = session_frame("mac:s1", Some("seen"));
        unknown["session"]["attention"]["group"] = json!("later");
        assert_eq!(classify_frame(&unknown), PanelFrame::Ignore);
    }

    #[test]
    fn a_session_leaving_needs_you_resolves_its_push() {
        let gate = DecisionGate::default();
        let t0 = Instant::now();
        assert_eq!(gate.admit("a", "p", false, false, t0), Admission::Send);
        assert!(matches!(
            gate.admit("b", "p", false, false, t0 + Duration::from_secs(1)),
            Admission::Held { .. }
        ));
        assert!(matches!(
            gate.admit("c", "p", false, false, t0 + Duration::from_secs(2)),
            Admission::Held { .. }
        ));

        // The owner acknowledged b: its held push is withdrawn, c still goes out.
        assert!(gate.left_needs_you("b"));
        assert!(!gate.left_needs_you("b"), "nothing left to withdraw");
        assert!(!gate.left_needs_you("a"), "a sent card is not held");
        assert_eq!(
            gate.flush(t0 + DECISION_BATCH_WINDOW, |_| false, false),
            vec!["c".to_string()]
        );

        // Acknowledging never re-arms the open prompt: the same card does not push again.
        assert_eq!(
            gate.admit("b", "p", false, false, t0 + DECISION_BATCH_WINDOW * 3),
            Admission::Skipped(Skip::NotNew)
        );
        // A new prompt is a new card.
        assert_eq!(
            gate.admit("b", "p2", false, false, t0 + DECISION_BATCH_WINDOW * 3),
            Admission::Send
        );
    }

    #[test]
    fn a_muted_session_never_pushes_and_is_not_marked_announced() {
        let gate = DecisionGate::default();
        let t0 = Instant::now();
        assert_eq!(
            gate.admit("mac:s1", "p1", true, false, t0),
            Admission::Skipped(Skip::Muted)
        );
        // Unmuted, the same card is still new: the mute must not have consumed it.
        assert_eq!(
            gate.admit("mac:s1", "p1", false, false, t0),
            Admission::Send
        );
        // The mute is per session.
        assert_eq!(
            gate.admit("mac:s2", "p1", true, false, t0),
            Admission::Skipped(Skip::Muted)
        );
    }

    #[test]
    fn a_repeated_card_is_not_new_until_it_resolves() {
        let gate = DecisionGate::default();
        let t0 = Instant::now();
        assert_eq!(
            gate.admit("mac:s1", "p1", false, false, t0),
            Admission::Send
        );
        let later = t0 + DECISION_BATCH_WINDOW * 2;
        assert_eq!(
            gate.admit("mac:s1", "p1", false, false, later),
            Admission::Skipped(Skip::NotNew)
        );
        assert_eq!(
            gate.admit("mac:s1", "p2", false, false, later),
            Admission::Send,
            "a new prompt is a new card"
        );
        gate.resolved("mac:s1");
        let much_later = later + DECISION_BATCH_WINDOW * 2;
        assert_eq!(
            gate.admit("mac:s1", "p2", false, false, much_later),
            Admission::Send
        );
    }

    #[test]
    fn a_shown_panel_suppresses_the_card_for_good() {
        let gate = DecisionGate::default();
        let t0 = Instant::now();
        assert_eq!(
            gate.admit("mac:s1", "p1", false, true, t0),
            Admission::Skipped(Skip::PanelShown)
        );
        // The card was seen on the panel: showing the panel does not queue it, and leaving the
        // panel later does not resurrect it as a push.
        assert_eq!(
            gate.admit("mac:s1", "p1", false, false, t0),
            Admission::Skipped(Skip::NotNew)
        );
        // A suppressed card does not open the batch window for the next one.
        assert_eq!(
            gate.admit("mac:s2", "p1", false, false, t0),
            Admission::Send
        );
    }

    #[test]
    fn the_window_sends_one_holds_the_rest_and_flushes_once() {
        let gate = DecisionGate::default();
        let t0 = Instant::now();
        assert_eq!(gate.admit("a", "p", false, false, t0), Admission::Send);
        assert_eq!(
            gate.admit("b", "p", false, false, t0 + Duration::from_secs(5)),
            Admission::Held {
                flush_in: Some(Duration::from_secs(25))
            }
        );
        assert_eq!(
            gate.admit("c", "p", false, false, t0 + Duration::from_secs(6)),
            Admission::Held { flush_in: None },
            "only the first held card owns the flush"
        );
        let flushed = gate.flush(t0 + Duration::from_secs(30), |_| false, false);
        assert_eq!(flushed, vec!["b".to_string(), "c".to_string()]);
        // The flush opened a new window.
        assert!(matches!(
            gate.window("d", t0 + Duration::from_secs(31)),
            WindowVerdict::Held { .. }
        ));
        assert_eq!(
            gate.take_held(t0 + Duration::from_secs(62)),
            vec!["d".to_string()]
        );
        // Quiet for a whole window: the next card goes straight out.
        assert_eq!(
            gate.window("e", t0 + Duration::from_secs(93)),
            WindowVerdict::Send
        );
    }

    #[test]
    fn a_session_held_twice_is_flushed_once() {
        let gate = DecisionGate::default();
        let t0 = Instant::now();
        assert_eq!(gate.window("a", t0), WindowVerdict::Send);
        assert!(matches!(
            gate.window("b", t0 + Duration::from_secs(1)),
            WindowVerdict::Held { flush_in: Some(_) }
        ));
        assert_eq!(
            gate.window("b", t0 + Duration::from_secs(2)),
            WindowVerdict::Held { flush_in: None }
        );
        assert_eq!(
            gate.take_held(t0 + DECISION_BATCH_WINDOW),
            vec!["b".to_string()]
        );
    }

    #[test]
    fn the_flush_drops_sessions_muted_meanwhile_and_everything_while_the_panel_is_shown() {
        let gate = DecisionGate::default();
        let t0 = Instant::now();
        let hold = |gate: &DecisionGate| {
            gate.window("a", t0);
            gate.window("b", t0 + Duration::from_secs(1));
            gate.window("c", t0 + Duration::from_secs(2));
        };
        hold(&gate);
        assert_eq!(
            gate.flush(t0 + DECISION_BATCH_WINDOW, |session| session == "b", false),
            vec!["c".to_string()]
        );

        let shown = DecisionGate::default();
        hold(&shown);
        assert!(shown
            .flush(t0 + DECISION_BATCH_WINDOW, |_| false, true)
            .is_empty());
        assert!(
            shown.take_held(t0 + DECISION_BATCH_WINDOW).is_empty(),
            "the held cards were consumed"
        );
    }

    #[test]
    fn any_fresh_viewer_keeps_pushes_back_and_a_stale_or_hidden_one_does_not() {
        let presence = PanelPresence::default();
        let t0 = Instant::now();
        assert!(!presence.shown(t0));
        presence.report("phone", true, t0);
        presence.report("tablet", true, t0 + Duration::from_secs(10));
        assert!(presence.shown(t0 + Duration::from_secs(11)));
        // One viewer leaving does not unsuppress while another still shows the panel.
        presence.report("phone", false, t0 + Duration::from_secs(12));
        assert!(presence.shown(t0 + Duration::from_secs(13)));
        presence.report("tablet", false, t0 + Duration::from_secs(14));
        assert!(!presence.shown(t0 + Duration::from_secs(15)));
        // A client that stops heartbeating stops counting.
        presence.report("phone", true, t0 + Duration::from_secs(20));
        assert!(presence
            .shown(t0 + Duration::from_secs(20) + PANEL_PRESENCE_STALE - Duration::from_secs(1)));
        assert!(!presence.shown(t0 + Duration::from_secs(20) + PANEL_PRESENCE_STALE));
    }

    #[test]
    fn a_settled_goal_pushes_once_per_outcome_and_never_over_a_shown_panel() {
        use crate::supervisor::goal_report::ReportNotice;
        use crate::supervisor::RunState;
        let notice = |state| ReportNotice {
            goal_id: "g".into(),
            state,
            title: "Fix cache".into(),
        };
        let done = report_push(&notice(RunState::Completed), false).unwrap();
        assert_eq!(
            (done.title.as_str(), done.body.as_str(), done.url),
            ("Goal completed", "Fix cache", PANEL_DEEP_LINK)
        );
        assert_eq!(
            report_push(&notice(RunState::Degraded), false)
                .unwrap()
                .title,
            "Goal failed"
        );
        assert_eq!(
            report_push(&notice(RunState::AwaitingOwner), false)
                .unwrap()
                .title,
            "Goal needs you"
        );
        assert_eq!(
            report_push(&notice(RunState::Running), false),
            None,
            "not a settle"
        );
        assert_eq!(
            report_push(&notice(RunState::Completed), true),
            None,
            "the panel is in front of the owner"
        );
    }

    #[test]
    fn loudness_is_decoupled_from_severity_and_maps_to_interruption_levels() {
        assert_eq!(
            AlertKind::Decision.default_loudness(),
            AlertLoudness::TimeSensitive
        );
        assert_eq!(AlertKind::Error.default_loudness(), AlertLoudness::Active);
        assert_eq!(
            AlertKind::Finished.default_loudness(),
            AlertLoudness::Passive
        );
        assert_eq!(AlertLoudness::Passive.interruption_level(), "passive");
        assert_eq!(AlertLoudness::Active.interruption_level(), "active");
        assert_eq!(
            AlertLoudness::TimeSensitive.interruption_level(),
            "time-sensitive"
        );
        // The owner's choice changes loudness only; the kind (severity) stays what it was.
        let quiet = RecipientPresence {
            loudness: Some(AlertLoudness::Passive),
            ..Default::default()
        };
        assert_eq!(
            arbitrate_alert_surface(&quiet, false, AlertKind::Error, false),
            AlertSurface::BackgroundPush {
                loudness: AlertLoudness::Passive
            }
        );
        assert_eq!(
            serde_json::to_value(AlertLoudness::TimeSensitive).unwrap(),
            json!("timeSensitive")
        );
    }

    #[test]
    fn capture_privacy_mute_and_repeats_suppress_every_surface() {
        let kinds = [AlertKind::Decision, AlertKind::Finished, AlertKind::Error];
        for foreground in [false, true] {
            for kind in kinds {
                let base = RecipientPresence {
                    foreground,
                    ..Default::default()
                };
                let captured = RecipientPresence {
                    screen_captured: true,
                    ..base
                };
                assert_eq!(
                    arbitrate_alert_surface(&captured, false, kind, false),
                    AlertSurface::Suppress {
                        reason: SuppressReason::ScreenCaptured
                    },
                    "{kind:?} foreground={foreground}"
                );
                let silenced = RecipientPresence {
                    privacy_silence: true,
                    ..base
                };
                assert_eq!(
                    arbitrate_alert_surface(&silenced, false, kind, false),
                    AlertSurface::Suppress {
                        reason: SuppressReason::PrivacySilence
                    }
                );
                let muted = RecipientPresence {
                    muted: true,
                    ..base
                };
                assert_eq!(
                    arbitrate_alert_surface(&muted, false, kind, false),
                    AlertSurface::Suppress {
                        reason: SuppressReason::Muted
                    }
                );
                assert_eq!(
                    arbitrate_alert_surface(&base, false, kind, true),
                    AlertSurface::Suppress {
                        reason: SuppressReason::AlreadyDispatched
                    }
                );
            }
        }
    }

    #[test]
    fn a_focused_desktop_suppresses_only_finished_and_a_foreground_app_gets_a_chip() {
        let away = RecipientPresence::default();
        assert_eq!(
            arbitrate_alert_surface(&away, true, AlertKind::Finished, false),
            AlertSurface::Suppress {
                reason: SuppressReason::DesktopFocused
            }
        );
        assert_eq!(
            arbitrate_alert_surface(&away, true, AlertKind::Error, false),
            AlertSurface::BackgroundPush {
                loudness: AlertLoudness::Active
            }
        );
        assert_eq!(
            arbitrate_alert_surface(&away, false, AlertKind::Finished, false),
            AlertSurface::BackgroundPush {
                loudness: AlertLoudness::Passive
            }
        );
        let shown = RecipientPresence {
            foreground: true,
            ..Default::default()
        };
        assert_eq!(
            arbitrate_alert_surface(&shown, false, AlertKind::Decision, false),
            AlertSurface::ForegroundChip
        );
    }

    #[test]
    fn one_episode_takes_one_surface_per_subscription_across_a_foreground_background_race() {
        let gate = DecisionGate::default();
        let foreground = RecipientPresence {
            foreground: true,
            ..Default::default()
        };
        let background = RecipientPresence::default();
        assert_eq!(
            gate.claim_alert_surface("ep-1", "sub-a", &foreground, false, AlertKind::Error),
            AlertSurface::ForegroundChip
        );
        // The app backgrounded right after: the same episode must not also push.
        assert_eq!(
            gate.claim_alert_surface("ep-1", "sub-a", &background, false, AlertKind::Error),
            AlertSurface::Suppress {
                reason: SuppressReason::AlreadyDispatched
            }
        );
        assert_eq!(
            gate.alert_surface("ep-1", "sub-a"),
            Some(AlertSurface::ForegroundChip)
        );
        // Another subscription and another episode are independent.
        assert_eq!(
            gate.claim_alert_surface("ep-1", "sub-b", &background, false, AlertKind::Error),
            AlertSurface::BackgroundPush {
                loudness: AlertLoudness::Active
            }
        );
        assert_eq!(
            gate.claim_alert_surface("ep-2", "sub-a", &background, false, AlertKind::Error),
            AlertSurface::BackgroundPush {
                loudness: AlertLoudness::Active
            }
        );
        // A suppression surfaces nothing, so it is not remembered as a surface.
        let captured = RecipientPresence {
            screen_captured: true,
            ..Default::default()
        };
        assert!(matches!(
            gate.claim_alert_surface("ep-3", "sub-a", &captured, false, AlertKind::Finished),
            AlertSurface::Suppress { .. }
        ));
        assert_eq!(gate.alert_surface("ep-3", "sub-a"), None);
    }

    #[test]
    fn racing_claims_for_one_episode_surface_exactly_once() {
        let gate = std::sync::Arc::new(DecisionGate::default());
        let surfaced = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let threads: Vec<_> = (0..8)
            .map(|index| {
                let gate = std::sync::Arc::clone(&gate);
                let surfaced = std::sync::Arc::clone(&surfaced);
                std::thread::spawn(move || {
                    let presence = RecipientPresence {
                        foreground: index % 2 == 0,
                        ..Default::default()
                    };
                    if !matches!(
                        gate.claim_alert_surface(
                            "ep",
                            "sub",
                            &presence,
                            false,
                            AlertKind::Finished
                        ),
                        AlertSurface::Suppress { .. }
                    ) {
                        surfaced.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(surfaced.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn finished_and_error_alerts_share_the_batch_window_per_subscription() {
        let gate = DecisionGate::default();
        let t0 = Instant::now();
        let alert = |episode: &str| HeldAlert {
            episode_id: episode.into(),
            session_ref: "mac:s1".into(),
            kind: AlertKind::Finished,
            turn_duration_ms: None,
        };
        assert_eq!(
            gate.alert_window("sub", alert("e1"), t0),
            WindowVerdict::Send
        );
        assert_eq!(
            gate.alert_window("sub", alert("e2"), t0 + Duration::from_secs(5)),
            WindowVerdict::Held {
                flush_in: Some(Duration::from_secs(25))
            }
        );
        assert_eq!(
            gate.alert_window("sub", alert("e2"), t0 + Duration::from_secs(6)),
            WindowVerdict::Held { flush_in: None }
        );
        assert_eq!(
            gate.alert_window("other", alert("e2"), t0 + Duration::from_secs(6)),
            WindowVerdict::Send
        );
        assert_eq!(
            gate.take_held_alerts("sub", t0 + DECISION_BATCH_WINDOW),
            vec![alert("e2")]
        );
        assert!(gate
            .take_held_alerts("sub", t0 + DECISION_BATCH_WINDOW)
            .is_empty());
        assert_eq!(
            gate.alert_window("sub", alert("e3"), t0 + DECISION_BATCH_WINDOW * 3),
            WindowVerdict::Send
        );
    }

    fn edge_frame(axes: Value, episode: Option<&str>, outcome: Option<&str>) -> Value {
        let mut session = json!({"sessionRef": "mac:s1", "state": "idle", "attention": {"axes": axes, "group": "unread"}});
        if let Some(episode) = episode {
            session["episodeId"] = json!(episode);
        }
        if let Some(outcome) = outcome {
            session["outcome"] = json!(outcome);
        }
        json!({"type": "panel.session", "sessionRef": "mac:s1", "session": session})
    }

    fn axes(demand: &str, completion: &str, read: &str) -> Value {
        json!({"demand": demand, "activity": "stopped", "completion": completion, "read": read, "ownership": "owner"})
    }

    #[test]
    fn attention_edges_alert_for_unread_completions_and_errors_only() {
        let mut finished = edge_frame(
            axes("none", "reported", "unread"),
            Some("done:1"),
            Some("done"),
        );
        finished["session"]["turnDurationMs"] = json!(90_000);
        assert_eq!(
            classify_attention_edge(&finished),
            Some(AttentionEdge {
                session_ref: "mac:s1".into(),
                episode_id: "done:1".into(),
                kind: AlertKind::Finished,
                turn_duration_ms: Some(90_000),
            })
        );
        let error = edge_frame(axes("error", "none", "unread"), Some("err:2"), None);
        assert_eq!(
            classify_attention_edge(&error).map(|edge| edge.kind),
            Some(AlertKind::Error)
        );
        let failed_turn = edge_frame(
            axes("none", "reported", "unread"),
            Some("done:3"),
            Some("error"),
        );
        assert_eq!(
            classify_attention_edge(&failed_turn).map(|edge| edge.kind),
            Some(AlertKind::Error)
        );
        // Read, still working, asking a question, no episode, a crossed ref: no edge.
        assert_eq!(
            classify_attention_edge(&edge_frame(
                axes("none", "reported", "read"),
                Some("e"),
                None
            )),
            None
        );
        assert_eq!(
            classify_attention_edge(&edge_frame(axes("none", "none", "unread"), Some("e"), None)),
            None
        );
        assert_eq!(
            classify_attention_edge(&edge_frame(
                axes("question", "reported", "unread"),
                Some("e"),
                None
            )),
            None
        );
        assert_eq!(
            classify_attention_edge(&edge_frame(axes("none", "reported", "unread"), None, None)),
            None
        );
        let mut crossed = finished.clone();
        crossed["sessionRef"] = json!("mac:s2");
        assert_eq!(classify_attention_edge(&crossed), None);
        assert_eq!(
            classify_attention_edge(&frame("mac:s1", "p1")),
            None,
            "a decision frame is not an edge"
        );
    }

    #[test]
    fn per_viewer_presence_and_flags_follow_their_own_lifetimes() {
        let presence = PanelPresence::default();
        let t0 = Instant::now();
        presence.report("phone", true, t0);
        assert!(presence.viewer_shown("phone", t0));
        assert!(!presence.viewer_shown("tablet", t0));
        assert!(!presence.viewer_shown("phone", t0 + PANEL_PRESENCE_STALE));

        let both = PresenceFlags {
            screen_captured: true,
            privacy_silence: true,
        };
        presence.report_flags("phone", both);
        assert_eq!(presence.flags("phone"), both);
        // A backgrounded app stops heartbeating while it keeps recording: both flags outlive
        // the presence report until the client clears them.
        assert!(!presence.viewer_shown("phone", t0 + PANEL_PRESENCE_STALE + Duration::from_secs(1)));
        assert_eq!(presence.flags("phone"), both);
        presence.report_flags(
            "phone",
            PresenceFlags {
                screen_captured: false,
                privacy_silence: true,
            },
        );
        assert_eq!(
            presence.flags("phone"),
            PresenceFlags {
                screen_captured: false,
                privacy_silence: true
            }
        );
        presence.report_flags("phone", PresenceFlags::default());
        assert_eq!(presence.flags("phone"), PresenceFlags::default());
    }

    #[test]
    fn session_links_use_the_decision_link_encoding() {
        assert_eq!(
            session_deep_link("mac:s1"),
            "/?panel=session&session=mac%3As1"
        );
        assert_eq!(SESSION_PANEL_DEEP_LINK, "/?panel=session");
    }

    #[test]
    fn a_cancelled_remote_turn_pops_pending_without_pushing() {
        let mut watch = ChatReplyWatch::for_machine("mach-holder");
        let t0 = Instant::now();
        let device = ferryx_hub_proto::supervisor_chat::device_origin("dev-1");
        assert!(watch
            .observe(&chat_turn("turn_user", "req-cancel", &device), t0, false)
            .is_none());
        assert!(watch
            .observe(
                &chat_turn("turn_cancelled", "req-cancel", "mach-holder"),
                t0,
                false
            )
            .is_none());
        // After cancellation popped the pending turn, a stray assistant event for the same
        // requestId must not trigger a push.
        assert!(watch
            .observe(
                &chat_turn("turn_assistant", "req-cancel", "mach-holder"),
                t0,
                false
            )
            .is_none());
    }
}
