use super::*;

/// The hub directory: the directory of the hub database this daemon opens (the open hub's,
/// else the configured one before it opened).
pub fn daemon_hub_dir() -> std::path::PathBuf {
    hub_database_path()
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_default()
}

/// The hub database: the open hub's, else the configured one, else the default. Blocking when
/// no hub is open in this process (reads the hub config).
pub fn hub_database_path() -> std::path::PathBuf {
    match supervisor_launch() {
        Some(launch) => hub_database(&launch.config),
        None => {
            let bot = hosted_bot_or_default();
            hub_database(&load_hub_config_for(&bot).unwrap_or_default())
        }
    }
}

/// A hub database pool for an operator command: the open hub's own pool when this process
/// opened it, else a one-connection pool over the existing hub database, never created or
/// migrated here (the desktop process reading the daemon's hub).
pub async fn operator_hub_pool() -> Result<ferryx_hub::goals::SqlitePool, String> {
    if let Some(launch) = supervisor_launch() {
        return Ok(launch.hub.pool.clone());
    }
    let path = ferryx_foundation::task::spawn_blocking(hub_database_path)
        .await
        .map_err(|error| format!("hub database path: {error}"))?;
    ferryx_hub::storage::connect_existing(&path)
        .await
        .map_err(|error| format!("hub database {}: {error}", path.display()))
}

/// The agent control over this machine's daemon socket, for an operator command run outside
/// the daemon. Reads only: a send through it would never be confirmed (no in-process observer).
pub fn operator_agent_control() -> Arc<dyn AgentControl> {
    Arc::new(DaemonBridge::new(DaemonClient::new(), None))
}

/// First-rollout adoption (plan todo 13): the first time this daemon learns another machine
/// holds the supervisor lease, it pulls the holder's checkpoint right away
/// ([`crate::supervisor_move::pull_from_holder`], which also pairs this machine to the
/// holder), learns the holder's supervisor id from that checkpoint and archives this hub only
/// when its identity differs ([`archive_for_holder`]). Until a pulled holder checkpoint names
/// the holder's supervisor id the pull is retried (a stored checkpoint without an identity,
/// such as a young holder's first one before its supervisor was set up, does not end it),
/// first after [`FIRST_PUBLISH_RETRY`] (a young holder publishes its first checkpoint within
/// that), then backing off to [`crate::supervisor_checkpoint::PUBLISH_EVERY`]; the
/// publisher's periodic pull takes over once the identity is known.
/// A standby's pull of the holder's checkpoint ([`crate::supervisor_move::pull_from_holder`]),
/// then the merge of its job definitions into this machine's database
/// ([`merge_pulled_definitions`]): a job the holder created, edited, re-pinned or deleted for
/// this machine reaches it with each pull.
pub async fn pull_and_merge_definitions() -> bool {
    let pulled = crate::supervisor_move::pull_from_holder().await;
    if pulled {
        merge_pulled_definitions().await;
    }
    pulled
}

pub async fn archive_on_first_standby(
    roles: tokio::sync::watch::Receiver<crate::daemon::supervisor_lease_role::Role>,
    own_machine_id: String,
) {
    pull_until_holder_checkpoint(
        roles,
        own_machine_id,
        FIRST_PUBLISH_RETRY,
        crate::supervisor_checkpoint::PUBLISH_EVERY,
        pull_and_merge_definitions,
        crate::supervisor_move::known_holder_supervisor_id,
    )
    .await;
}

