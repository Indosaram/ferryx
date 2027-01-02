//! Daemon relay transport, deliberately independent of the SSH helper runtime.
//! The owner drives receive and keepalive; no task, process or PTY is spawned here.
use super::output_hub::{
    machine_output::contains_image, misses_output, notice_above, TerminalOutputHub,
};
use super::screen_mirror::ScreenMirror;
use ferryx_daemon_client::remote::machine_protocol as m;
use ferryx_foundation::scoped_contracts::Epoch;
#[cfg(test)]
use ferryx_paired_host_runtime::path_select::AttachPath;
#[cfg(feature = "local-split-qa")]
pub use ferryx_paired_host_runtime::terminal_transport::PairedRouteReceipt;
pub use ferryx_paired_host_runtime::terminal_transport::{Descriptor, Transport};
use ferryx_paired_host_runtime::{
    client::{ClientError, MachineClient},
    relay_mux::DialedVia,
    service::PairedHostService,
};
use ferryx_remote_core::{
    resume_pipe::ResumeState,
    terminal_wire::{decode_frame, Metadata, HARD_RESET},
};
use std::{collections::VecDeque, sync::Arc, time::Duration};
use tokio_tungstenite::tungstenite::Message;
#[cfg(any(test, feature = "local-split-qa"))]
use {ferryx_paired_host_runtime::secure_http::PairedStream, tokio_tungstenite::MaybeTlsStream};
type Result<T> = std::result::Result<T, ClientError>;
/// Bound on one relay->direct upgrade. Input queued in the owner mailbox while
/// it runs must still be answered well inside the 30s operation deadline.
const UPGRADE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long an untagged owner rejection may trail an outcome acknowledgement. The
/// owner answers a successful acknowledgement with nothing; an owner that predates
/// operation-tagged error frames answers a rejected one with an uncorrelated error
/// frame, so a legacy rejection code inside this window is that rejection.
const ACK_REPLY_WINDOW: Duration = Duration::from_secs(30);
/// The `op` an owner puts on the error frame answering an outcome acknowledgement.
const ACK_OP: &str = "acknowledgeAgentOutcome";
/// Ceiling on a deferred history plus the live output buffered beside it: twice the
/// largest history one session may retain. Past it the rebuild is abandoned and the pane
/// keeps the tail it already shows.
const BACKFILL_MAX_BYTES: usize = 2 * super::preferences::MAX_SESSION_HISTORY_BYTES;
/// Slice size for republishing a rebuilt history into the local hub.
const BACKFILL_PUBLISH_BYTES: usize = 64 * 1024;
/// Live output kept while nobody has asked for the older history. Past this the unrequested
/// backfill state is dropped rather than pulling up to 64 MiB of stale scrollback over the relay.
const UNREQUESTED_LIVE_MAX_BYTES: usize = 4 * 1024 * 1024;
/// How long an attached stream must survive before its loss resets the reconnect backoff.
/// Rapid consecutive drops (e.g. ownership ping-pong or immediate relay cuts) keep escalating
/// backoff instead of reconnecting and replaying every 500 ms.
const STREAM_STABLE_HOLD: Duration = Duration::from_secs(30);
pub use ferryx_terminal_types::session::HISTORY_REBUILT;
/// The codes an owner without operation-tagged error frames answers a rejected
/// acknowledgement with while its session lives. Such an owner admits its machine
/// socket only for a local PTY (`machine_pty`), so its router takes the local
/// branch: no SSH workspace is registered for the session, no paired chain or
/// legacy peer is consulted, and the only backend failure is a missing mirror. The
/// socket itself answers a stale-generation acknowledgement with
/// INVALID_CONTROL_OR_GENERATION. Left fatal on purpose: STALE_GENERATION
/// (authority revoked, the stream is fenced anyway) and "Session unavailable",
/// which such an owner sends only when the PTY vanished between its frame check
/// and the router (the session is gone, its exit or expiry is on the way).
const LEGACY_ACK_REJECTIONS: [&str; 2] = [
    "INVALID_CONTROL_OR_GENERATION",
    "Session has no program status mirror",
];
fn error(code: &str) -> ClientError {
    ClientError::local(code)
}

fn invalid_response(session_id: &str, reason: &'static str, sample: &str) -> ClientError {
    let snippet: String = sample.chars().take(160).collect();
    tracing::warn!(
        session_id,
        reason,
        sample = %snippet,
        "paired proxy received unreadable frame"
    );
    error("PAIRED_HOST_INVALID_RESPONSE")
}

/// Live identity of a paired proxy as its owner actor last observed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PairedLive {
    pub remote_pid: Option<ferryx_ssh::bridge::RemotePid>,
    /// False once the host reported the remote process exited.
    pub reader_open: bool,
    /// True while a transport and controller generation are held.
    pub connected: bool,
}

/// What the host said about a pane another device controls.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ControlConflict {
    pub holder: Option<String>,
    /// The host lets the user take the pane over.
    pub takeover: bool,
    /// When the holder's user took the pane; 0 for a holder that attached by itself, none from an
    /// older owner that does not say.
    pub taken_generation: Option<u64>,
}

impl ControlConflict {
    fn from_failure(failure: &ClientError) -> Self {
        let Some(details) = failure
            .machine_error
            .as_ref()
            .filter(|_| failure.code == "CONTROL_CONFLICT")
            .map(|error| &error.details)
        else {
            return Self::default();
        };
        Self {
            holder: details
                .get("holder")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            takeover: details.get("takeover").and_then(serde_json::Value::as_bool) == Some(true),
            taken_generation: details
                .get("takenGeneration")
                .and_then(serde_json::Value::as_u64),
        }
    }
}

pub struct Proxy {
    id: String,
    descriptor: Descriptor,
    hub: Arc<TerminalOutputHub>,
    transport: Option<Transport>,
    controller: Option<Epoch>,
    replay_pending: bool,
    exited: bool,
    /// Credential authority captured by the last explicit reattach; used only to
    /// recover from a lost direct route, never to create a session.
    recovery: Option<PairedHostService>,
    agent_sink: Option<Arc<dyn crate::remote::AgentStateSink>>,
    remote_pid: Option<ferryx_ssh::bridge::RemotePid>,
    desired_geometry: Option<(u16, u16)>,
    /// The size the owner's terminal had at the last attach, which its replay was written for.
    attached_size: (u16, u16),
    reconnect_delay: Duration,
    attached_at: Option<tokio::time::Instant>,
    rapid_drop_streak: bool,
    blocked: Option<String>,
    conflict: ControlConflict,
    /// The user asked to take the pane over: the next attach says so, once. In memory only, so
    /// no reconnect or restart ever takes a pane back by itself.
    takeover_next: bool,
    exit_code: Option<i32>,
    /// Send instants of outcome acknowledgements whose rejection may still arrive.
    pending_acks: VecDeque<tokio::time::Instant>,
    /// The full history the host is sending after an over-budget replay, if one was offered.
    backfill: Option<Backfill>,
    history_owed: HistoryOwed,
    /// The current socket replays from the start, so its first frame replaces the pane.
    restart_pending: bool,
    /// The last output this pane got before some was missed, until a replay that reaches back to it.
    missed_after: Option<u64>,
    /// Where the output this pane was first given starts, when the owner said so.
    held_from: Option<u64>,
    /// True only on the first attach right after `CreateSession` so the proxy dials
    /// `WS /api/v1/terminal/{id}` directly without a redundant `GET /api/v1/sessions/{id}`.
    fresh_spawn: bool,
}

