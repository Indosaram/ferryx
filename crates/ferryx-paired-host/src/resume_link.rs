//! Keeps one FXMUX2 mux attached (relay-path-quality D16): replacement sessions are dialed when the
//! current one drops or stalls or the network changes, and a stream that left the relay moves back
//! once the route that took it is no longer about as fast.

use super::path_select::AttachPath;
use super::relay_mux::{median_rtt, promote_backoff, slower_than_relay};
use crate::client_error::ClientError;
use ferryx_attach_core::crypto::{AttachError, SecureStream};
use ferryx_remote_core::attached_via::DialedVia;
use ferryx_remote_core::relay_mux::{
    parse_resume_reply, resume_hello, RelayMuxClient, ResumeOp, ResumeReply, SecureAttachment,
};
use ferryx_remote_core::resume_pipe::{
    mint_resume_id, AttachmentExit, ResumeConfig, ResumePipe, ResumeState,
};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::Instant;

const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a sent byte or ping may stay unanswered, with nothing else arriving, before the
/// session counts as stalled.
const STALL_LIMIT: Duration = Duration::from_secs(3);
/// Silence after which a session with open channels is pinged, and the ping spacing in an outage.
const PING_AFTER: Duration = Duration::from_secs(2);
/// How often the time rules are checked.
const TICK: Duration = Duration::from_millis(500);
const FIRST_ATTEMPT_LIMIT: Duration = Duration::from_secs(3);
const ATTEMPT_LIMIT: Duration = Duration::from_secs(6);
/// How long the relay is dialed alone when it was the relay that was lost.
const RELAY_HEAD_START: Duration = Duration::from_secs(1);
const OFFLINE_SPACING: Duration = Duration::from_secs(2);
/// A restarted relay calls a host offline until its control link is back, usually within a
/// second, so the first answers of an outage are followed up sooner.
const EARLY_OFFLINE_SPACING: Duration = Duration::from_millis(500);
const EARLY_OFFLINE_ANSWERS: u32 = 2;
const OFFLINE_JITTER: Duration = Duration::from_millis(500);
/// How long an ending stream's session gets to deliver its `Close`.
const CLOSE_FLUSH: Duration = Duration::from_secs(5);