/// While this machine is standby under another holder, runs `pull` until `known` names the
/// holder's supervisor id, then returns; a stored checkpoint that names no identity does not
/// end the loop. Between pulls it waits `first`, doubling up to `cap`, or for a role change; a
/// newly named holder starts again from `first`. A role that is not standby under another
/// holder pulls nothing and waits for the next role change. Returns when the role stream ends.
pub async fn pull_until_holder_checkpoint<P, PF, K, KF>(
    mut roles: tokio::sync::watch::Receiver<crate::daemon::supervisor_lease_role::Role>,
    own_machine_id: String,
    first: std::time::Duration,
    cap: std::time::Duration,
    mut pull: P,
    mut known: K,
) where
    P: FnMut() -> PF,
    PF: std::future::Future,
    K: FnMut() -> KF,
    KF: std::future::Future<Output = Option<String>>,
{
    use crate::daemon::supervisor_lease_role::Role;
    let mut followed: Option<String> = None;
    let mut wait = first;
    loop {
        let holder = match &*roles.borrow_and_update() {
            Role::Standby {
                holder_machine_id: Some(holder),
                ..
            } if *holder != own_machine_id => Some(holder.clone()),
            _ => None,
        };
        let Some(holder) = holder else {
            if roles.changed().await.is_err() {
                return;
            }
            continue;
        };
        if followed.as_deref() != Some(holder.as_str()) {
            followed = Some(holder);
            wait = first;
        }
        pull().await;
        if known().await.is_some() {
            return;
        }
        tokio::select! {
            changed = roles.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            () = tokio::time::sleep(wait) => wait = (wait * 2).min(cap),
        }
    }
}

/// Standby for a holder whose supervisor id is `holder_supervisor_id` (read from its
/// checkpoint): archives this hub once when it holds another supervisor identity, so its open
/// goals become adoptable into the holder by an owner action. A hub of the holder's own
/// identity (a former holder that moved away) is left alone.
pub async fn archive_for_holder(holder_supervisor_id: &str) {
    let dir = daemon_hub_dir();
    match ferryx_hub::adoption::archive_for_holder(
        &dir,
        Some(holder_supervisor_id),
        unix_now() as i64,
    )
    .await
    {
        Ok(Some(archive)) => {
            tracing::info!(archive = %archive.display(), "standby for a holder of another supervisor identity: hub database archived; its open goals are adoptable");
        }
        Ok(None) => {}
        Err(error) => tracing::warn!(%error, "the hub database was not archived on standby"),
    }
}

/// The holder's supervisor id: the open hub's own identity while this machine holds the
/// lease, else the one the holder's last pulled checkpoint names; `None` when not known.
pub async fn holder_supervisor_id() -> Option<String> {
    if lease_handle().is_some_and(|handle| handle.is_holder_now()) {
        let launch = supervisor_launch()?;
        return ferryx_hub::supervisor::identities(&launch.hub.pool)
            .await
            .ok()?
            .into_iter()
            .next()
            .map(|identity| identity.supervisor_id);
    }
    crate::supervisor_move::known_holder_supervisor_id().await
}

/// Open goals of this machine's archived hub not yet adopted into the holder, for the status
/// snapshot's `adoptable` field and the standby UI ("Adoptable from <fromMachine>"). Empty
/// when this hub was never archived; a read failure is logged and reported as empty.
pub async fn adoptable_goals() -> Vec<ferryx_hub::adoption::AdoptableGoal> {
    let from = lease_machine_id().await;
    let holder = holder_supervisor_id().await;
    match ferryx_hub::adoption::adoptable_goals(&daemon_hub_dir(), &from, holder.as_deref()).await {
        Ok(goals) => goals,
        Err(error) => {
            tracing::warn!(%error, "adoptable archived goals could not be read");
            Vec::new()
        }
    }
}