/// Whether the host offered a history this pane still lacks. Outlives the socket of the offer: an
/// attach that continues from the cursor is not offered it again.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HistoryOwed {
    No,
    Offered,
    /// Asked for and not here yet: every attach renews the offer and asks again.
    Requested,
}

/// A host sent only the newest tail of an over-budget replay and holds the whole history back
/// until this client asks for it ([`Proxy::load_history`]), then sends it in chunks.
/// Live output keeps rendering meanwhile; once the last chunk lands the
/// pane is rebuilt from the history plus the live output that followed it.
#[derive(Default)]
struct Backfill {
    requested: bool,
    history: Vec<u8>,
    live: Vec<u8>,
    /// Over [`BACKFILL_MAX_BYTES`]: the remaining chunks are drained and dropped.
    abandoned: bool,
    /// The host resynchronized the stream past a gap, so this history no longer leads up to
    /// what the pane shows. Its chunks are drained and a fresh one stays on offer.
    superseded: bool,
}

impl Backfill {
    fn request(generation: Epoch) -> Message {
        let request = serde_json::json!({"type":"historyBackfill","generation":generation});
        Message::Text(request.to_string().into())
    }
    fn append(&mut self, to_live: bool, bytes: &[u8]) {
        if self.abandoned {
            return;
        }
        if self.history.len() + self.live.len() + bytes.len() > BACKFILL_MAX_BYTES {
            *self = Self {
                abandoned: true,
                ..Self::default()
            };
            return;
        }
        let target = if to_live {
            &mut self.live
        } else {
            &mut self.history
        };
        target.extend_from_slice(bytes);
    }
}
impl Proxy {
    pub fn new(mut descriptor: Descriptor, hub: Arc<TerminalOutputHub>) -> Result<Self> {
        let id = m::proxy_backend_id(&descriptor.host_id, &descriptor.target)
            .map_err(|_| error("INVALID_REQUEST"))?;
        // R4-N3: live-transport ownership is fenced separately from the retained
        // output entry. A retained hub (transport lost without confirmed exit) is
        // adoptable by the next proxy instead of conflicting; only a live owner conflicts.
        if !hub.claim_transport(&id) {
            return Err(error("CONTROL_CONFLICT"));
        }
        // Adopting a retained entry must keep its buffered history and live
        // subscribers: re-registering would reset the bounded buffer and drop
        // the old broadcast sender.
        if !hub.has_session(&id) {
            hub.register_session(&id);
            // The stored cursor is only meaningful next to the output it continues. A new hub (a
            // replaced daemon) holds none, so the host must send its history from the start.
            descriptor.after_sequence = None;
        }
        Ok(Self {
            id,
            descriptor,
            hub,
            transport: None,
            controller: None,
            replay_pending: false,
            exited: false,
            recovery: None,
            agent_sink: None,
            remote_pid: None,
            desired_geometry: None,
            attached_size: (0, 0),
            reconnect_delay: Duration::from_millis(500),
            attached_at: None,
            rapid_drop_streak: false,
            blocked: None,
            conflict: ControlConflict::default(),
            takeover_next: false,
            exit_code: None,
            pending_acks: VecDeque::new(),
            backfill: None,
            history_owed: HistoryOwed::No,
            restart_pending: false,
            missed_after: None,
            held_from: None,
            fresh_spawn: false,
        })
    }
    pub fn set_fresh_spawn(&mut self, fresh: bool) {
        self.fresh_spawn = fresh;
    }
    pub fn set_agent_sink(&mut self, sink: Arc<dyn crate::remote::AgentStateSink>) {
        self.agent_sink = Some(sink);
    }
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn descriptor(&self) -> &Descriptor {
        &self.descriptor
    }
    pub fn controller(&self) -> Option<Epoch> {
        self.controller
    }
    pub fn live_state(&self) -> PairedLive {
        PairedLive {
            remote_pid: self.remote_pid,
            reader_open: !self.exited,
            connected: self.transport.is_some() && self.controller.is_some(),
        }
    }
    pub fn exited(&self) -> bool {
        self.exited
    }
    pub fn mux_state(&self) -> Option<tokio::sync::watch::Receiver<ResumeState>> {
        self.transport.as_ref().and_then(Transport::mux_state)
    }
    pub fn mux_route(&self) -> Option<tokio::sync::watch::Receiver<DialedVia>> {
        self.transport.as_ref().and_then(Transport::mux_route)
    }
    pub fn set_recovery(&mut self, service: PairedHostService) {
        self.recovery = Some(service);
    }
    pub fn subscribe_authority(&self) -> Option<tokio::sync::watch::Receiver<(u64, String)>> {
        self.recovery
            .as_ref()
            .map(PairedHostService::subscribe_authority)
    }
    pub fn outcome(&self) -> (&str, Option<i32>) {
        if self.exited {
            ("affirmative_exit", self.exit_code)
        } else if self.blocked.is_some() {
            ("blocked", None)
        } else if self.controller.is_some() {
            ("proxy_attached", None)
        } else {
            ("owner_unavailable", None)
        }
    }
    pub fn blocked_reason(&self) -> Option<&str> {
        self.blocked.as_deref()
    }
    pub fn conflict(&self) -> &ControlConflict {
        &self.conflict
    }
    pub fn rearm(&mut self) {
        self.blocked = None;
        self.conflict = ControlConflict::default();
        self.reset_recovery_backoff();
    }
    /// Lets the next attach displace the device that controls the pane. Only answers a conflict
    /// whose host offered it; false leaves the proxy as it was.
    pub fn arm_takeover(&mut self) -> bool {
        if self.exited || self.blocked.is_none() || !self.conflict.takeover {
            return false;
        }
        self.rearm();
        self.takeover_next = true;
        true
    }
    pub fn retry_admission(&mut self) -> std::result::Result<(), String> {
        if self.exited {
            return Err("PAIRED_PROXY_EXITED".into());
        }
        if let Some(reason) = &self.blocked {
            return Err(reason.clone());
        }
        if self.controller.is_none() {
            self.rearm();
        }
        Ok(())
    }
    /// Lifts a block on the host's pairing once the host is paired, whatever generation that
    /// pairing has.
    pub async fn rearm_authority(&mut self, host: &str) -> bool {
        if host != self.descriptor.host_id {
            return false;
        }
        let Some(generation) = self.pairing_past_block().await else {
            return false;
        };
        self.descriptor.generation = generation;
        self.rearm();
        true
    }
    /// Like [`Self::rearm_authority`], only when the host was paired again since this proxy's
    /// generation: the announcement of that pairing may precede the failure that blocked it.
    pub async fn follow_new_pairing(&mut self) -> bool {
        match self.pairing_past_block().await {
            Some(generation) if generation != self.descriptor.generation => {
                self.descriptor.generation = generation;
                self.rearm();
                true
            }
            _ => false,
        }
    }
    /// The generation the host is paired under now, for a proxy blocked on its pairing. The host
    /// id names one machine on one relay, and every attach proves the machine, daemon epoch and
    /// session again, so a new pairing reaches the same session or is refused.
    async fn pairing_past_block(&self) -> Option<Epoch> {
        if self.exited
            || !matches!(
                self.blocked.as_deref(),
                Some(
                    "PAIRED_HOST_UNAUTHORIZED"
                        | "UNAUTHORIZED"
                        | "PERMISSION_DENIED"
                        | "STALE_GENERATION"
                        | "PAIRED_HOST_STALE_GENERATION"
                )
            )
        {
            return None;
        }
        self.recovery
            .as_ref()?
            .paired_generation(self.descriptor.host_id.clone())
            .await
            .ok()
            .flatten()
    }
    pub fn recovery_failed(&mut self, failure: &ClientError) {
        if let Some(attached_at) = self.attached_at.take() {
            if attached_at.elapsed() >= STREAM_STABLE_HOLD {
                self.reset_recovery_backoff();
            } else if self.rapid_drop_streak {
                self.backoff_recovery();
            } else {
                self.rapid_drop_streak = true;
            }
        }
        self.mark_disconnected();
        match failure.code.as_str() {
            "PAIRED_SESSION_EXITED" => self.exited = true,
            // PAIRED_HOST_INVALID_RESPONSE is intentionally retryable (not permanently blocked):
            // transient framing/tunnel glitches or unrecognized control frames must recover with
            // exponential backoff instead of bricking live remote panes until daemon restart.
            "SESSION_EXPIRED"
            | "SESSION_NOT_FOUND"
            | "STALE_EPOCH"
            | "CONTROL_CONFLICT"
            | "STALE_GENERATION"
            | "PAIRED_HOST_STALE_GENERATION"
            | "PAIRED_HOST_UNAUTHORIZED"
            | "UNAUTHORIZED"
            | "PERMISSION_DENIED"
            | "PAIRED_HOST_WRONG_MACHINE"
            | "PAIRED_HOST_MIGRATION_PENDING"
            | "UNSUPPORTED_PROTOCOL" => {
                self.blocked = Some(failure.code.clone());
                self.conflict = ControlConflict::from_failure(failure);
            }
            _ => {}
        }
    }