/// The wait after `failures` failed replacement dials in one outage.
fn backoff(failures: u32) -> Duration {
    match failures {
        0 => Duration::ZERO,
        1 => Duration::from_millis(100),
        2 => Duration::from_millis(250),
        3 => Duration::from_millis(500),
        4 => Duration::from_secs(1),
        _ => Duration::from_secs(2),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Routes {
    All,
    Relay,
    NonRelay,
}

/// What a keeper needs from the side that knows how to reach the host.
pub trait Redial: Send + Sync + 'static {
    type Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static;

    /// The session a new mux is built on.
    fn establish(
        &self,
        deadline: Instant,
    ) -> impl Future<Output = Result<(SecureStream<Self::Stream>, DialedVia), ClientError>> + Send;

    /// One new attach session on connections of its own.
    fn dial(
        &self,
        routes: Routes,
        deadline: Instant,
    ) -> impl Future<Output = Result<(SecureStream<Self::Stream>, DialedVia), ClientError>> + Send;

    /// Whether the relay just answered that the machine is offline.
    fn machine_offline(&self) -> bool;

    /// The direct route that carried the stream stopped doing so.
    fn direct_lost(&self);

    /// The stream moved to a session over `path`.
    fn attached(&self, path: AttachPath);

    /// The host will not continue this stream and answered `reply`.
    fn refused(&self, reply: ResumeReply);
}

/// Why a resumable mux did not open on a session.
#[derive(Debug)]
pub(crate) enum OpenError {
    /// The host cannot or will not serve FXMUX2.
    Refused(ResumeReply),
    Transport(AttachError),
}

type Pending<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// The task carrying the stream over one session; dropping it detaches that session.
struct Link(JoinHandle<AttachmentExit>);

impl Link {
    fn spawn(attachment: SecureAttachment) -> Self {
        Self(tokio::spawn(attachment.run()))
    }

    /// Lets the session hand the host what an ending stream still owes it.
    async fn flush(&mut self) {
        if tokio::time::timeout(CLOSE_FLUSH, &mut self.0)
            .await
            .is_err()
        {
            tracing::debug!("resumable mux session did not finish in time");
        }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Sends one FXMUX2 hello on `secure`; `None` when the session closed before any answer.
async fn exchange_hello<S>(
    secure: &mut SecureStream<S>,
    op: ResumeOp,
    id: &str,
) -> Result<Option<ResumeReply>, AttachError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    secure.send_frame(&resume_hello(op, id)).await?;
    let answer = tokio::time::timeout(HELLO_TIMEOUT, secure.recv_frame())
        .await
        .map_err(|_| AttachError::StreamClosed)?;
    match answer {
        Ok(frame) => Ok(Some(parse_resume_reply(&frame))),
        Err(AttachError::StreamClosed) => Ok(None),
        Err(error) => Err(error),
    }
}

struct Fresh {
    id: String,
    pipe: ResumePipe,
    mux: Arc<RelayMuxClient>,
    link: Link,
}

async fn open_fresh<S>(mut secure: SecureStream<S>, via: DialedVia) -> Result<Fresh, OpenError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let id = mint_resume_id();
    match exchange_hello(&mut secure, ResumeOp::Open, &id).await {
        Ok(Some(ResumeReply::Accepted)) => {}
        // A host without FXMUX2 may close before its refusal arrives, as FXMUX1 sees too.
        Ok(None) => return Err(OpenError::Refused(ResumeReply::Unsupported)),
        Ok(Some(reply)) => return Err(OpenError::Refused(reply)),
        Err(error) => return Err(OpenError::Transport(error)),
    }
    let (pipe, io) = ResumePipe::new(ResumeConfig::client());
    let attachment = SecureAttachment::attach(secure, &pipe)
        .await
        .map_err(|_| OpenError::Transport(AttachError::StreamClosed))?;
    let mux = RelayMuxClient::over_stream(pipe.clone(), io, via);
    Ok(Fresh {
        id,
        pipe,
        mux,
        link: Link::spawn(attachment),
    })
}

/// Opens a resumable mux on `secure`, a session dialed `via`, and keeps it attached with `dialer`.
pub(crate) async fn open<D: Redial>(
    secure: SecureStream<D::Stream>,
    via: DialedVia,
    dialer: Arc<D>,
    host_id: String,
) -> Result<Arc<RelayMuxClient>, OpenError> {
    let path = via.path;
    let Fresh {
        id,
        pipe,
        mux,
        link,
    } = open_fresh(secure, via).await?;
    let keeper = Keeper {
        id,
        host_id,
        pipe,
        mux: Arc::downgrade(&mux),
        replace: mux.replacement_requests().unwrap_or_default(),
        dialer,
        link: Some(link),
        path,
        outage: None,
        attempt: None,
        move_back: None,
        pinged_at: Instant::now(),
    };
    tokio::spawn(keeper.run());
    Ok(mux)
}

/// From the first replacement dial until the stream is live again.
struct Outage {
    since: Instant,
    failures: u32,
    offline_answers: u32,
    next_dial_at: Instant,
    /// The next dial answers a network change.
    changed: bool,
}

struct Attempt {
    work: Pending<Result<Dialed, DialFailure>>,
    started: Instant,
    /// Dialed for a network change, so it may finish even if the old session recovers.
    by_change: bool,
    /// A move back to the relay while the current session works.
    move_back: bool,
    /// Set once the host may have moved the stream to this session, which then has to be finished.
    taking_over: Arc<AtomicBool>,
    /// The replaced session ended meanwhile, which is a loss only if this attempt fails.
    link_lost: bool,
}

struct Dialed {
    link: Link,
    via: DialedVia,
}

enum DialFailure {
    Refused(ResumeReply),
    Failed(String),
}

#[derive(Clone, Copy)]
enum Plan {
    /// The relay alone for [`RELAY_HEAD_START`], then every other route with it.
    RelayFirst,
    Only(Routes),
}

/// When a stream that left the relay is checked for going back.
struct MoveBack {
    due: Instant,
    failures: u32,
    probe: Option<Pending<bool>>,
}

struct Keeper<D: Redial> {
    id: String,
    host_id: String,
    pipe: ResumePipe,
    mux: Weak<RelayMuxClient>,
    replace: Arc<Notify>,
    dialer: Arc<D>,
    link: Option<Link>,
    /// The route of the latest session.
    path: AttachPath,
    outage: Option<Outage>,
    attempt: Option<Attempt>,
    move_back: Option<MoveBack>,
    pinged_at: Instant,
}

async fn finished(link: &mut Option<Link>) -> AttachmentExit {
    match link {
        Some(link) => (&mut link.0).await.unwrap_or_else(|error| {
            tracing::warn!(%error, "resumable mux session task failed");
            AttachmentExit::Disconnected
        }),
        None => std::future::pending().await,
    }
}

async fn next<T>(pending: Option<&mut Pending<T>>) -> T {
    match pending {
        Some(pending) => pending.await,
        None => std::future::pending().await,
    }
}

impl<D: Redial> Keeper<D> {
    async fn run(mut self) {
        let mut state = self.pipe.state();
        let mut network = super::local_route::subscribe();
        network.borrow_and_update();
        let replace = Arc::clone(&self.replace);
        loop {
            let current = *state.borrow_and_update();
            if let ResumeState::Ended(reason) = current {
                tracing::info!(host_id = %self.host_id, %reason, "paired host mux stream ended");
                break;
            }
            if self.link.is_none() && self.mux.strong_count() == 0 {
                self.pipe.abort();
                break;
            }
            let wake_at = self.wake_at();
            tokio::select! {
                exit = finished(&mut self.link) => self.on_link_end(exit),
                dialed = next(self.attempt.as_mut().map(|attempt| &mut attempt.work)) => {
                    self.on_dialed(dialed);
                }
                slower = next(self.move_back.as_mut().and_then(|back| back.probe.as_mut())) => {
                    self.on_probe(slower);
                }
                Ok(()) = state.changed() => {}
                Ok(()) = network.changed() => self.replace_now(),
                () = replace.notified() => self.on_route_given_up(),
                () = tokio::time::sleep_until(wake_at) => {}
            }
            self.step();
        }
        if let Some(link) = self.link.as_mut() {
            link.flush().await;
        }
    }

    fn wake_at(&self) -> Instant {
        let mut at = Instant::now() + TICK;
        if let (Some(outage), None) = (&self.outage, &self.attempt) {
            at = at.min(outage.next_dial_at);
        }
        at
    }

    /// Applies the time rules to what just happened.
    fn step(&mut self) {
        if matches!(*self.pipe.state().borrow(), ResumeState::Ended(_)) {
            return;
        }
        let now = Instant::now();
        let recovered = self.outage.as_ref().is_some_and(|outage| {
            self.link.is_some()
                && self.pipe.acked_through(outage.since)
                && self.pipe.ping_answered_since(outage.since)
        });
        if recovered {
            self.pipe.end_outage();
            self.outage = None;
            if self
                .attempt
                .as_ref()
                .is_some_and(|a| !a.by_change && !a.taking_over.load(Ordering::Acquire))
            {
                self.attempt = None;
            }
            tracing::info!(
                host_id = %self.host_id,
                path = ?self.path,
                "paired host mux recovered on its session"
            );
        } else if self.outage.is_none() && self.link.is_some() && self.stalled(now) {
            self.start_outage(now, false);
        }
        self.ping_if_quiet(now);
        if self.attempt.is_none()
            && self
                .outage
                .as_ref()
                .is_some_and(|outage| outage.next_dial_at <= now)
        {
            self.dial(now);
        }
        let idle = self.outage.is_none() && self.attempt.is_none() && self.link.is_some();
        if idle
            && self
                .move_back
                .as_ref()
                .is_some_and(|back| back.probe.is_none() && back.due <= now)
        {
            let probe = Box::pin(current_route_is_slower(
                Arc::clone(&self.dialer),
                self.mux.clone(),
            ));
            if let Some(back) = self.move_back.as_mut() {
                back.probe = Some(probe);
            }
        }
    }

    /// Whether something sent has waited [`STALL_LIMIT`] while nothing at all arrived. Bytes not
    /// yet sent, including those the peer's window holds back, do not count.
    fn stalled(&self, now: Instant) -> bool {
        let waited = |at: Instant| now.saturating_duration_since(at) >= STALL_LIMIT;
        self.pipe.unanswered_since().is_some_and(waited)
            && self.pipe.last_frame_at().is_none_or(waited)
    }

    fn ping_if_quiet(&mut self, now: Instant) {
        if now.saturating_duration_since(self.pinged_at) < PING_AFTER {
            return;
        }
        let due = self.outage.is_some()
            || (self.link.is_some()
                && self
                    .mux
                    .upgrade()
                    .is_some_and(|mux| mux.open_channels() > 0)
                && self
                    .pipe
                    .last_frame_at()
                    .is_none_or(|at| now.saturating_duration_since(at) >= PING_AFTER));
        if due {
            self.pipe.ping();
            self.pinged_at = now;
        }
    }

    fn start_outage(&mut self, now: Instant, changed: bool) {
        self.pipe.begin_outage();
        self.pipe.ping();
        self.pinged_at = now;
        self.outage = Some(Outage {
            since: now,
            failures: 0,
            offline_answers: 0,
            next_dial_at: now,
            changed,
        });
        // A move back means nothing while the current session is being replaced.
        if self
            .attempt
            .as_ref()
            .is_some_and(|a| a.move_back && !a.taking_over.load(Ordering::Acquire))
        {
            self.attempt = None;
        }
        if let Some(back) = self.move_back.as_mut() {
            back.probe = None;
        }
    }

    /// The route under a working session is no longer to be used. A lost session has its outage
    /// already.
    fn on_route_given_up(&mut self) {
        if self.link.is_some() && self.outage.is_none() {
            self.start_outage(Instant::now(), false);
        }
    }

    /// The network changed: dial at once, abandoning a dial that may be bound to the old one.
    fn replace_now(&mut self) {
        let now = Instant::now();
        if self.attempt.take().is_some_and(|attempt| attempt.link_lost) {
            self.forget_direct();
        }
        match self.outage.as_mut() {
            Some(outage) => {
                outage.next_dial_at = now;
                outage.changed = true;
            }
            None => self.start_outage(now, true),
        }
    }

    fn on_link_end(&mut self, exit: AttachmentExit) {
        self.link = None;
        // `Superseded` is a replacement of ours taking over; it is adopted when its dial ends.
        if matches!(exit, AttachmentExit::Superseded | AttachmentExit::Ended(_)) {
            return;
        }
        tracing::info!(
            host_id = %self.host_id,
            path = ?self.path,
            ?exit,
            "paired host mux detached"
        );
        // The host may have closed this session because the replacement took over; only the
        // attempt's result tells that from a loss.
        if let Some(attempt) = self.attempt.as_mut() {
            if attempt.taking_over.load(Ordering::Acquire) {
                attempt.link_lost = true;
                return;
            }
        }
        self.on_link_lost();
    }

    fn on_link_lost(&mut self) {
        self.forget_direct();
        if self.outage.is_none() {
            self.start_outage(Instant::now(), false);
        }
    }

    fn forget_direct(&self) {
        if self.path == AttachPath::Direct {
            self.dialer.direct_lost();
        }
    }

    fn dial(&mut self, now: Instant) {
        let Some(outage) = self.outage.as_mut() else {
            return;
        };
        let limit = if outage.failures == 0 {
            FIRST_ATTEMPT_LIMIT
        } else {
            ATTEMPT_LIMIT
        };
        let by_change = std::mem::take(&mut outage.changed);
        let plan = if self.path == AttachPath::Relay {
            Plan::RelayFirst
        } else {
            Plan::Only(Routes::All)
        };
        self.start_attempt(plan, now, now + limit, by_change, false);
    }

    fn start_attempt(
        &mut self,
        plan: Plan,
        started: Instant,
        deadline: Instant,
        by_change: bool,
        move_back: bool,
    ) {
        let dialer = Arc::clone(&self.dialer);
        let pipe = self.pipe.clone();
        let id = self.id.clone();
        let taking_over = Arc::new(AtomicBool::new(false));
        let taken = Arc::clone(&taking_over);
        let work = Box::pin(async move {
            let resumed = resume_once(dialer, &pipe, &id, plan, deadline, &taken);
            tokio::time::timeout_at(deadline, resumed)
                .await
                .unwrap_or_else(|_| Err(DialFailure::Failed("timed out".to_owned())))
        });
        self.attempt = Some(Attempt {
            work,
            started,
            by_change,
            move_back,
            taking_over,
            link_lost: false,
        });
    }

    fn on_dialed(&mut self, dialed: Result<Dialed, DialFailure>) {
        let Some(attempt) = self.attempt.take() else {
            return;
        };
        match dialed {
            Ok(dialed) => self.adopt(dialed),
            Err(DialFailure::Refused(reply)) if !attempt.move_back => {
                tracing::info!(
                    host_id = %self.host_id,
                    ?reply,
                    "paired host refused to resume the mux"
                );
                self.dialer.refused(reply);
                self.pipe.abort();
            }
            Err(failure) => {
                match failure {
                    DialFailure::Refused(reply) => tracing::debug!(
                        host_id = %self.host_id,
                        ?reply,
                        "relay refused to take the mux back"
                    ),
                    DialFailure::Failed(cause) => tracing::debug!(
                        host_id = %self.host_id,
                        %cause,
                        "paired host mux replacement dial failed"
                    ),
                }
                if attempt.link_lost {
                    self.on_link_lost();
                }
                if attempt.move_back {
                    self.defer_move_back();
                    return;
                }
                let offline = self.dialer.machine_offline();
                let Some(outage) = self.outage.as_mut() else {
                    return;
                };
                outage.failures = outage.failures.saturating_add(1);
                let mut at = Instant::now() + backoff(outage.failures);
                if offline {
                    let spread = OFFLINE_JITTER.as_millis() as u64 + 1;
                    let jitter = Duration::from_millis(rand::random::<u64>() % spread);
                    outage.offline_answers = outage.offline_answers.saturating_add(1);
                    let spacing = if outage.offline_answers <= EARLY_OFFLINE_ANSWERS {
                        EARLY_OFFLINE_SPACING
                    } else {
                        OFFLINE_SPACING
                    };
                    at = at.max(attempt.started + spacing + jitter);
                }
                outage.next_dial_at = at;
            }
        }
    }

    /// Takes the session a dial attached; its hello already retired the previous one.
    fn adopt(&mut self, dialed: Dialed) {
        let Dialed { link, via } = dialed;
        let path = via.path;
        let left_relay = self.path == AttachPath::Relay && path != AttachPath::Relay;
        let outage_ms = self
            .outage
            .take()
            .map_or(0, |outage| outage.since.elapsed().as_millis() as u64);
        self.link = Some(link);
        self.path = path;
        if let Some(mux) = self.mux.upgrade() {
            mux.set_attached_via(via);
        }
        self.dialer.attached(path);
        if path == AttachPath::Relay {
            self.move_back = None;
        } else if left_relay {
            self.move_back = Some(MoveBack {
                due: Instant::now() + promote_backoff(0),
                failures: 0,
                probe: None,
            });
        }
        tracing::info!(
            host_id = %self.host_id,
            path = ?path,
            outage_ms,
            "paired host mux resumed"
        );
    }

    fn on_probe(&mut self, slower: bool) {
        if let Some(back) = self.move_back.as_mut() {
            back.probe = None;
        }
        if slower && self.outage.is_none() && self.attempt.is_none() {
            let now = Instant::now();
            let plan = Plan::Only(Routes::Relay);
            self.start_attempt(plan, now, now + ATTEMPT_LIMIT, false, true);
        } else {
            self.defer_move_back();
        }
    }

    fn defer_move_back(&mut self) {
        if let Some(back) = self.move_back.as_mut() {
            back.probe = None;
            back.failures = back.failures.saturating_add(1);
            back.due = Instant::now() + promote_backoff(back.failures);
        }
    }
}

/// One replacement session: hello, then the stream moves to it.
async fn resume_once<D: Redial>(
    dialer: Arc<D>,
    pipe: &ResumePipe,
    id: &str,
    plan: Plan,
    deadline: Instant,
    taking_over: &AtomicBool,
) -> Result<Dialed, DialFailure> {
    let dialed = match plan {
        Plan::RelayFirst => relay_first(dialer.as_ref(), deadline).await,
        Plan::Only(routes) => dialer.dial(routes, deadline).await,
    };
    let (mut secure, via) = dialed.map_err(|error| DialFailure::Failed(error.code))?;
    match exchange_hello(&mut secure, ResumeOp::Resume, id).await {
        Ok(Some(ResumeReply::Accepted)) => {}
        Ok(Some(reply)) => return Err(DialFailure::Refused(reply)),
        Ok(None) => {
            return Err(DialFailure::Failed(
                "closed before the resume answer".to_owned(),
            ))
        }
        Err(error) => return Err(DialFailure::Failed(error.to_string())),
    }
    taking_over.store(true, Ordering::Release);
    // Only now may the old session retire: the attach takes over once the host's position arrives.
    let attachment = SecureAttachment::attach(secure, pipe)
        .await
        .map_err(|exit| DialFailure::Failed(format!("{exit:?}")))?;
    Ok(Dialed {
        link: Link::spawn(attachment),
        via,
    })
}

async fn relay_first<D: Redial>(
    dialer: &D,
    deadline: Instant,
) -> Result<(SecureStream<D::Stream>, DialedVia), ClientError> {
    let relay = dialer.dial(Routes::Relay, deadline);
    let others = async {
        tokio::time::sleep(RELAY_HEAD_START).await;
        dialer.dial(Routes::NonRelay, deadline).await
    };
    tokio::pin!(relay, others);
    tokio::select! {
        dialed = &mut relay => match dialed {
            Ok(dialed) => Ok(dialed),
            Err(error) => others.await.map_err(|_| error),
        },
        dialed = &mut others => match dialed {
            Ok(dialed) => Ok(dialed),
            Err(_) => relay.await,
        },
    }
}

/// D16's check before a move back: a temporary FXMUX2 stream over the relay, compared with the
/// current route by D20 and closed either way. A relay that cannot be reached changes nothing.
async fn current_route_is_slower<D: Redial>(dialer: Arc<D>, current: Weak<RelayMuxClient>) -> bool {
    let deadline = Instant::now() + ATTEMPT_LIMIT;
    let opened = tokio::time::timeout_at(deadline, async {
        let (secure, via) = dialer
            .dial(Routes::Relay, deadline)
            .await
            .map_err(|error| error.code)?;
        open_fresh(secure, via)
            .await
            .map_err(|error| format!("{error:?}"))
    })
    .await;
    let mut temporary = match opened {
        Ok(Ok(temporary)) => temporary,
        Ok(Err(cause)) => {
            tracing::debug!(%cause, "relay check before moving a mux back failed");
            return false;
        }
        Err(_) => {
            tracing::debug!("relay check before moving a mux back timed out");
            return false;
        }
    };
    let Some(current) = current.upgrade() else {
        return false;
    };
    let slower = slower_than_relay(&temporary.mux, median_rtt(&current))
        .await
        .is_some();
    // Ends the temporary stream with `Close`, so the host keeps nothing of it.
    temporary.pipe.close();
    temporary.link.flush().await;
    slower
}

#[cfg(test)]
#[path = "resume_link_tests.rs"]
mod tests;