/// The phone's Adopt action, served inside the daemon (`POST /api/v1/supervisor/adopt-archived`):
/// [`adopt_archived`] whose send step never opens a daemon-socket connection. That
/// connection would come from the daemon itself, which on Windows is only
/// `TokenAuthenticated` and so may not mutate the supervisor (`supervisor_peer::refusal`).
/// On standby each goal goes to the holder over the paired channel from the installed
/// inventory; on the holder it is served by [`supervisor_request`] as the phone `device_id`.
pub async fn adopt_archived_in_process(
    state: &RemoteGatewayState,
    device_id: &str,
    goal_id: Option<String>,
) -> Result<Vec<ferryx_hub::adoption::AdoptReport>, ferryx_hub::supervisor::request::RequestFailure>
{
    use ferryx_hub::adoption::AdoptSelection;
    use ferryx_hub::supervisor::request::RequestFailure;
    let selection = goal_id.map_or(AdoptSelection::All, AdoptSelection::Goal);
    let caller = SupervisorCaller::Remote {
        device_id: device_id.to_owned(),
    };
    let caller = &caller;
    ferryx_hub::adoption::adopt_archived(&adopt_hub_dir(state), &selection, move |envelope| {
        adopt_send(state, caller, envelope)
    })
    .await
    .map_err(|error| RequestFailure::new(error.code(), error.to_string()))
}

/// The hub directory the phone's Adopt action reads its archive from.
pub fn adopt_hub_dir(state: &RemoteGatewayState) -> std::path::PathBuf {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(dir) = super::supervisor_ext(state).test_hub_dir.read().clone() {
        return dir;
    }
    let _ = state;
    daemon_hub_dir()
}

/// One adopted goal's submit in process: to the holder over the paired channel on standby
/// (a standby whose inventory is not installed yet answers SUPERVISOR_STANDBY), else to this
/// hub's own request service.
pub async fn adopt_send(
    state: &RemoteGatewayState,
    caller: &SupervisorCaller,
    envelope: Value,
) -> Result<Value, ferryx_hub::supervisor::request::RequestFailure> {
    if let Some(holder) = current_holder() {
        let Some(hosts) = crate::supervisor_move::installed_hosts() else {
            return Err(ferryx_hub::holder::standby_failure(
                holder.machine_id.as_deref(),
                holder.label.as_deref(),
            ));
        };
        let mut envelope = envelope;
        if let Some(obj) = envelope.as_object_mut() {
            obj.entry("supervisorId".to_owned())
                .or_insert_with(|| Value::String(hosted_bot_or_default().as_str().to_owned()));
        }
        return holder_link::LINK
            .forward(
                &holder,
                &holder_link::ServicePairedHosts(hosts),
                &holder_link::AccountService,
                crate::paired_host::client::Operation::SupervisorRequest { envelope },
            )
            .await;
    }
    supervisor_request(state, caller.clone(), envelope).await
}

/// The owner's Adopt action (`ferryx hub adopt-archived`, the desktop button): sends the
/// selected archived goals to the holder through this daemon's `SupervisorRequestV1`
/// (a standby forwards it to the holder over the paired channel) and records each adopted one
/// in `adopted-goals.json`. `goal_id` `None` adopts every goal not adopted yet. The phone's
/// route runs inside the daemon and uses [`adopt_archived_in_process`] instead.
pub async fn adopt_archived(
    goal_id: Option<String>,
) -> Result<Vec<ferryx_hub::adoption::AdoptReport>, ferryx_hub::supervisor::request::RequestFailure>
{
    use ferryx_hub::adoption::AdoptSelection;
    use ferryx_hub::supervisor::request::RequestFailure;
    let selection = goal_id.map_or(AdoptSelection::All, AdoptSelection::Goal);
    ferryx_hub::adoption::adopt_archived(&daemon_hub_dir(), &selection, |envelope| {
        forward_to_daemon(envelope, false)
    })
    .await
    .map_err(|error| RequestFailure::new(error.code(), error.to_string()))
}

/// The hub directory of the open hub (where `hub.sqlite` lives); `None` before it opened.
pub fn open_hub_dir() -> Option<std::path::PathBuf> {
    supervisor_launch().map(|launch| hub_dir(&launch))
}

pub fn hub_dir(launch: &HubLaunch) -> std::path::PathBuf {
    let database = launch
        .config
        .database_path
        .clone()
        .unwrap_or_else(|| ferryx_hub::hub::database_path_for(&hosted_bot_or_default()));
    database
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_default()
}