    /// Explicit reattach only. A failed connection never submits CreateSession.
    pub async fn reattach(
        &mut self,
        client: &MachineClient,
        service: &PairedHostService,
    ) -> Result<()> {
        self.attach(client, service, true).await
    }

    pub async fn recover(&mut self) -> Result<()> {
        let Some(service) = self.recovery.clone() else {
            return Err(error("PAIRED_HOST_UNAVAILABLE"));
        };
        let routes = &ferryx_paired_host_runtime::direct_route::GLOBAL_DIRECT_ROUTES;
        // The direct route this attempt rides, if one is published. A dial that fails outright
        // falls back to the relay inside the client, but a socket that upgrades and then dies,
        // or a black-holed route that only times out, is never retired there: every later
        // attempt would pick the same dead route and the proxy would stay disconnected.
        let direct = routes
            .direct_for(&self.descriptor.host_id)
            .map(|(_, epoch)| epoch);
        let result = tokio::time::timeout(
            Duration::from_secs(30),
            self.attach(&MachineClient::new(), &service, false),
        )
        .await
        .map_err(|_| error("TIMEOUT"))
        .and_then(|attached| attached);
        if let (Err(failure), Some(epoch)) = (&result, direct) {
            if ferryx_paired_host_runtime::direct_client::is_transport_failure(failure)
                && !ferryx_paired_host_runtime::relay_mux::is_direct_live(&self.descriptor.host_id)
            {
                routes.mark_disconnected(
                    &self.descriptor.host_id,
                    epoch,
                    std::time::Instant::now(),
                );
            }
        }
        result
    }