const NOT_TAKEN_OVER: &str =
    "this machine has not taken over the bot's newest state yet, so it publishes none";

/// Exports the running hub as this holder's newest checkpoint and records it for the next
/// renew (and the release). Returns its id.
pub async fn publish_checkpoint(launch: &HubLaunch) -> Result<String, String> {
    publish_checkpoint_naming(launch).await.map(|(id, _)| id)
}

/// Why the open hub may not be exported as the bot's state: this machine was given newer state it
/// has not taken over yet, or that state is staged beside the hub and not swapped in.
async fn takeover_unfinished(
    launch: &HubLaunch,
) -> Option<crate::supervisor_checkpoint::Unfinished> {
    if let Some(unfinished) = crate::supervisor_checkpoint::shared().unfinished() {
        return Some(unfinished);
    }
    let staged = hub_dir(launch).join(ferryx_hub::checkpoint_import::INCOMING_DB);
    tokio::fs::try_exists(&staged)
        .await
        .unwrap_or(true)
        .then_some(crate::supervisor_checkpoint::Unfinished { newest: None })
}

/// What the release of a hub that ended names as the bot's final state: a checkpoint of this hub,
/// or, while its takeover is unfinished, the handed-over checkpoint it was to continue from, which
/// is still the newest state. `None` when that is a lapsed holder's report: the relay keeps
/// it recorded as such.
pub async fn final_checkpoint(launch: &HubLaunch) -> Result<Option<String>, String> {
    let state = crate::supervisor_checkpoint::shared();
    match publish_checkpoint(launch).await {
        Ok(id) => {
            state.release_with(Some(id.clone()));
            Ok(Some(id))
        }
        Err(error) => match takeover_unfinished(launch).await {
            Some(unfinished) => {
                tracing::warn!(newest = ?unfinished.newest, "the supervisor is given up before its state was taken over; no checkpoint of the hub here is recorded");
                state.release_with(unfinished.newest.clone());
                Ok(unfinished.newest)
            }
            None => Err(error),
        },
    }
}

/// [`publish_checkpoint`], also telling whether the published checkpoint's manifest names a
/// supervisor identity (false while the hub has no `supervisor_identity` row yet).
///
/// Every checkpoint this machine publishes comes from here, so here alone it is decided that the
/// hub's database may be: only once it is the state of the hold it is published under
/// ([`crate::supervisor_takeover`]).
pub async fn publish_checkpoint_naming(launch: &HubLaunch) -> Result<(String, bool), String> {
    use crate::supervisor_checkpoint as cp;
    let base = cp::shared().takeover();
    if takeover_unfinished(launch).await.is_some() {
        return Err(NOT_TAKEN_OVER.to_owned());
    }
    // Only a switch renames the hosted bot, after this generation ends: one bot for the export.
    let dir = cp::checkpoint_dir().ok_or("the Ferryx data directory cannot be resolved")?;
    let machine_id = lease_machine_id().await;
    let tmp = dir.join(format!(".export-{}.partial", uuid::Uuid::new_v4().simple()));
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|error| error.to_string())?;
    let mut request = ferryx_hub::checkpoint::ExportRequest::new(
        hub_dir(launch),
        machine_id,
        tmp.clone(),
        ferryx_hub::checkpoint_import::default_private_writer(),
    );
    request.env_file = ferryx_hub::hub_env::env_file_path();
    request.memory_root =
        ferryx_hub::hub_env::home_dir().map(|home| home.join(".omo").join("memory").join("agents"));
    let hosted_bot = match super::hosted_state() {
        super::HostedBot::Bot(bot) => bot,
        super::HostedBot::Unhosted => {
            return Err("this machine hosts no supervisor bot".to_owned());
        }
        super::HostedBot::Unreadable(code) => {
            return Err(format!("supervisors.json cannot be used ({code})"));
        }
    };
    request.memory_agent = ferryx_hub::supervisor::memory_name_for(&hosted_bot);
    // The archive records the provider whose conversation this hub's filesystem belongs to, so a
    // restore on another machine can refuse when that provider cannot rewind (T4's gate). This
    // is the production writer for `CheckpointManifest::provider`; without it every real archive
    // carried `null` and the gate only ever fired on a hand-edited archive.
    request.provider = cp::supervisor_conversation_provider();
    let exported = ferryx_hub::checkpoint::export(&launch.hub.pool, &request).await;
    let result = match exported {
        Ok(exported) => {
            let store = cp::CheckpointStore::new(dir);
            let id = exported.checkpoint_id.clone();
            let archive = store.path_of(&id);
            let named = exported.manifest.supervisor_id.is_some();
            let saved = ferryx_foundation::task::spawn_blocking(move || {
                let bytes = std::fs::read(&exported.path)?;
                store.save(&exported.checkpoint_id, &bytes, unix_now(), false)
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|saved| saved.map_err(|error| error.to_string()));
            match saved {
                Ok(entry) => {
                    if cp::shared().publish_from(&base, entry) {
                        Ok((id, named))
                    } else {
                        // A grant came in meanwhile. This export must not count as the newest here.
                        let _ = tokio::fs::remove_file(&archive).await;
                        Err(NOT_TAKEN_OVER.to_owned())
                    }
                }
                Err(error) => Err(error),
            }
        }
        Err(error) => Err(error.to_string()),
    };
    let _ = tokio::fs::remove_file(&tmp).await;
    result
}

/// This machine's lease id: the machine id the relay authenticates its control socket by and
/// records as `holder_machine_id` / `reserved_for` (the account's `machines.machine_id`, the
/// one paired hosts know it by), not the enrollment's `machine_record_id`, which the relay
/// never sees. `local` without an enrollment.
pub async fn lease_machine_id() -> String {
    account_machine_id()
        .await
        .unwrap_or_else(|| "local".to_owned())
}

/// This machine's account machine id ([`lease_machine_id`]), `None` without an enrollment.
pub async fn account_machine_id() -> Option<String> {
    ferryx_foundation::blocking::run_blocking(|| {
        if crate::account::enroll_client::load_enrollment_record().is_none() {
            return Ok(None);
        }
        Ok(crate::remote::auth::canonical_identity_dir()
            .ok()
            .and_then(|dir| crate::remote::auth::load_or_generate_machine_identity(&dir).ok())
            .map(|identity| identity.machine_id))
    })
    .await
    .ok()
    .flatten()
}

/// The holder side of a move (`POST /api/v1/supervisor/release-to`): quiesces the generation,
/// publishes the final checkpoint and releases the lease reserved for `target`. Only a
/// `Released` ack from the relay hands the supervisor away; a failed export or a refused /
/// unanswered release restarts the generation, and the lease client keeps holding (role,
/// renewals and auto-acquire untouched). Returns the final checkpoint id.
pub async fn release_supervisor_to(
    target: &str,
) -> Result<Option<String>, crate::supervisor_checkpoint::MoveError> {
    ensure_open().await;
    use crate::supervisor_checkpoint::MoveError;
    let (Some(handle), Some(launch), Some((_, running))) =
        (lease_handle(), supervisor_launch(), supervisor_view())
    else {
        return Err(MoveError::new(
            503,
            "SUPERVISOR_UNAVAILABLE",
            "the supervisor hub is not open in this daemon",
        ));
    };
    if !handle.is_holder_now() {
        return Err(MoveError::new(
            409,
            crate::supervisor_checkpoint::SUPERVISOR_STANDBY,
            "this machine does not run the supervisor",
        ));
    }
    let (handle, launch) = (&handle, &launch);
    let id = release_generation_to(
        &running,
        move || async move {
            // The target continues from what this names, so it is never left without.
            final_checkpoint(launch).await?.ok_or_else(|| {
                "this machine has not taken over the bot's state, and what is recorded is only the last report of a machine that went away".to_owned()
            })
        },
        move || handle.release_to(target),
        move || async move {
            // Restore only while the lease still lets this machine run the hub. Only the tasks
            // restart: stored replies were flushed and the pane launched when it first ran.
            if handle.state().may_act_now() {
                Some(launch.effects.spawn(launch).await)
            } else {
                None
            }
        },
    )
    .await?;
    tracing::info!(target_machine = target, checkpoint = %id, "supervisor released to another machine");
    Ok(Some(id))
}