    async fn attach(
        &mut self,
        client: &MachineClient,
        service: &PairedHostService,
        explicit: bool,
    ) -> Result<()> {
        let takeover = std::mem::take(&mut self.takeover_next);
        if explicit {
            self.detach().await?;
        }
        self.recovery = Some(service.clone());
        // A held-back history is offered only to an attach from the start. The cursor belongs to
        // the installed transport until this attach has succeeded.
        let restart = self.history_owed == HistoryOwed::Requested;
        let mut request = self.descriptor.clone();
        if restart {
            request.after_sequence = None;
        }
        let fresh = std::mem::take(&mut self.fresh_spawn);
        let mut transport = if fresh && !takeover && request.after_sequence.is_none() {
            client.attach_fresh_terminal(service, &request).await?
        } else {
            client.attach_terminal(service, &request, takeover).await?
        };
        let Message::Text(text) = transport.receive().await? else {
            return Err(invalid_response(
                &self.id,
                "attach_non_text_frame",
                "<non-text>",
            ));
        };
        if let Ok(m::Control::Error { error: rejection }) = serde_json::from_str(&text) {
            return Err(ClientError {
                code: rejection.code.clone(),
                machine_error: Some(Box::new(rejection)),
                request_id: None,
                ambiguous: false,
            });
        }
        if let Some(code) = serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .filter(|value| value["type"].as_str() == Some("error"))
            .and_then(|value| {
                value
                    .get("code")
                    .or_else(|| value.pointer("/error/code"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
        {
            if code == "STALE_GENERATION" || code == "SESSION_OWNERSHIP_CHANGED" {
                return Err(error("SESSION_OWNERSHIP_CHANGED"));
            }
            return Err(error(&code));
        }
        let m::Attached::Attached {
            target,
            generation,
            cols,
            rows,
            host_answers_vt_queries,
            deferred_history,
            reattach_resize,
            ..
        } = serde_json::from_str(&text)
            .map_err(|_| invalid_response(&self.id, "attach_invalid_json", &text))?;
        if target != self.descriptor.target {
            return Err(error("PAIRED_HOST_WRONG_MACHINE"));
        }
        transport.lease.token()?;
        service
            .current_generation(self.descriptor.host_id.clone(), self.descriptor.generation)
            .await?;
        transport.lease.token()?;
        if cols == 0 || rows == 0 || cols > 1000 || rows > 1000 {
            return Err(invalid_response(&self.id, "attach_invalid_geometry", &text));
        }
        if let Some((cols, rows)) = self.desired_geometry {
            let mut resize = serde_json::json!({"type":"resize","generation":generation,"cols":cols,"rows":rows});
            // A take-over is the user asking for the terminal: its size is theirs. Only a
            // reconnect nobody asked for leaves a terminal someone else sized alone.
            if reattach_resize && !takeover {
                resize["reattach"] = true.into();
            }
            transport
                .send(Message::Text(resize.to_string().into()))
                .await?;
        }
        if deferred_history && restart {
            transport.send(Backfill::request(generation)).await?;
        }
        // A rebuild from an earlier socket cannot continue on this one.
        self.backfill = None;
        if deferred_history {
            self.backfill = Some(Backfill {
                requested: restart,
                ..Backfill::default()
            });
            if !restart {
                self.history_owed = HistoryOwed::Offered;
            }
        } else if request.after_sequence.is_none() {
            self.history_owed = HistoryOwed::No;
        }
        if restart {
            self.descriptor.after_sequence = None;
            self.restart_pending = true;
        }
        self.attached_size = (cols, rows);
        self.hub.record_initial_size(&self.id, cols, rows);
        self.hub
            .set_remote_host_answers_vt_queries(&self.id, host_answers_vt_queries);
        self.controller = Some(generation);
        self.pending_acks.clear();
        self.blocked = None;
        self.conflict = ControlConflict::default();
        if explicit {
            self.reset_recovery_backoff();
        }
        self.attached_at = Some(tokio::time::Instant::now());
        self.replay_pending = true;
        if transport.remote_pid.is_some() {
            self.remote_pid = transport.remote_pid;
        }
        self.transport = Some(transport);
        Ok(())
    }
    /// Asks the host for the history it held back at attach. Does nothing when there is none or
    /// it is already on its way. An offer whose socket is gone is renewed by attaching from the
    /// start: now, keeping the current stream if that fails, or with the next reconnect.
    pub async fn load_history(&mut self) -> Result<()> {
        if self.history_owed == HistoryOwed::No {
            return Ok(());
        }
        self.history_owed = HistoryOwed::Requested;
        if self.backfill.is_none() && self.controller.is_some() {
            if let Some(service) = self.recovery.clone() {
                tokio::time::timeout(
                    UPGRADE_TIMEOUT,
                    self.attach(&MachineClient::new(), &service, false),
                )
                .await
                .map_err(|_| error("TIMEOUT"))??;
            }
        }
        let (Some(generation), Some(transport), Some(backfill)) = (
            self.controller,
            self.transport.as_mut(),
            self.backfill
                .as_mut()
                .filter(|backfill| !backfill.requested),
        ) else {
            return Ok(());
        };
        transport.send(Backfill::request(generation)).await?;
        backfill.requested = true;
        Ok(())
    }
    pub fn recovery_delay(&self) -> Duration {
        self.reconnect_delay
    }
    pub fn reset_recovery_backoff(&mut self) {
        self.reconnect_delay = Duration::from_millis(500);
        self.rapid_drop_streak = false;
    }
    pub fn backoff_recovery(&mut self) {
        self.rapid_drop_streak = true;
        self.reconnect_delay = self
            .reconnect_delay
            .saturating_mul(2)
            .min(Duration::from_secs(30));
    }
    pub fn can_recover(&self) -> bool {
        !self.exited
            && self.blocked.is_none()
            && self.controller.is_none()
            && self.recovery.is_some()
    }
    pub fn mark_disconnected(&mut self) {
        self.transport = None;
        self.controller = None;
        self.attached_at = None;
        self.backfill = None;
        // An interrupted takeover is over; the reconnect that follows is an ordinary one.
        self.takeover_next = false;
        if let Some(sink) = &self.agent_sink {
            sink.release(&self.id);
        }
    }
    /// A live stream riding the relay (no direct epoch) that may move to direct.
    pub fn relay_attached(&self) -> bool {
        !self.exited
            && self.blocked.is_none()
            && self.controller.is_some()
            && self
                .transport
                .as_ref()
                .is_some_and(|t| t.current_direct_epoch().is_none())
    }
    /// Make-before-break move of a live relay stream onto direct route `epoch`.
    ///
    /// The relay transport stays installed while the direct socket attaches from
    /// the retained cursor; it is replaced (and dropped) only after the direct
    /// handshake is fully validated, so a failure leaves the relay stream as it
    /// was. The caller does not read the relay meanwhile, so the direct replay
    /// starts exactly after the last published byte. Never CreateSession, never
    /// replays input, never resets the hub. Returns whether the stream is now on
    /// a direct route.
    pub async fn upgrade_direct(&mut self, epoch: u64) -> Result<bool> {
        let routes = &ferryx_paired_host_runtime::direct_route::GLOBAL_DIRECT_ROUTES;
        if !self.relay_attached()
            || routes.direct_for(&self.descriptor.host_id).map(|(_, e)| e) != Some(epoch)
        {
            return Ok(false);
        }
        let Some(service) = self.recovery.clone() else {
            return Ok(false);
        };
        let result = tokio::time::timeout(
            UPGRADE_TIMEOUT,
            self.attach(&MachineClient::new(), &service, false),
        )
        .await
        .map_err(|_| error("TIMEOUT"))
        .and_then(|attached| attached);
        if let Err(failure) = &result {
            if ferryx_paired_host_runtime::direct_client::is_transport_failure(failure)
                && !ferryx_paired_host_runtime::relay_mux::is_direct_live(&self.descriptor.host_id)
            {
                routes.mark_disconnected(
                    &self.descriptor.host_id,
                    epoch,
                    std::time::Instant::now(),
                );
            }
        }
        result.map(|()| {
            self.transport
                .as_ref()
                .is_some_and(|t| t.current_direct_epoch().is_some())
        })
    }
    #[cfg(feature = "local-split-qa")]
    pub fn qa_route_receipt(&self) -> std::result::Result<PairedRouteReceipt, &'static str> {
        let transport = self.transport.as_ref().ok_or("OWNER_UNAVAILABLE")?;
        let direct_epoch = transport.current_direct_epoch();
        let loopback = match transport.socket.get_ref() {
            MaybeTlsStream::Plain(PairedStream::Net(socket)) => socket
                .peer_addr()
                .map_err(|_| "OWNER_UNAVAILABLE")?
                .ip()
                .is_loopback(),
            MaybeTlsStream::Plain(PairedStream::Mux(_)) if direct_epoch.is_some() => true,
            MaybeTlsStream::Rustls(socket) => match &socket.get_ref().0 {
                PairedStream::Net(socket) => socket
                    .peer_addr()
                    .map_err(|_| "OWNER_UNAVAILABLE")?
                    .ip()
                    .is_loopback(),
                PairedStream::Tunnel(_) | PairedStream::Mux(_) => {
                    return Err("QA_LOOPBACK_REQUIRED")
                }
            },
            _ => return Err("QA_LOOPBACK_REQUIRED"),
        };
        Ok(PairedRouteReceipt {
            selected: if direct_epoch.is_some() {
                "direct"
            } else {
                "relay"
            }
            .into(),
            websocket: true,
            target: self.descriptor.target.clone(),
            generation: self.controller,
            direct_epoch,
            loopback,
            after_sequence: self.descriptor.after_sequence,
        })
    }
    #[cfg(feature = "local-split-qa")]
    pub fn qa_drop_loopback_transport(&mut self) -> std::result::Result<(), &'static str> {
        let transport = self.transport.as_ref().ok_or("OWNER_UNAVAILABLE")?;
        let peer = match transport.socket.get_ref() {
            MaybeTlsStream::Plain(PairedStream::Net(socket)) => socket.peer_addr(),
            MaybeTlsStream::Rustls(socket) => match &socket.get_ref().0 {
                PairedStream::Net(socket) => socket.peer_addr(),
                PairedStream::Tunnel(_) | PairedStream::Mux(_) => {
                    return Err("QA_LOOPBACK_REQUIRED")
                }
            },
            _ => return Err("QA_LOOPBACK_REQUIRED"),
        }
        .map_err(|_| "OWNER_UNAVAILABLE")?;
        if !peer.ip().is_loopback() {
            return Err("QA_LOOPBACK_REQUIRED");
        }
        self.mark_disconnected();
        Ok(())
    }
    pub fn remember_geometry(&mut self, cols: u16, rows: u16) {
        if cols > 0 && rows > 0 && cols <= 1000 && rows <= 1000 {
            self.desired_geometry = Some((cols, rows));
        }
    }
    pub async fn detach(&mut self) -> Result<()> {
        self.controller = None;
        self.attached_at = None;
        self.backfill = None;
        // Dropping the exact socket preempts IO; no remote close command is sent.
        self.transport = None;
        Ok(())
    }
    async fn send(&mut self, generation: Epoch, message: Message) -> Result<()> {
        if self.controller.is_none() {
            return Err(error("PAIRED_NOT_SENT"));
        }
        if self.controller != Some(generation) {
            return Err(error("STALE_GENERATION"));
        }
        let result = self
            .transport
            .as_mut()
            .ok_or_else(|| error("HOST_UNAVAILABLE"))?
            .send(message)
            .await;
        if let Err(failure) = &result {
            let direct = self
                .transport
                .as_ref()
                .and_then(Transport::current_direct_epoch);
            let is_mux = self.transport.as_ref().is_some_and(Transport::is_mux);
            self.transport = None;
            self.controller = None;
            // The failed message is never resent; recovery only restores the
            // stream so the owner loop keeps receiving under a new generation.
            self.retire_direct_loss(direct, is_mux, failure);
        }
        result
    }
    /// A direct route died under a live stream: retire that route epoch and
    /// reattach from the retained cursor (the path manager now picks the relay or
    /// a newer direct route). Never CreateSession, never replays input, never
    /// resets the hub. Relay loss, remote exit and host answers keep old semantics.
    /// When the terminal rides FXMUX1, a single logical channel closing does not
    /// imply the shared QUIC direct link is dead while the direct mux stays live.
    fn retire_direct_loss(&mut self, direct: Option<u64>, is_mux: bool, failure: &ClientError) {
        let Some(epoch) = direct else {
            return;
        };
        if self.exited || !ferryx_paired_host_runtime::direct_client::is_transport_failure(failure)
        {
            return;
        }
        if is_mux && ferryx_paired_host_runtime::relay_mux::is_direct_live(&self.descriptor.host_id)
        {
            return;
        }
        ferryx_paired_host_runtime::direct_route::GLOBAL_DIRECT_ROUTES.mark_disconnected(
            &self.descriptor.host_id,
            epoch,
            std::time::Instant::now(),
        );
        self.transport = None;
        self.controller = None;
    }
    pub async fn write(&mut self, generation: Epoch, bytes: &[u8]) -> Result<()> {
        if bytes.len() > 64 * 1024 {
            return Err(error("PAYLOAD_TOO_LARGE"));
        }
        self.send(generation, Message::Binary(bytes.to_vec().into()))
            .await
            .map_err(|mut failure| {
                // Bytes may have reached the host before the socket failed.
                if ferryx_paired_host_runtime::direct_client::is_transport_failure(&failure) {
                    failure.ambiguous = true;
                    failure.code = "PAIRED_UNCERTAIN_SEND".into();
                }
                failure
            })
    }
    pub async fn resize(&mut self, generation: Epoch, cols: u16, rows: u16) -> Result<()> {
        if cols == 0 || rows == 0 || cols > 1000 || rows > 1000 {
            return Err(error("INVALID_REQUEST"));
        }
        if self
            .controller
            .map_or(generation != Epoch(0), |current| generation != current)
        {
            return Err(error("STALE_GENERATION"));
        }
        self.remember_geometry(cols, rows);
        self.send(generation, Message::Text(serde_json::json!({"type":"resize","generation":generation,"cols":cols,"rows":rows}).to_string().into())).await?;
        self.hub.record_resize(&self.id, cols, rows);
        self.desired_geometry = Some((cols, rows));
        Ok(())
    }
    /// Fire-and-forget: Ok means the frame was sent, not that the owner applied it.
    /// The wire carries no request id and the owner answers success with nothing,
    /// so its rejection (tagged `op: acknowledgeAgentOutcome`, or an older owner's
    /// untagged legacy code) is consumed in `receive` and never tears down the
    /// stream; any other owner error still fails it.
    pub async fn acknowledge_agent_outcome(&mut self, generation: Epoch) -> Result<()> {
        self.send(
            generation,
            Message::Text(
                serde_json::json!({
                    "type": "acknowledgeAgentOutcome",
                    "generation": generation,
                })
                .to_string()
                .into(),
            ),
        )
        .await?;
        self.pending_acks.push_back(tokio::time::Instant::now());
        Ok(())
    }
    /// Consumes one outstanding acknowledgement if an error frame may answer it.
    pub fn take_pending_ack(&mut self) -> bool {
        let now = tokio::time::Instant::now();
        while self
            .pending_acks
            .front()
            .is_some_and(|sent| now.duration_since(*sent) > ACK_REPLY_WINDOW)
        {
            self.pending_acks.pop_front();
        }
        self.pending_acks.pop_front().is_some()
    }
    /// Whether an owner error frame is the rejection of an outcome acknowledgement.
    /// A tagged frame names the operation it answers; an untagged one comes from an
    /// older owner and counts only with a legacy rejection code while an
    /// acknowledgement is still outstanding.
    pub fn consumes_ack_rejection(&mut self, frame: &serde_json::Value) -> bool {
        if let Some(op) = frame.get("op") {
            let answers_ack = op.as_str() == Some(ACK_OP);
            if answers_ack {
                self.take_pending_ack();
            }
            return answers_ack;
        }
        frame["code"]
            .as_str()
            .is_some_and(|code| LEGACY_ACK_REJECTIONS.contains(&code))
            && self.take_pending_ack()
    }
    pub async fn interrupt(&mut self, generation: Epoch) -> Result<()> {
        self.interrupt_with_intent(generation, None).await
    }
    pub async fn interrupt_with_intent(
        &mut self,
        generation: Epoch,
        intent_id: Option<String>,
    ) -> Result<()> {
        let mut message =
            serde_json::json!({"type":"signal","generation":generation,"signal":"interrupt"});
        if let Some(intent_id) = intent_id {
            message["intentId"] = serde_json::Value::String(intent_id);
        }
        self.send(generation, Message::Text(message.to_string().into()))
            .await
            .map_err(|mut failure| {
                if ferryx_paired_host_runtime::direct_client::is_transport_failure(&failure) {
                    failure.ambiguous = true;
                    failure.code = "PAIRED_UNCERTAIN_SEND".into();
                }
                failure
            })
    }
    /// A keepalive that tripped a recovered direct loss reports success: the
    /// stream lives on under the new controller generation.
    pub async fn ping(&mut self, generation: Epoch) -> Result<()> {
        let before = self.controller;
        match self
            .send(generation, Message::Text("{\"type\":\"ping\"}".into()))
            .await
        {
            Err(_) if self.controller.is_some() && self.controller != before => Ok(()),
            result => result,
        }
    }
    /// What this pane shows once `replay` has run in a terminal of the owner's size that is then
    /// resized to the pane's. Read at the pane's own size, the redraws in it would erase rows
    /// above them. `None` when both sizes agree or the result has no text form.
    fn at_pane_size(&self, replay: &[u8]) -> Option<Vec<u8>> {
        let (cols, rows) = self.desired_geometry?;
        if self.attached_size == (cols, rows) || replay.is_empty() || contains_image(replay) {
            return None;
        }
        let mut screen = ScreenMirror::from_seed(&self.hub.screen_seed(&self.id)?)?;
        screen.set_grid_history_unlimited().ok()?;
        screen.resize(self.attached_size.0, self.attached_size.1);
        screen.feed_replay(replay);
        screen.resize(cols, rows);
        screen.repaint()
    }
    /// Puts `screen`, rendered at the pane's size, in place of what the pane shows: a gap seam
    /// (so a later full replay starts here), then a reset and the screen.
    fn replace_screen(&self, screen: &[u8]) {
        let (cols, rows) = self.desired_geometry.unwrap_or(self.attached_size);
        self.hub.record_resize(&self.id, cols, rows);
        self.hub.publish_gap(&self.id);
        for slice in [HARD_RESET, screen].concat().chunks(BACKFILL_PUBLISH_BYTES) {
            self.hub.publish(&self.id, slice.to_vec());
        }
    }
    /// What the owner retains from `start` on takes the place of all this pane holds. The pane
    /// keeps more than the owner does, so what it held before `start` is missing from now on.
    fn starts_over_from(&mut self, start: Option<u64>, history: &[u8]) {
        let Some(start) = start else { return };
        self.missed_after = self
            .missed_after
            .filter(|seen| misses_output(*seen, Some(start), history));
        let held = self.held_from.map_or(start, |held| held.min(start));
        self.held_from = Some(held);
        if start > held {
            let before = held.saturating_sub(1);
            self.missed_after = Some(self.missed_after.map_or(before, |seen| seen.min(before)));
        }
    }
    /// Replaces the tail on screen with the whole history: a gap seam (so a later full replay
    /// starts here), then a reset, the history, and the live output that followed it, all
    /// cleaned like any replay. Sliced so no single hub record outgrows the recovery ring.
    /// The reset erases the notice of missing output, so it is said again above the history when
    /// that does not reach back to what the pane had.
    fn rebuild_from_backfill(&mut self, start: Option<u64>, backfill: Backfill) {
        self.starts_over_from(start, &backfill.history);
        self.hub.publish_gap(&self.id);
        let mut bytes = Vec::with_capacity(backfill.history.len() + backfill.live.len());
        bytes.extend_from_slice(HARD_RESET);
        if self.missed_after.is_some() {
            bytes.extend_from_slice(&notice_above());
        }
        bytes.extend_from_slice(&backfill.history);
        bytes.extend_from_slice(&backfill.live);
        // The live part was answered and rendered once already: clean it like any replay.
        super::output_hub::retained_history::strip_replay_queries(&mut bytes);
        for slice in bytes.chunks(BACKFILL_PUBLISH_BYTES) {
            self.hub.publish(&self.id, slice.to_vec());
        }
        self.hub.publish(&self.id, HISTORY_REBUILT.to_vec());
    }
    /// One bounded message at a time; consumers subscribe to the native hub.
    /// Lifecycle JSON is returned to the owner and never rendered as PTY bytes.
    pub async fn receive(&mut self) -> Result<Option<serde_json::Value>> {
        let result = self.receive_inner().await;
        if let Err(failure) = &result {
            let direct = self
                .transport
                .as_ref()
                .and_then(Transport::current_direct_epoch);
            let is_mux = self.transport.as_ref().is_some_and(Transport::is_mux);
            self.transport = None;
            self.controller = None;
            self.retire_direct_loss(direct, is_mux, failure);
        }
        result
    }
    async fn receive_inner(&mut self) -> Result<Option<serde_json::Value>> {
        let message = self
            .transport
            .as_mut()
            .ok_or_else(|| error("HOST_UNAVAILABLE"))?
            .receive()
            .await?;
        match message {
            Message::Binary(bytes) => {
                let frame = decode_frame(&bytes)
                    .map_err(|_| invalid_response(&self.id, "binary_frame_decode", "<binary>"))?;
                if let Metadata::History { start, last, .. } = frame.metadata {
                    let Some(backfill) = self.backfill.as_mut() else {
                        return Err(invalid_response(
                            &self.id,
                            "unexpected_history_frame",
                            "<history>",
                        ));
                    };
                    backfill.append(false, frame.terminal_bytes);
                    if last {
                        self.history_owed = if backfill.superseded {
                            HistoryOwed::Offered
                        } else {
                            HistoryOwed::No
                        };
                        if let Some(backfill) = self.backfill.take().filter(|b| !b.abandoned) {
                            self.rebuild_from_backfill(start, backfill);
                        }
                    }
                    return Ok(None);
                }
                // Where a replay that is the owner's whole history starts.
                let (start, end, gap) = match frame.metadata {
                    Metadata::Replay { start, end, gap } if self.replay_pending => {
                        (start.filter(|_| self.backfill.is_none()), end, gap)
                    }
                    Metadata::Output { sequence, gap } => (None, Some(sequence), gap),
                    _ => {
                        return Err(invalid_response(
                            &self.id,
                            "unexpected_binary_metadata",
                            "<binary>",
                        ));
                    }
                };
                let live = matches!(frame.metadata, Metadata::Output { .. });
                self.replay_pending = false;
                if gap.is_none()
                    && end.is_some_and(|end| {
                        self.descriptor
                            .after_sequence
                            .is_some_and(|last| end <= last.0)
                    })
                {
                    return Ok(None);
                }
                let restart = std::mem::take(&mut self.restart_pending);
                if gap.is_some() || restart {
                    self.hub.publish_gap(&self.id);
                }
                let mut bytes = frame.terminal_bytes.to_vec();
                // Only a frame with a gap carries the reset that keeps old output from repeating.
                if restart && gap.is_none() {
                    bytes.splice(0..0, HARD_RESET.iter().copied());
                }
                // That reset also erases the notice of the gap, so a pane that held output says
                // it again. A restart holds no cursor: it replays all the owner still has.
                let seen = self.descriptor.after_sequence.filter(|_| gap.is_some());
                if let Some(seen) = seen {
                    let seen = self.missed_after.unwrap_or(seen.0);
                    self.missed_after = Some(seen).filter(|seen| {
                        // A bare marker replaces nothing, so it fills nothing either.
                        !bytes.starts_with(HARD_RESET) || misses_output(*seen, start, &bytes)
                    });
                }
                // Without a gap, the owner sent all it has in place of what the pane lacks.
                let replaced = !live
                    && gap.is_none()
                    && self.descriptor.after_sequence.is_some()
                    && bytes.starts_with(HARD_RESET);
                if !live && (bytes.starts_with(HARD_RESET) || self.held_from.is_none()) {
                    self.starts_over_from(start, &bytes);
                }
                // The rest of a restart that is on its way may hold what was missed.
                if (seen.is_some() || replaced || restart && self.backfill.is_none())
                    && self.missed_after.is_some()
                    && bytes.starts_with(HARD_RESET)
                {
                    let after = HARD_RESET.len();
                    bytes.splice(after..after, notice_above());
                }
                let repaint = if live {
                    None
                } else {
                    self.at_pane_size(&bytes)
                };
                // Sliced, so one large frame does not empty the recovery ring.
                for slice in bytes.chunks(BACKFILL_PUBLISH_BYTES) {
                    self.hub.publish(&self.id, slice.to_vec());
                }
                if let Some(repaint) = &repaint {
                    self.replace_screen(repaint);
                    // The screen holds less than the pane did before.
                    if !replaced
                        && self.descriptor.after_sequence.is_some()
                        && self.history_owed == HistoryOwed::No
                    {
                        self.history_owed = HistoryOwed::Offered;
                    }
                }
                if restart || replaced || repaint.is_some() {
                    // The reset moved a scrolled-up reader; the pane puts it back on this marker.
                    self.hub.publish(&self.id, HISTORY_REBUILT.to_vec());
                }
                // A live gap that carries content is the host catching this client up after it
                // fell behind: the reset dropped what the pane held. The older history can still
                // be loaded by attaching from the start. A bare gap marker replaces nothing.
                if live && gap.is_some() && frame.terminal_bytes.len() > HARD_RESET.len() {
                    self.history_owed = HistoryOwed::Offered;
                    self.backfill =
                        self.backfill
                            .take()
                            .filter(|b| b.requested)
                            .map(|_| Backfill {
                                requested: true,
                                abandoned: true,
                                superseded: true,
                                ..Backfill::default()
                            });
                } else if live {
                    if let Some(backfill) = self.backfill.as_mut() {
                        if !backfill.requested
                            && backfill
                                .live
                                .len()
                                .saturating_add(frame.terminal_bytes.len())
                                > UNREQUESTED_LIVE_MAX_BYTES
                        {
                            self.backfill = None;
                            self.history_owed = HistoryOwed::No;
                        } else {
                            backfill.append(true, frame.terminal_bytes);
                        }
                    }
                }
                if let Some(end) = end {
                    self.descriptor.after_sequence = Some(Epoch(end));
                }
                Ok(None)
            }
            Message::Text(text) => {
                if text.len() > 16 * 1024 {
                    return Err(error("PAYLOAD_TOO_LARGE"));
                }
                let value: serde_json::Value = serde_json::from_str(&text)
                    .map_err(|_| invalid_response(&self.id, "text_invalid_json", &text))?;
                // terminalOutcome (remote/server.rs::terminal_outcome_message) carries a
                // compact {sessionId, backendSessionId, daemonEpoch} target without machineId,
                // e.g. when a newer direct attach displaces an older relay stream with
                // blockedReason: SESSION_OWNERSHIP_CHANGED. Validate it before the full
                // RemoteTerminalTarget check and recover cleanly without retiring direct QUIC.
                if value["type"].as_str() == Some("terminalOutcome") {
                    if let Some(target) = value.get("target") {
                        let sid = target.get("sessionId").and_then(serde_json::Value::as_str);
                        if sid != Some(self.descriptor.target.session_id.as_str()) {
                            return Err(error("PAIRED_HOST_WRONG_MACHINE"));
                        }
                        if let Some(mid) =
                            target.get("machineId").and_then(serde_json::Value::as_str)
                        {
                            if mid != self.descriptor.target.machine_id {
                                return Err(error("PAIRED_HOST_WRONG_MACHINE"));
                            }
                        }
                        let backend_sid = target
                            .get("backendSessionId")
                            .and_then(serde_json::Value::as_str);
                        if backend_sid == Some(self.descriptor.target.session_id.as_str()) {
                            let expected_epoch = self.descriptor.target.daemon_epoch.0;
                            let epoch_ok = match target.get("daemonEpoch") {
                                Some(serde_json::Value::String(s)) => {
                                    s == &expected_epoch.to_string()
                                }
                                Some(serde_json::Value::Number(n)) => {
                                    n.as_u64() == Some(expected_epoch)
                                }
                                _ => false,
                            };
                            if !epoch_ok {
                                return Err(error("PAIRED_HOST_WRONG_MACHINE"));
                            }
                        }
                    }
                    let state = value["state"].as_str();
                    let blocked_reason = value["blockedReason"].as_str();
                    if blocked_reason == Some("SESSION_OWNERSHIP_CHANGED") {
                        tracing::info!(
                            session_id = %self.id,
                            state = state.unwrap_or("unknown"),
                            "paired proxy stream displaced by owner terminalOutcome; reconnecting",
                        );
                        return Err(error("SESSION_OWNERSHIP_CHANGED"));
                    }
                    return Ok(Some(value));
                }
                if let Some(target) = value.get("target") {
                    let target: m::RemoteTerminalTarget = serde_json::from_value(target.clone())
                        .map_err(|_| invalid_response(&self.id, "target_decode_failed", &text))?;
                    if target != self.descriptor.target {
                        return Err(error("PAIRED_HOST_WRONG_MACHINE"));
                    }
                }
                if value["type"].as_str() == Some("pong") {
                    return Ok(None);
                }
                if matches!(value["type"].as_str(), Some("exit")) {
                    let m::Control::Exit { target, exit } =
                        serde_json::from_value(value.clone())
                            .map_err(|_| invalid_response(&self.id, "exit_decode_failed", &text))?
                    else {
                        return Err(invalid_response(&self.id, "exit_unexpected_variant", &text));
                    };
                    if target != self.descriptor.target {
                        return Err(error("PAIRED_HOST_WRONG_MACHINE"));
                    }
                    self.exited = true;
                    self.exit_code = exit.code;
                    self.controller = None;
                    self.attached_at = None;
                    self.transport = None;
                } else if value["type"].as_str() == Some("error") {
                    if self.consumes_ack_rejection(&value) {
                        tracing::warn!(
                            session_id = %self.id,
                            code = value["code"].as_str().unwrap_or("unknown"),
                            "paired owner rejected an outcome acknowledgement",
                        );
                        return Ok(None);
                    }
                    if let Ok(m::Control::Error { error: rejection }) =
                        serde_json::from_value(value.clone())
                    {
                        return Err(ClientError {
                            code: rejection.code.clone(),
                            machine_error: Some(Box::new(rejection)),
                            request_id: None,
                            ambiguous: false,
                        });
                    }
                    // The paired server (remote/server.rs) also emits flat {"type":"error","code":...}
                    // frames for stream-level errors (e.g. STALE_GENERATION, CONTROL_OVERFLOW).
                    if let Some(code) = value.get("code").and_then(serde_json::Value::as_str) {
                        if code == "STALE_GENERATION" || code == "SESSION_OWNERSHIP_CHANGED" {
                            return Err(error("SESSION_OWNERSHIP_CHANGED"));
                        }
                        return Err(error(code));
                    }
                    return Err(invalid_response(&self.id, "error_decode_failed", &text));
                } else if value["type"].as_str() == Some("status") {
                    // remote/server.rs sends status: "disconnected" when the output hub closes
                    // without a confirmed exit; reconnect cleanly instead of failing frame decode.
                    if value["status"].as_str() == Some("disconnected") {
                        return Err(error("HOST_UNAVAILABLE"));
                    }
                    let m::Control::Status { target, status } =
                        serde_json::from_value(value.clone()).map_err(|_| {
                            invalid_response(&self.id, "status_decode_failed", &text)
                        })?
                    else {
                        return Err(invalid_response(
                            &self.id,
                            "status_unexpected_variant",
                            &text,
                        ));
                    };
                    if target != self.descriptor.target {
                        return Err(error("PAIRED_HOST_WRONG_MACHINE"));
                    }
                    match status {
                        m::SessionStatus::Running => {}
                        m::SessionStatus::Exited => {
                            self.exited = true;
                            self.mark_disconnected();
                        }
                        m::SessionStatus::Expired => {
                            self.mark_disconnected();
                            self.blocked = Some("SESSION_EXPIRED".into());
                        }
                    }
                } else if matches!(value["type"].as_str(), Some("agent_state")) {
                    // Required fields that do not decode are a wire-contract violation,
                    // not a message to drop: a silent skip would lose authoritative
                    // state while the stream still looks healthy.
                    let msg = serde_json::from_value::<
                        ferryx_daemon_client::remote::machine_agent_state::MachineAgentStateMessage,
                    >(value.clone())
                    .map_err(|_| invalid_response(&self.id, "agent_state_decode_failed", &text))?;
                    // Exact compare kept as a backstop: the shared target check above
                    // only runs when the frame carries `target`, so this frame must
                    // still prove it belongs to this descriptor before its state lands.
                    if msg.target != self.descriptor.target {
                        return Err(error("PAIRED_HOST_WRONG_MACHINE"));
                    }
                    if let Some(sink) = &self.agent_sink {
                        let origin = msg.origin();
                        let launch_argv = msg.state_source
                            == Some(ferryx_daemon_client::daemon::protocol::AgentStateWireSource::LaunchArgv);
                        let state = ferryx_daemon_client::daemon::agent_state::AgentState {
                            session_id: self.id.clone(),
                            state: msg.state,
                            agent: msg.agent,
                            provider_session: msg.provider_session,
                            detail: msg.detail,
                            origin,
                            outcome: msg.outcome,
                            kind: msg.kind,
                        };
                        if launch_argv {
                            sink.accept_launch_argv(state);
                        } else {
                            sink.accept(state);
                        }
                    }
                }
                Ok(Some(value))
            }
            Message::Ping(bytes) => {
                self.transport
                    .as_mut()
                    .ok_or_else(|| error("HOST_UNAVAILABLE"))?
                    .send(Message::Pong(bytes))
                    .await?;
                Ok(None)
            }
            Message::Pong(_) => Ok(None),
            _ => Err(error("HOST_UNAVAILABLE")),
        }
    }
}
impl Drop for Proxy {
    fn drop(&mut self) {
        self.hub.release_transport(&self.id);
        if self.exited {
            self.hub.remove_session(&self.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn descriptor() -> Descriptor {
        Descriptor {
            host_id: "host-key".into(),
            generation: Epoch(1),
            target: m::RemoteTerminalTarget {
                machine_id: "m".into(),
                daemon_epoch: Epoch(1),
                session_id: "s".into(),
            },
            after_sequence: None,
        }
    }

    /// A resumable mux keeps its sockets when it moves from a lost direct route to the relay, so
    /// the proxy must follow the mux and not the route the socket was opened on.
    #[tokio::test]
    async fn a_mux_socket_that_moved_to_the_relay_may_be_upgraded_again() {
        use ferryx_remote_core::{
            relay_mux::RelayMuxClient,
            resume_pipe::{ResumeConfig, ResumePipe},
        };
        let root = tempfile::tempdir().unwrap();
        let relay = ferryx_paired_host_runtime::test_e2e_relay::MockE2eRelay::spawn(
            "a",
            axum::Router::new(),
        )
        .await;
        let service = PairedHostService::open_test_loopback(root.path().join("data"));
        let host = relay.pair(&service).await;
        let (_, lease) = service
            .capture_operation(host.host_id.clone(), host.generation)
            .await
            .unwrap();
        let (pipe, io) = ResumePipe::new(ResumeConfig::client());
        let direct = DialedVia {
            path: AttachPath::Direct,
            home: None,
            direct_epoch: Some(5),
        };
        let mux = RelayMuxClient::over_stream(pipe, io, direct);
        let socket = tokio_tungstenite::WebSocketStream::from_raw_socket(
            MaybeTlsStream::Plain(PairedStream::Mux(mux.open_stream().unwrap())),
            tokio_tungstenite::tungstenite::protocol::Role::Client,
            None,
        )
        .await;
        let hub = Arc::new(TerminalOutputHub::new(1024));
        let mut proxy = Proxy::new(descriptor(), hub).unwrap();
        proxy.controller = Some(Epoch(7));
        proxy.transport = Some(Transport {
            socket,
            lease,
            direct_epoch: Some(5),
            remote_pid: None,
        });
        assert!(!proxy.relay_attached());

        let route = proxy.mux_route().unwrap();
        mux.set_attached_via(AttachPath::Relay.into());
        assert!(proxy.relay_attached());
        assert!(route.has_changed().unwrap(), "the owner loop must wake");

        mux.set_attached_via(DialedVia {
            path: AttachPath::Direct,
            home: None,
            direct_epoch: Some(6),
        });
        assert!(!proxy.relay_attached());
        drop(proxy);
        relay.shutdown().await;
    }

    #[test]
    fn proxy_reclaims_retained_hub_entry_after_unconfirmed_exit() {
        let hub = Arc::new(TerminalOutputHub::new(1024));
        let first = Proxy::new(descriptor(), hub.clone()).unwrap();
        assert!(Proxy::new(descriptor(), hub.clone()).is_err());
        drop(first);
        let second = Proxy::new(descriptor(), hub.clone()).unwrap();
        assert!(hub.has_session(second.id()));
        assert!(Proxy::new(descriptor(), hub.clone()).is_err());
        drop(second);
    }

    #[tokio::test(start_paused = true)]
    async fn rapid_drop_backoff_escalates_and_resets_after_stable_hold() {
        let hub = Arc::new(TerminalOutputHub::new(1024));
        let mut proxy = Proxy::new(descriptor(), hub).unwrap();
        let failure = error("SESSION_OWNERSHIP_CHANGED");

        // Rapid drops (< STREAM_STABLE_HOLD) escalate backoff: 500ms -> 1s -> 2s -> 4s.
        let mut delays = Vec::new();
        for _ in 0..4 {
            proxy.attached_at = Some(tokio::time::Instant::now());
            tokio::time::advance(Duration::from_secs(1)).await;
            proxy.recovery_failed(&failure);
            delays.push(proxy.recovery_delay());
        }
        assert_eq!(
            delays,
            vec![
                Duration::from_millis(500),
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(4),
            ]
        );

        // Once the stream survives >= STREAM_STABLE_HOLD, the next drop resets back to 500ms.
        proxy.attached_at = Some(tokio::time::Instant::now());
        tokio::time::advance(STREAM_STABLE_HOLD).await;
        proxy.recovery_failed(&failure);
        assert_eq!(proxy.recovery_delay(), Duration::from_millis(500));
        assert!(!proxy.rapid_drop_streak);
    }
}