/// The order of a move's release: the generation is stood down so the final checkpoint holds
/// every write, the checkpoint is published, then the lease is released. A failed export or a
/// release the relay did not acknowledge as `Released` restarts the generation (`restart`, when
/// one ran) and returns the error, so the holder keeps running the supervisor.
pub async fn release_generation_to<P, PF, R, RF, S, SF>(
    running: &tokio::sync::Mutex<Option<Generation>>,
    publish: P,
    release: R,
    restart: S,
) -> Result<String, crate::supervisor_checkpoint::MoveError>
where
    P: FnOnce() -> PF,
    PF: std::future::Future<Output = Result<String, String>>,
    R: FnOnce() -> RF,
    RF: std::future::Future<Output = bool>,
    S: FnOnce() -> SF,
    SF: std::future::Future<Output = Option<Generation>>,
{
    use crate::supervisor_checkpoint::MoveError;
    // Intake, the supervisor's panes, the turns and the credentials end before anything is
    // published: the target continues from a state nothing here changes any more.
    let handed = super::supervisor_move::stand_down_handing_on(running).await;
    let was_running = handed.ran;
    let error = if !handed.unstopped.is_empty() {
        super::supervisor_move::panes_running(&handed.unstopped)
    } else {
        match publish().await {
            Ok(id) => {
                if release().await {
                    return Ok(id);
                }
                MoveError::new(
                    503,
                    "SUPERVISOR_UNAVAILABLE",
                    "the relay did not release the supervisor lease",
                )
            }
            Err(error) => MoveError::new(500, "CHECKPOINT_EXPORT_FAILED", error),
        }
    };
    // The supervisor stays here: its panes may start again.
    super::supervisor_move::resume_role_spawns();
    if was_running {
        let mut slot = running.lock().await;
        if slot.is_none() {
            *slot = restart().await;
        }
        if slot.is_some() {
            tracing::info!(code = %error.code, "supervisor move failed; hub generation restarted");
        }
    }
    Err(error)
}

/// How soon a hold whose first checkpoint naming its supervisor identity is not published yet
/// first tries again.
pub const FIRST_PUBLISH_RETRY: std::time::Duration = std::time::Duration::from_secs(5);

/// How long a hold waits before its next first-publish attempt after `failed` attempts that
/// published no checkpoint naming a supervisor identity: [`FIRST_PUBLISH_RETRY`], doubling
/// with each further such attempt, up to `cap`.
pub fn first_publish_retry(failed: u32, cap: std::time::Duration) -> std::time::Duration {
    let factor = 1u32
        .checked_shl(failed.saturating_sub(1))
        .unwrap_or(u32::MAX);
    FIRST_PUBLISH_RETRY.saturating_mul(factor).min(cap)
}

/// Publishes a checkpoint of the running hub for the current hold. The hold's first publish is
/// done (`pending` false) once a published checkpoint names a supervisor identity; until then
/// `failed` counts the attempts that did not.
pub async fn publish_for_hold(launch: &HubLaunch, pending: &mut bool, failed: &mut u32) {
    match publish_checkpoint_naming(launch).await {
        Ok((_, true)) => {
            *pending = false;
            *failed = 0;
        }
        Ok((id, false)) => {
            if *pending {
                *failed = failed.saturating_add(1);
                tracing::info!(checkpoint = %id, "supervisor checkpoint names no supervisor identity yet; publishing again");
            }
        }
        Err(error) => {
            if *pending {
                *failed = failed.saturating_add(1);
            }
            tracing::warn!(%error, "supervisor checkpoint was not published");
        }
    }
}

/// Whether a hub generation runs now. Waits out a promotion holding the slot (it imports a
/// pulled checkpoint first), so a first export never races that import.
pub async fn generation_running() -> bool {
    match supervisor_view() {
        Some((_, running)) => running.lock().await.is_some(),
        None => false,
    }
}

/// Every [`crate::supervisor_checkpoint::PUBLISH_EVERY`], and when the owner stops or resumes
/// everything, while this machine holds the lease:
/// a fresh checkpoint for the standbys, reported on the next renew. A leased hold also
/// publishes as soon as it starts, so a young holder's lease row carries a checkpoint, and
/// again ([`first_publish_retry`]) until one names its supervisor identity, so a standby can
/// learn it without waiting out the publish interval.
pub fn spawn_checkpoint_publisher() -> tokio::task::JoinHandle<()> {
    ferryx_foundation::task::spawn(async move {
        let mut ticks = tokio::time::interval(crate::supervisor_checkpoint::PUBLISH_EVERY);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticks.tick().await;
        // True until the current leased hold published a checkpoint naming its identity.
        let mut hold_unpublished = true;
        // Publish attempts of this hold that named no identity (or failed) while it was true.
        let mut unnamed_publishes = 0u32;
        let mut stops = ferryx_hub::supervisor::owner_commands::stop_changes();
        loop {
            // Armed before the handle is read, so a client installed from here on wakes the loop.
            let installed = LEASE_INSTALLED.notified();
            tokio::pin!(installed);
            installed.as_mut().enable();
            let handle = lease_handle();
            // Subscribed before the role is read, so a grant from here on wakes the loop.
            let mut roles = handle.as_ref().map(|handle| handle.subscribe());
            let leased_holder = handle
                .as_ref()
                .is_some_and(|handle| handle.current_fence() > 0 && handle.is_holder_now());
            if !leased_holder {
                hold_unpublished = true;
                unnamed_publishes = 0;
            } else if hold_unpublished && generation_running().await {
                if let Some(launch) = supervisor_launch() {
                    publish_for_hold(&launch, &mut hold_unpublished, &mut unnamed_publishes).await;
                }
            }
            let role_changed = async {
                let alive = match roles.as_mut() {
                    Some(roles) => roles.changed().await.is_ok(),
                    None => false,
                };
                if !alive {
                    // No client, or it ended: parked until a client (a rebind) is installed.
                    installed.as_mut().await;
                }
            };
            // Until this hold's first checkpoint naming its identity is out, the loop also
            // looks again soon (a promotion still importing, a supervisor not set up yet), and
            // a tick only wakes it: the publish at the loop top is the one export per wake.
            let first_pending = leased_holder && hold_unpublished;
            let first_retry = first_publish_retry(
                unnamed_publishes,
                crate::supervisor_checkpoint::PUBLISH_EVERY,
            );
            tokio::select! {
                _ = ticks.tick() => {
                    if first_pending {
                        continue;
                    }
                }
                // The owner's stop goes out at once, so a machine that takes over keeps it.
                _ = stops.changed() => {
                    if first_pending {
                        continue;
                    }
                }
                () = role_changed => continue,
                () = tokio::time::sleep(first_retry), if first_pending => continue,
            }
            let holder = lease_handle().is_some_and(|handle| handle.is_holder_now());
            let Some(launch) = supervisor_launch() else {
                continue;
            };
            if holder {
                publish_for_hold(&launch, &mut hold_unpublished, &mut unnamed_publishes).await;
            } else {
                pull_and_merge_definitions().await;
            }
        }
    })
}
