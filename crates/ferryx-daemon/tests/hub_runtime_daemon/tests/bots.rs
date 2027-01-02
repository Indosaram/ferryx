//! Bot management through the daemon's own request path (plan per-supervisor-lease todo 7).
use super::*;
use crate::daemon::supervisor_lease_client::{
    LeaseClientConfig, LeaseTransport, RecordedCheckpointSync,
};
use crate::daemon::supervisor_peer::PeerOrigin;
use crate::hub_runtime::bots::{set_test_env, TestEnv, TestRegistry};
use crate::paired_host::secure_http::HttpResponse;
use crate::remote::protocol::{
    SupervisorBotDelete, SupervisorBotOutcome, SupervisorBotRequest, SupervisorLeaseAcquire,
    SupervisorLeaseOutcome, SupervisorLeaseRelease, SupervisorLeaseRequest,
};
use crate::supervisor_checkpoint as cp;
use crate::supervisor_final_release as final_release;
use ferryx_hub::supervisor_home::{load_supervisors_in, save_supervisors_in, SupervisorId};
use relay_machine::{RelayMachine, ReleaseFault};
use rusqlite::OptionalExtension;
use std::sync::atomic::Ordering;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

mod relay_machine;
mod takeover;

fn bot(id: &str) -> SupervisorId {
    SupervisorId::parse(id).unwrap()
}

/// The bot whose hub `config` names, as `<home>/.ferryx/hubs/<id>/hub.sqlite`.
fn bot_of(config: &HubConfig) -> String {
    let path = config.database_path.as_deref().expect("a bot's database");
    let home = path.parent().and_then(std::path::Path::file_name);
    home.unwrap().to_string_lossy().into_owned()
}

/// A daemon hosting `home` with an open hub, whose account has the bots `home`, `work`
/// (held by `mach-b`) and `ops`.
struct Machine {
    home: tempfile::TempDir,
    server: Arc<DaemonServer>,
    relay: Arc<TestRegistry>,
    opened: Arc<parking_lot::Mutex<Vec<String>>>,
    previous: Option<HostedBot>,
    _launch: HubLaunch,
    _running: Arc<tokio::sync::Mutex<Option<Generation>>>,
    _hosted: tokio::sync::MutexGuard<'static, ()>,
}

type Opened = futures_util::future::BoxFuture<'static, Result<(), String>>;

/// Longest one step of these tests takes, on a loaded machine too: the daemon's own waits in a
/// switch add up to less than half of it.
const STEP_LIMIT: std::time::Duration = std::time::Duration::from_secs(120);

/// Awaits `step`, or fails naming it: a stuck step never blocks the whole test run.
async fn within<T>(name: &str, step: impl std::future::Future<Output = T>) -> T {
    match tokio::time::timeout(STEP_LIMIT, step).await {
        Ok(done) => done,
        Err(_) => panic!("stuck for {STEP_LIMIT:?}: {name}"),
    }
}

/// `hub stop`, which comes over the hub's control socket (unix only).
#[cfg(unix)]
async fn stop_hub() -> String {
    let stop = control_reply(Ok(ferryx_hub::control::ControlOp::Stop));
    within("the hub stops", stop).await
}

thread_local! {
    /// The relay grants the lease before the hub's start looks at it, whatever the scheduler does.
    static GRANT_FIRST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Opens the hub `config` names the way the daemon does (`open_booted`), with a real lease client
/// over `relay` and counted effects in place of Slack and the panes. `sync` reaches the other
/// machine of the account.
fn open_leased(
    config: HubConfig,
    relay: Arc<RelayMachine>,
    sync: Option<Arc<dyn RecordedCheckpointSync>>,
) -> Opened {
    Box::pin(async move {
        let hosted = hosted_state();
        let bot = hosted.bot().cloned().expect("a hub opens for a hosted bot");
        let control = Arc::new(ferryx_hub::agent_control::RecordingControl::default());
        let hub = Hub::open(config.clone(), control)
            .await
            .map_err(|error| error.to_string())?;
        let (launch, _) = test_launch(hub.pool.clone(), config, &CountingEffects::new());
        let launch = HubLaunch { hub, ..launch };
        let host = Arc::clone(&launch.server);
        let facts = BootLeaseFacts {
            enrolled: true,
            persisted: None,
            hosted,
        };
        let leased = bot.clone();
        let machine = relay.machine;
        open_booted(
            launch,
            &bot,
            facts,
            move || Some(Arc::clone(&relay)),
            move |relay, wanted, resumed| {
                let config = LeaseClientConfig {
                    resumed,
                    recorded_sync: sync.clone(),
                    ..LeaseClientConfig::system_for(machine, Some("acct".into()), leased.clone())
                };
                let host = Arc::clone(&host);
                async move {
                    let bound = bind_lease_client(config, relay, wanted, host).await;
                    if GRANT_FIRST.get() {
                        let mut roles = lease_handle().expect("a lease client").subscribe();
                        within("the relay grants", roles.wait_for(|role| role.runs_hub()))
                            .await
                            .unwrap();
                    }
                    bound
                }
            },
            |_, _| (),
        )
        .await;
        Ok(())
    })
}

/// A machine that hosts no bot yet on a real relay of an account with a second machine. No hub
/// database exists. Opening the hub of a bot named in `broken` fails.
struct Leased {
    machine: Machine,
    relay: Arc<RelayMachine>,
    other: Arc<RelayMachine>,
    broken: Arc<parking_lot::Mutex<Option<String>>>,
    _account: tempfile::TempDir,
}

impl Leased {
    async fn start() -> Self {
        let machine = Machine::opening().await;
        let account = tempfile::tempdir().unwrap();
        let [relay, other] = RelayMachine::pair(account.path());
        let data = machine.home.path().join("data");
        crate::remote::auth::TEST_REMOTE_DIR.with(|dir| *dir.borrow_mut() = Some(data));
        let broken: Arc<parking_lot::Mutex<Option<String>>> = Default::default();
        let (opening, unopened) = (Arc::clone(&relay), Arc::clone(&broken));
        set_test_env(Some(TestEnv {
            home: machine.home.path().to_owned(),
            relay: Some(relay.clone()),
            open: Arc::new(move |config| {
                if unopened.lock().as_deref() == Some(bot_of(&config).as_str()) {
                    return Box::pin(async { Err("the database is locked".to_owned()) });
                }
                open_leased(config, Arc::clone(&opening), None)
            }),
            peer: None,
        }));
        machine.ask(json!({"action": "unhost"})).await.unwrap();
        Self {
            machine,
            relay,
            other,
            broken,
            _account: account,
        }
    }

    async fn ask(&self, request: Value) -> Result<Value, (String, String)> {
        self.machine.ask(request).await
    }

    async fn create(&self, name: &str) {
        let created = self.ask(json!({"action": "create", "name": name})).await;
        assert_eq!(created.unwrap()["bot"]["supervisorId"], name);
    }

    /// Hosts `id` and returns how it stands once its takeover ended. The daemon itself answers
    /// after 15 s that a slower one still runs; asking again then changes nothing.
    async fn host(&self, id: &str) -> Result<Value, (String, String)> {
        let request = json!({"action": "host", "supervisorId": id});
        let mut hosted = self.ask(request.clone()).await?;
        if hosted["reason"]["code"] == "SUPERVISOR_HUB_STARTING" {
            let mut followed = lease_followed().subscribe();
            within(
                "the takeover ends",
                followed.wait_for(|followed| followed.is_some()),
            )
            .await
            .unwrap();
            let mut now = self.ask(request).await?;
            for key in ["holder", "stopped", "reason"] {
                hosted[key] = now[key].take();
            }
        }
        Ok(hosted)
    }

    async fn listed(&self, id: &str) -> Value {
        let list = self.ask(json!({"action": "list"})).await.unwrap();
        let bots = list["bots"].as_array().unwrap();
        let bot = bots.iter().find(|bot| bot["supervisorId"] == id);
        bot.expect("the bot is listed").clone()
    }

    /// The other machine of the account asks the relay to delete `id`; the refusal's code.
    async fn delete_elsewhere(&self, id: &str) -> Result<(), String> {
        let request = SupervisorBotRequest::SupervisorBotDelete(SupervisorBotDelete {
            request_id: "delete".into(),
            supervisor_id: id.into(),
        });
        let ack = self.other.bot_call(request).await.unwrap();
        match ack.outcome {
            SupervisorBotOutcome::Ok => Ok(()),
            _ => Err(ack.reason_code.unwrap()),
        }
    }
}

impl Drop for Leased {
    fn drop(&mut self) {
        TAKEOVER_STOP.with(|stop| *stop.borrow_mut() = None);
        GRANT_FIRST.set(false);
        BOOT_TASKS.abort_all();
        LEASE_CLIENT.abort_all();
        slot_set(&LEASE_HANDLE, None);
        install_lease_stop(None);
        crate::agent_control::fence::install_source(None);
        crate::supervisor_checkpoint::shared().reset_for_bot();
        crate::remote::auth::TEST_REMOTE_DIR.with(|dir| *dir.borrow_mut() = None);
    }
}

/// From a home without any hub database: hosting a new bot starts its hub, so the list right
/// after names this machine as its holder.
#[tokio::test]
async fn hosting_a_new_bot_starts_its_hub_and_takes_the_lease() {
    let leased = Leased::start().await;
    leased.create("work").await;
    assert_eq!(leased.listed("work").await["state"], "free");
    let hosted = leased.host("work").await.unwrap();
    assert_eq!(hosted["stopped"], false);
    assert_eq!(hosted["holder"]["machineId"], "owned-machine");
    let work = leased.listed("work").await;
    assert_eq!(work["state"], "held");
    assert_eq!(work["holder"]["machineId"], "owned-machine");
    assert_eq!(work["hostedBy"], json!(["owned-machine"]));
    let database = leased
        .machine
        .home
        .path()
        .join(".ferryx/hubs/work/hub.sqlite");
    assert!(!stored_stop(&database, &bot("work")).await);

    // A refused host leaves the relay's record of what stays hosted here.
    assert_eq!(
        leased.host("gone").await.unwrap_err().0,
        "SUPERVISOR_UNKNOWN"
    );
    let hosted_by = leased.listed("work").await["hostedBy"].clone();
    assert_eq!(hosted_by, json!(["owned-machine"]));
}

/// The old bot's lease is released while its lease client still runs, with the final checkpoint,
/// and the new bot starts without any checkpoint of the old one.
#[tokio::test]
async fn a_switch_releases_the_old_bots_lease_with_its_final_checkpoint() {
    let leased = Leased::start().await;
    leased.create("home").await;
    leased.create("work").await;
    leased.host("home").await.unwrap();
    let fence = lease_handle().expect("a lease client").current_fence();
    assert_ne!(fence, 0);
    assert!(leased.relay.released.lock().is_empty());

    let hosted = leased.host("work").await.unwrap();
    assert_eq!(hosted["holder"]["machineId"], "owned-machine");
    let released = leased.relay.released.lock().clone();
    assert_eq!(released.len(), 1, "{released:?}");
    assert_eq!(released[0].supervisor_id.as_deref(), Some("home"));
    assert_eq!(released[0].fence, fence);
    let dir = crate::supervisor_checkpoint::checkpoint_dir_for(&bot("home")).unwrap();
    let newest = crate::supervisor_checkpoint::CheckpointStore::new(dir).newest();
    let newest = newest.expect("the switch exported a final checkpoint").id;
    assert_eq!(released[0].checkpoint_id.as_deref(), Some(newest.as_str()));
    let state = crate::supervisor_checkpoint::shared();
    assert_eq!(state.published(), None, "the new bot published nothing");
    assert_eq!(state.local(), None);
    assert_eq!(leased.listed("home").await["state"], "free");
}

/// A cron run of the hub of `home`, recorded as running; it ends only when its hub ends it.
fn running_cron_job(database: &std::path::Path) -> tokio::sync::oneshot::Receiver<()> {
    rusqlite::Connection::open(database)
        .unwrap()
        .execute(
            "INSERT INTO cron_runs(id, job_id, status, started_at, output, owner_pid) VALUES('r','j','running','2026-12-24T00:00:00Z','',?1)",
            [i64::from(std::process::id())],
        )
        .unwrap();
    // As the daemon's cron start does; these hubs only count theirs.
    cron_runs().open();
    // Dropped with the run, which would otherwise wait for ever.
    let (held, dropped) = tokio::sync::oneshot::channel::<()>();
    cron_runs().start(|ended| async move {
        let _held = held;
        ended.wait().await;
    });
    dropped
}

async fn ended_and_recorded(
    dropped: tokio::sync::oneshot::Receiver<()>,
    database: &std::path::Path,
) {
    within("the run ends", dropped).await.unwrap_err();
    let row: (String, Option<String>) = rusqlite::Connection::open(database)
        .unwrap()
        .query_row(
            "SELECT status, error FROM cron_runs WHERE id = 'r'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let interrupted = ferryx_hub::schedule::INTERRUPTED_ERROR.to_owned();
    assert_eq!(row, ("failed".to_owned(), Some(interrupted)));
}

/// A cron run still going when the machine switches ends with the old bot's hub, and that bot's
/// database says so.
#[tokio::test]
async fn a_switch_ends_and_records_a_running_cron_job() {
    let leased = Leased::start().await;
    leased.create("home").await;
    leased.create("work").await;
    leased.host("home").await.unwrap();
    let home = leased.machine.home.path();
    let database = home.join(".ferryx/hubs/home/hub.sqlite");
    let dropped = running_cron_job(&database);
    leased.host("work").await.unwrap();
    ended_and_recorded(dropped, &database).await;
}

/// `hub stop` closes the hub's database, so a running cron job ends and is recorded before that.
#[cfg(unix)]
#[tokio::test]
async fn a_stop_that_parks_the_hub_ends_and_records_a_running_cron_job() {
    let leased = Leased::start().await;
    leased.create("home").await;
    leased.host("home").await.unwrap();
    let home = leased.machine.home.path();
    let database = home.join(".ferryx/hubs/home/hub.sqlite");
    let dropped = running_cron_job(&database);
    assert!(stop_hub().await.contains("\"ok\""));
    assert!(hub_parked());
    ended_and_recorded(dropped, &database).await;
}

/// On an enrolled machine, which may follow another holder, a stopped hub stays open, so a running
/// cron job goes on and can still be recorded. It ends once the bot leaves this machine.
#[cfg(unix)]
#[tokio::test]
async fn a_stop_that_keeps_the_hub_open_leaves_a_running_cron_job_alone() {
    use crate::account::enroll_client::{AccountEnrollmentRecord, ACCOUNT_ENROLLMENT_FILE};
    let leased = Leased::start().await;
    leased.create("home").await;
    leased.host("home").await.unwrap();
    let home = leased.machine.home.path();
    let enrolled = AccountEnrollmentRecord {
        account_id: "acct".into(),
        machine_record_id: "record".into(),
        account_origin: "https://account.test".into(),
        relay_origin: "https://relay.test".into(),
        enrollment_epoch: "1".into(),
        enrolled_at: 1,
        device_key_omitted: false,
    };
    let record = home.join("data").join(ACCOUNT_ENROLLMENT_FILE);
    crate::remote::auth::write_private_json(&record, &enrolled).unwrap();
    let database = home.join(".ferryx/hubs/home/hub.sqlite");
    let mut dropped = running_cron_job(&database);
    assert!(stop_hub().await.contains("\"ok\""));
    assert!(!hub_parked());
    assert_eq!(
        dropped.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    );
    leased.ask(json!({"action": "unhost"})).await.unwrap();
    ended_and_recorded(dropped, &database).await;
}

/// A new bot whose hub does not open gives the old one back, which takes its lease again.
#[tokio::test]
async fn a_rolled_back_switch_takes_the_previous_bots_lease_again() {
    let leased = Leased::start().await;
    leased.create("home").await;
    leased.create("work").await;
    leased.host("home").await.unwrap();
    *leased.broken.lock() = Some("work".to_owned());
    let refused = leased.host("work").await.unwrap_err();
    assert_eq!(refused.0, "SUPERVISOR_SWITCH_FAILED");
    assert_eq!(leased.relay.released.lock().len(), 1);
    assert_eq!(leased.machine.hosted().as_deref(), Some("home"));
    let home = leased.listed("home").await;
    assert_eq!(home["state"], "held");
    assert_eq!(home["holder"]["machineId"], "owned-machine");
    // What the relay heard last is the bot that came back.
    assert_eq!(leased.listed("work").await["hostedBy"], json!([]));
    assert_eq!(
        leased.delete_elsewhere("home").await.unwrap_err(),
        "SUPERVISOR_HOSTED"
    );
}

/// D3: a bot whose hub its host stopped holds no lease, and is still not deleted from another
/// machine before the host gives it up. The owner's stop stands when it is hosted again.
#[cfg(unix)]
#[tokio::test]
async fn a_bot_hosted_with_a_stopped_hub_is_deleted_only_after_unhost() {
    let leased = Leased::start().await;
    leased.create("work").await;
    leased.host("work").await.unwrap();
    let stopped = stop_hub().await;
    assert!(stopped.contains("ok"), "{stopped}");
    let work = leased.listed("work").await;
    assert_eq!(work["holder"], Value::Null);
    assert_eq!(work["state"], "hosted");
    assert_eq!(
        leased.delete_elsewhere("work").await.unwrap_err(),
        "SUPERVISOR_HOSTED"
    );

    leased.ask(json!({"action": "unhost"})).await.unwrap();
    let hosted = leased.host("work").await.unwrap();
    assert_eq!(hosted["stopped"], true, "the owner's stop stands");
    assert_eq!(hosted["holder"], Value::Null);
    leased.ask(json!({"action": "unhost"})).await.unwrap();
    leased.delete_elsewhere("work").await.unwrap();
}

/// A release-to whose target does not say it opens this hub is refused before anything moves.
#[tokio::test]
async fn a_release_to_an_older_build_leaves_the_hub_running_and_the_lease_held() {
    use crate::remote::auth::{DeviceAccessScope, DevicePermission};
    use tower::ServiceExt;
    let leased = Leased::start().await;
    leased.create("work").await;
    leased.host("work").await.unwrap();
    let fence = lease_handle().expect("a lease client").current_fence();
    let state = leased.machine.server.remote_state();
    let grant = "peer-grant-second-machine";
    let peer = Some("second-machine".to_owned());
    state
        .auth_manager
        .register_account_machine_capability(
            grant,
            DevicePermission::Control,
            DeviceAccessScope::Machine,
            None,
            peer,
        )
        .unwrap();
    let (token, _) = state
        .auth_manager
        .exchange_pairing_code_with_installation(grant, "B", Some("second-machine"))
        .unwrap();

    let request = axum::http::Request::post("/api/v1/supervisor/release-to?supervisorId=work")
        .header("host", "127.0.0.1")
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(axum::body::Body::from(
            r#"{"targetMachineId":"second-machine"}"#,
        ))
        .unwrap();
    let router = crate::remote::server::create_remote_router(Arc::clone(state));
    let response = within("release-to answers", router.oneshot(request))
        .await
        .unwrap();

    assert_eq!(response.status().as_u16(), 409);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["error"]["code"], "SUPERVISOR_PEER_TOO_OLD", "{body}");
    assert!(leased.relay.released.lock().is_empty());
    assert_eq!(
        lease_handle().expect("a lease client").current_fence(),
        fence
    );
    let work = leased.listed("work").await;
    assert_eq!(work["state"], "held");
    assert_eq!(work["holder"]["machineId"], "owned-machine");
    assert!(!stored_stop(&work_database(leased.machine.home.path()), &bot("work")).await);
}

/// Machine A of the account ("owned-machine") as machine B reaches it over the paired channel once
/// this process stands in for B: A's checkpoint route answers from A's own store.
struct FirstMachine {
    server: Arc<DaemonServer>,
    /// B as A's gateway knows it: a machine the account vouched for.
    caller: crate::remote::auth::DeviceInfo,
    relay: Arc<RelayMachine>,
    data: std::path::PathBuf,
    /// What A hosts by now.
    hosted: HostedBot,
    /// The lease A holds of `work`, which it releases when B moves the bot.
    fence: Option<u64>,
    offline: bool,
}

impl FirstMachine {
    fn store(&self) -> cp::CheckpointStore {
        cp::CheckpointStore::new(self.data.join(cp::checkpoint_dir_name(&bot("work"))))
    }

    /// The answer of A's checkpoint route about `work` to `caller`.
    async fn serve(&self, caller: &crate::remote::auth::DeviceInfo) -> HttpResponse {
        let response = crate::remote::server::supervisor_api::checkpoint_answer(
            self.server.remote_state(),
            caller,
            Some("work"),
            &self.hosted,
            |bot| Some(self.data.join(cp::checkpoint_dir_name(bot))),
        )
        .await;
        let status = response.status().as_u16();
        let id = response.headers().get(cp::CHECKPOINT_ID_HEADER);
        let headers = id
            .map(|id| {
                let id = id.to_str().unwrap().to_owned();
                (cp::CHECKPOINT_ID_HEADER.to_owned(), id)
            })
            .into_iter()
            .collect();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec();
        HttpResponse {
            status,
            headers,
            body,
        }
    }
}

#[async_trait]
impl cp::MovePeer for FirstMachine {
    async fn release_to(
        &self,
        holder: &str,
        _target: &str,
    ) -> Result<Option<String>, cp::MoveError> {
        assert_eq!(holder, "owned-machine");
        let last = self.store().newest().expect("A published").id;
        let release = SupervisorLeaseRequest::SupervisorLeaseRelease(SupervisorLeaseRelease {
            request_id: "release".into(),
            supervisor_id: Some("work".into()),
            fence: self.fence.expect("A holds the lease"),
            checkpoint_id: Some(last.clone()),
            reserved_for: Some("second-machine".into()),
        });
        let ack = self.relay.call(release).await.unwrap();
        assert_eq!(ack.outcome, SupervisorLeaseOutcome::Released);
        Ok(Some(last))
    }

    async fn fetch(&self, holder: &str) -> Result<(String, Vec<u8>), cp::MoveError> {
        assert_eq!(holder, "owned-machine", "only the machine the lease names");
        if self.offline {
            return Err(cp::MoveError::new(503, cp::HOLDER_UNREACHABLE, "offline"));
        }
        let served = self.serve(&self.caller).await;
        if served.status != 200 {
            let refused: Value = serde_json::from_slice(&served.body).unwrap();
            let code = refused["error"]["code"].as_str().unwrap();
            return Err(cp::MoveError::new(served.status, code, refused.to_string()));
        }
        let id = served.header(cp::CHECKPOINT_ID_HEADER).unwrap().to_owned();
        Ok((id, served.body))
    }
}

/// B paired to A by the ordinary account pairing, which A's gateway knows without the account's
/// machine mark. A grant B redeems itself carries the mark.
struct OrdinaryPairing {
    a: FirstMachine,
    ordinary: crate::remote::auth::DeviceInfo,
    link: holder_link::HolderLink,
    hosts: Arc<holder_link::tests::FakeHosts>,
    account: holder_link::tests::FakeAccount,
}

impl OrdinaryPairing {
    fn to(a: FirstMachine, signed_in: bool) -> Self {
        use crate::remote::auth::{DeviceAccessScope, DevicePermission};
        let auth = &a.server.remote_state().auth_manager;
        let grant = "ordinary-grant-second-machine";
        auth.register_scoped_pairing_capability_with_attach(
            grant,
            DevicePermission::Control,
            DeviceAccessScope::Machine,
            None,
        )
        .unwrap();
        let (_, ordinary) = auth
            .exchange_pairing_code_with_installation(grant, "B", Some("second-machine"))
            .unwrap();
        assert_eq!(ordinary.account_machine_id, None);
        let hosts = holder_link::tests::FakeHosts::default();
        hosts.hosts.lock().push(holder_link::tests::host(
            "owned-machine",
            crate::paired_host::inventory::AuthStatus::Paired,
        ));
        Self {
            a,
            ordinary,
            link: holder_link::HolderLink::new(),
            hosts: Arc::new(hosts),
            account: holder_link::tests::FakeAccount {
                session: signed_in,
                grants: Default::default(),
            },
        }
    }
}

#[async_trait]
impl crate::supervisor_move::SecureChannel for OrdinaryPairing {
    async fn request(
        &self,
        machine_id: &str,
        method: &str,
        path: &str,
        _body: Option<&[u8]>,
        _limit: usize,
    ) -> Result<HttpResponse, crate::paired_host::client::ClientError> {
        assert_eq!(machine_id, "owned-machine");
        if path == "/api/v1/capabilities" {
            let bots = ferryx_agent_control_proto::fence::SUPERVISOR_BOTS_CAPABILITY;
            return Ok(HttpResponse {
                status: 200,
                headers: Vec::new(),
                body: json!({ "capabilities": [bots] }).to_string().into_bytes(),
            });
        }
        assert_eq!(
            (method, path),
            ("GET", "/api/v1/supervisor/checkpoint?supervisorId=work")
        );
        let caller = if self.hosts.redeemed.lock().is_empty() {
            &self.ordinary
        } else {
            &self.a.caller
        };
        Ok(self.a.serve(caller).await)
    }
}

#[async_trait]
impl cp::MovePeer for OrdinaryPairing {
    async fn release_to(&self, _: &str, _: &str) -> Result<Option<String>, cp::MoveError> {
        unreachable!("nothing is moved here")
    }

    async fn fetch(&self, holder: &str) -> Result<(String, Vec<u8>), cp::MoveError> {
        crate::supervisor_move::fetch_recorded_over(
            &self.link,
            self.hosts.as_ref(),
            &self.account,
            self,
            bot("work"),
            holder,
        )
        .await
    }
}

/// B's pull of a free lease's checkpoint, through the production pull and store.
struct PullFrom(Arc<dyn cp::MovePeer>);

#[async_trait]
impl RecordedCheckpointSync for PullFrom {
    async fn sync(
        &self,
        recorded: &str,
        holder: Option<String>,
        _peers: Vec<String>,
        me: &str,
    ) -> Option<cp::StoredCheckpoint> {
        let store = cp::CheckpointStore::new(cp::checkpoint_dir_for(&bot("work")).unwrap());
        let sources: Vec<String> = holder.into_iter().collect();
        cp::pull_recorded_from(self.0.as_ref(), &store, &sources, me, recorded, 1).await
    }
}

/// The account's machines by what is on their disks: each serves its newest checkpoint of `work`.
struct Disks(Vec<(&'static str, std::path::PathBuf)>);

#[async_trait]
impl cp::MovePeer for Disks {
    async fn release_to(&self, _: &str, _: &str) -> Result<Option<String>, cp::MoveError> {
        unreachable!("nothing is moved here")
    }

    async fn fetch(&self, holder: &str) -> Result<(String, Vec<u8>), cp::MoveError> {
        let home = self.0.iter().find(|(machine, _)| *machine == holder);
        let (_, home) = home.expect("a machine of the account");
        let dir = home
            .join("data")
            .join(cp::checkpoint_dir_name(&bot("work")));
        let store = cp::CheckpointStore::new(dir);
        let id = store.newest().expect("a checkpoint of work").id;
        let bytes = std::fs::read(store.path_of(&id)).unwrap();
        Ok((id, bytes))
    }
}

fn work_database(home: &std::path::Path) -> std::path::PathBuf {
    home.join(".ferryx/hubs/work/hub.sqlite")
}

/// Writes what only A's hub database has.
fn mark_as_a(database: &std::path::Path) {
    mark_as(database, "machine A");
}

/// Writes `who` as the machine that ran the bot last.
fn mark_as(database: &std::path::Path, who: &str) {
    let conn = rusqlite::Connection::open(database).unwrap();
    conn.busy_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    conn.execute(
        "INSERT OR REPLACE INTO hub_meta(key, value) VALUES('ran_on', ?1)",
        [who],
    )
    .unwrap();
}

impl Leased {
    /// A creates and hosts `work`, whose hub writes something only A has.
    async fn run_work_on_a(&self) {
        self.create("work").await;
        self.host("work").await.unwrap();
        mark_as_a(
            &self
                .machine
                .home
                .path()
                .join(".ferryx/hubs/work/hub.sqlite"),
        );
    }

    /// A as it is now, for B to reach.
    fn first_machine(&self) -> FirstMachine {
        use crate::remote::auth::{DeviceAccessScope, DevicePermission};
        let server = Arc::clone(&self.machine.server);
        let auth = &server.remote_state().auth_manager;
        let grant = "peer-grant-second-machine";
        let peer = Some("second-machine".to_owned());
        auth.register_account_machine_capability(
            grant,
            DevicePermission::Control,
            DeviceAccessScope::Machine,
            None,
            peer,
        )
        .unwrap();
        let (_, caller) = auth
            .exchange_pairing_code_with_installation(grant, "B", Some("second-machine"))
            .unwrap();
        FirstMachine {
            caller,
            relay: Arc::clone(&self.relay),
            data: self.machine.home.path().join("data"),
            hosted: hosted_state(),
            fence: None,
            offline: false,
            server,
        }
    }

    /// A takes `work`'s lease again on the relay, recording its last checkpoint.
    async fn hold_on_a(&self, a: &mut FirstMachine) {
        let acquire = SupervisorLeaseRequest::SupervisorLeaseAcquire(SupervisorLeaseAcquire {
            request_id: "acquire".into(),
            supervisor_id: Some("work".into()),
            checkpoint_id: Some(a.store().newest().unwrap().id),
            force: false,
        });
        let ack = self.relay.call(acquire).await.unwrap();
        assert_eq!(ack.outcome, SupervisorLeaseOutcome::Granted);
        a.fence = ack.fence;
    }

    /// From here on this process is machine B ("second-machine"), with its own home and data, and
    /// reaches `a`. Returns B's home.
    async fn become_b(&self, a: FirstMachine) -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        self.become_machine(&self.other, home.path(), Arc::new(a))
            .await;
        home
    }

    /// From here on this process is the machine `relay` speaks for, with `home` as its disk, and
    /// reaches the others through `peer`. What it hosted before is given up first.
    async fn become_machine(
        &self,
        relay: &Arc<RelayMachine>,
        home: &std::path::Path,
        peer: Arc<dyn cp::MovePeer>,
    ) {
        let left = self.ask(json!({"action": "unhost"})).await.unwrap();
        self.handed_on(&left).await;
        let data = home.join("data");
        crate::remote::auth::TEST_REMOTE_DIR.with(|dir| *dir.borrow_mut() = Some(data));
        let (session, pulls) = (Arc::clone(relay), Arc::clone(&peer));
        set_test_env(Some(TestEnv {
            home: home.to_owned(),
            relay: Some(session.clone()),
            open: Arc::new(move |config| {
                let sync = Arc::new(PullFrom(Arc::clone(&pulls)));
                open_leased(config, Arc::clone(&session), Some(sync))
            }),
            peer: Some(peer),
        }));
    }

    async fn move_here(&self, id: &str) -> Result<Value, (String, String)> {
        self.ask(json!({"action": "move", "supervisorId": id, "to": "local"}))
            .await
    }
}

/// Whether B's hub database of `work` is A's.
fn has_as_state(home: &tempfile::TempDir) -> bool {
    ran_on(home.path()).as_deref() == Some("machine A")
}

/// The machine whose state the hub database of `work` under `home` continues ([`mark_as`]).
fn ran_on(home: &std::path::Path) -> Option<String> {
    let conn = rusqlite::Connection::open(work_database(home)).unwrap();
    conn.busy_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    conn.query_row(
        "SELECT value FROM hub_meta WHERE key = 'ran_on'",
        [],
        |row| row.get(0),
    )
    .optional()
    .unwrap()
}

/// B runs `work` with A's state, and says so.
async fn assert_runs_on_b(leased: &Leased, answer: &Value, home: &tempfile::TempDir) {
    assert_eq!(answer["hostedBot"], "work", "{answer}");
    assert_eq!(answer["holder"]["machineId"], "second-machine", "{answer}");
    assert_eq!(answer["stopped"], false, "{answer}");
    assert_eq!(answer["reason"], Value::Null, "{answer}");
    let (_, running) = supervisor_view().expect("B's hub is open");
    assert!(running.lock().await.is_some(), "B's hub runs");
    assert!(has_as_state(home), "B continues A's state");
    let work = leased.listed("work").await;
    assert_eq!(work["holder"]["machineId"], "second-machine");
}

/// A gives `work` up by an `unhost`: B hosts it, pulls A's final checkpoint although A no longer
/// hosts the bot, and runs it. The archive names an `omo` conversation, so this passes only as a
/// hand-off.
#[tokio::test]
async fn a_bot_unhosted_on_one_machine_is_hosted_on_another_with_its_state() {
    let leased = Leased::start().await;
    leased.run_work_on_a().await;
    leased.ask(json!({"action": "unhost"})).await.unwrap();
    let a = leased.first_machine();
    let archive = a.store().path_of(&a.store().newest().unwrap().id);
    let manifest = ferryx_hub::checkpoint::peek_manifest(&archive)
        .unwrap()
        .unwrap();
    assert_eq!(manifest.provider.unwrap().id, "omo");
    assert_eq!(a.hosted, HostedBot::Unhosted);
    let home = leased.become_b(a).await;

    let hosted = leased.host("work").await.unwrap();
    assert_runs_on_b(&leased, &hosted, &home).await;
}

/// A gave the bot up while the relay could not hear it, and B, which the ordinary account pairing
/// paired to A, takes it: A refuses B's grant once, B redeems one the account vouches for, and the
/// same `host` ends with B running A's state.
#[tokio::test]
async fn a_machine_of_the_account_gets_a_bot_over_its_ordinary_pairing() {
    let leased = Leased::start().await;
    leased.unhost_unheard(Missed::Offline).await;
    leased.relay_is_back().await;
    let peer = OrdinaryPairing::to(leased.first_machine(), true);
    let hosts = Arc::clone(&peer.hosts);
    let home = tempfile::tempdir().unwrap();
    leased
        .become_machine(&leased.other, home.path(), Arc::new(peer))
        .await;

    let hosted = leased.host("work").await.unwrap();
    assert_runs_on_b(&leased, &hosted, &home).await;
    assert_eq!(*hosts.redeemed.lock(), ["owned-machine"], "one repair");
}

/// The same pairing on a machine without an account session: nothing is served, and the answer
/// names the missing sign-in, not an unreachable machine.
#[tokio::test]
async fn a_bot_refused_over_an_ordinary_pairing_says_to_sign_in() {
    let leased = Leased::start().await;
    leased.run_work_on_a().await;
    leased.ask(json!({"action": "unhost"})).await.unwrap();
    let peer = OrdinaryPairing::to(leased.first_machine(), false);
    let home = tempfile::tempdir().unwrap();
    leased
        .become_machine(&leased.other, home.path(), Arc::new(peer))
        .await;

    let hosted = leased.host("work").await.unwrap();
    assert_eq!(hosted["holder"], Value::Null, "{hosted}");
    assert_eq!(hosted["reason"]["code"], "CHECKPOINT_MISSING", "{hosted}");
    let message = hosted["reason"]["message"].as_str().unwrap();
    assert!(message.contains("ferryx account login"), "{message}");
    assert!(!message.contains("start Ferryx there"), "{message}");
}

/// The other machine of the account runs another bot. Whether it speaks the lease protocol is
/// about the machine: status here warns while it was never heard, and not once it held a lease
/// of any bot.
#[tokio::test]
async fn a_machine_that_runs_another_bot_is_not_reported_without_lease_support() {
    let leased = Leased::start().await;
    leased.create("work").await;
    leased.host("work").await.unwrap();
    let warned = crate::hub_runtime::lease::live_lease(None).await;
    assert_eq!(warned.machines_without_lease, ["1 unpaired machine"]);

    let acquire = SupervisorLeaseRequest::SupervisorLeaseAcquire(SupervisorLeaseAcquire {
        request_id: "acquire".into(),
        supervisor_id: None,
        checkpoint_id: None,
        force: false,
    });
    let ack = leased.other.call(acquire).await.unwrap();
    assert_eq!(ack.outcome, SupervisorLeaseOutcome::Granted);
    leased.ask(json!({"action": "unhost"})).await.unwrap();
    leased.host("work").await.unwrap();

    let quiet = crate::hub_runtime::lease::live_lease(None).await;
    assert_eq!(quiet.machines_without_lease, Vec::<String>::new());
}

#[tokio::test]
async fn a_bot_whose_machine_hosts_another_one_is_hosted_elsewhere_with_its_state() {
    let leased = Leased::start().await;
    leased.run_work_on_a().await;
    leased.create("ops").await;
    leased.host("ops").await.unwrap();
    let a = leased.first_machine();
    assert_eq!(a.hosted, HostedBot::Bot(bot("ops")));
    let home = leased.become_b(a).await;

    let hosted = leased.host("work").await.unwrap();
    assert_runs_on_b(&leased, &hosted, &home).await;
}

/// B already has A's final checkpoint, so the relay grants its very first acquire: the import is
/// still known to be a hand-off.
#[tokio::test]
async fn a_checkpoint_pulled_before_hosting_is_still_a_hand_off() {
    let leased = Leased::start().await;
    leased.run_work_on_a().await;
    leased.ask(json!({"action": "unhost"})).await.unwrap();
    let mut a = leased.first_machine();
    a.offline = true;
    let last = a.store().newest().unwrap().id;
    let bytes = std::fs::read(a.store().path_of(&last)).unwrap();
    let home = leased.become_b(a).await;
    cp::CheckpointStore::new(cp::checkpoint_dir_for(&bot("work")).unwrap())
        .save(&last, &bytes, 1, true)
        .unwrap();

    let hosted = leased.host("work").await.unwrap();
    assert_runs_on_b(&leased, &hosted, &home).await;
}

/// A is off: B hosts the bot but gets no lease, and the answer says where the state is and what to
/// do.
#[tokio::test]
async fn hosting_a_bot_whose_last_machine_is_offline_says_what_to_do() {
    let leased = Leased::start().await;
    leased.run_work_on_a().await;
    leased.ask(json!({"action": "unhost"})).await.unwrap();
    let mut a = leased.first_machine();
    a.offline = true;
    let _home = leased.become_b(a).await;

    let hosted = leased.host("work").await.unwrap();
    assert_eq!(hosted["changed"], true, "{hosted}");
    assert_eq!(hosted["holder"], Value::Null, "{hosted}");
    assert_eq!(hosted["reason"]["code"], "CHECKPOINT_MISSING", "{hosted}");
    let message = hosted["reason"]["message"].as_str().unwrap();
    assert!(message.contains("start Ferryx there"), "{message}");
    assert!(message.contains("--force --confirm"), "{message}");
    assert!(message.contains("starts the bot empty"), "{message}");
}

/// How the relay misses A's final release of `work`.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Missed {
    /// The relay session is closed before the unhost.
    Offline,
    /// The same, and the lease lapsed before the session is back.
    OfflineUntilLapsed,
    /// The link drops during the switch: the request itself fails.
    LinkDropped,
    AnswerLost,
    /// The switch stops waiting for the release.
    Unanswered,
}

impl Leased {
    /// A runs `work` with an earlier final checkpoint on record, writes more, and gives it up
    /// while the relay misses the release.
    async fn unhost_unheard(&self, missed: Missed) {
        self.create("work").await;
        self.host("work").await.unwrap();
        self.ask(json!({"action": "unhost"})).await.unwrap();
        self.host("work").await.unwrap();
        mark_as_a(
            &self
                .machine
                .home
                .path()
                .join(".ferryx/hubs/work/hub.sqlite"),
        );
        match missed {
            Missed::Offline | Missed::OfflineUntilLapsed => self.relay.connect(false),
            Missed::LinkDropped => self.relay.down.store(true, Ordering::SeqCst),
            Missed::AnswerLost => *self.relay.release_fault.lock() = Some(ReleaseFault::AnswerLost),
            Missed::Unanswered => *self.relay.release_fault.lock() = Some(ReleaseFault::Unanswered),
        }
        let left = self.ask(json!({"action": "unhost"})).await.unwrap();
        assert_eq!(left["changed"], true, "{missed:?} {left}");
        assert_eq!(
            left["handover"]["code"], "HANDOVER_PENDING",
            "{missed:?} {left}"
        );
        assert!(final_release::kept(&bot("work")).await.unwrap().is_some());
    }

    /// A switch waits 2 s for the relay to answer the old bot's release. A slower answer leaves the
    /// release kept (`answer` says so), and the daemon's follower, which no test daemon runs by
    /// itself, sends it: this returns once the relay answered that.
    async fn handed_on(&self, answer: &Value) {
        let handover = &answer["handover"];
        if handover["code"] != "HANDOVER_PENDING" {
            return;
        }
        let left = bot(handover["supervisorId"].as_str().unwrap());
        let forgotten = final_release::FORGOTTEN.with(Arc::clone);
        let state = Arc::clone(self.machine.server.remote_state());
        let follower = tokio::spawn(crate::hub_runtime::bots::follow_hosting(state));
        // An earlier drop may have left its signal behind, so the file decides.
        let sent = async {
            while final_release::kept(&left).await != Ok(None) {
                forgotten.notified().await;
            }
        };
        within(&format!("the kept release is answered: {answer}"), sent).await;
        follower.abort();
    }

    /// The relay answers again, and a daemon that knows only what is on disk runs one session.
    async fn relay_is_back(&self) {
        *self.relay.release_fault.lock() = None;
        self.relay.connect(true);
        let mut hosting = self.relay.hosting();
        hosting.mark_unchanged();
        let state = Arc::clone(self.machine.server.remote_state());
        let follower = tokio::spawn(crate::hub_runtime::bots::follow_hosting(state));
        // The session's report follows the kept releases.
        let limit = std::time::Duration::from_secs(20);
        tokio::time::timeout(limit, hosting.changed())
            .await
            .expect("the session's report arrives")
            .unwrap();
        follower.abort();
    }
}

/// However the relay missed A's final release, A sends it again and B then runs the bot with what
/// A wrote last.
#[tokio::test]
async fn a_final_release_the_relay_missed_is_sent_when_it_answers_again() {
    use crate::account::supervisor_lease::{GRACE_SECS, TTL_SECS};
    for missed in [
        Missed::Offline,
        Missed::OfflineUntilLapsed,
        Missed::LinkDropped,
        Missed::AnswerLost,
        Missed::Unanswered,
    ] {
        let leased = Leased::start().await;
        leased.unhost_unheard(missed).await;
        if missed == Missed::OfflineUntilLapsed {
            for machine in [&leased.relay, &leased.other] {
                machine
                    .ahead
                    .store(TTL_SECS + GRACE_SECS + 5, Ordering::SeqCst);
            }
        }
        leased.relay_is_back().await;
        assert_eq!(
            final_release::kept(&bot("work")).await,
            Ok(None),
            "{missed:?}"
        );
        let a = leased.first_machine();
        let home = leased.become_b(a).await;

        let hosted = leased.host("work").await.unwrap();
        assert_runs_on_b(&leased, &hosted, &home).await;
    }
}

/// A takes the bot back before the relay heard of the release: the release is dropped and never
/// ends the new hold, which has the same fence.
#[tokio::test]
async fn a_kept_release_is_dropped_when_this_machine_runs_the_bot_again() {
    let leased = Leased::start().await;
    leased.unhost_unheard(Missed::Offline).await;
    leased.relay.connect(true);
    let before = leased.relay.released.lock().len();

    let hosted = leased.host("work").await.unwrap();
    assert_eq!(hosted["holder"]["machineId"], "owned-machine", "{hosted}");
    assert_eq!(final_release::kept(&bot("work")).await, Ok(None));
    leased.relay_is_back().await;
    assert_eq!(leased.relay.released.lock().len(), before);
    let work = leased.listed("work").await;
    assert_eq!(work["holder"]["machineId"], "owned-machine");
}

/// Another machine took the bot meanwhile, or the account deleted it: the relay's answer ends the
/// kept release and changes nothing.
#[tokio::test]
async fn a_kept_release_ends_when_the_bot_moved_on_or_is_gone() {
    let leased = Leased::start().await;
    leased.unhost_unheard(Missed::Offline).await;
    let taken = SupervisorLeaseRequest::SupervisorLeaseAcquire(SupervisorLeaseAcquire {
        request_id: "acquire".into(),
        supervisor_id: Some("work".into()),
        checkpoint_id: None,
        force: true,
    });
    use crate::account::supervisor_lease::{GRACE_SECS, TTL_SECS};
    let lapsed = TTL_SECS + GRACE_SECS + 5;
    leased.other.ahead.store(lapsed, Ordering::SeqCst);
    leased.relay.ahead.store(lapsed, Ordering::SeqCst);
    let ack = leased.other.call(taken).await.unwrap();
    assert_eq!(ack.outcome, SupervisorLeaseOutcome::Granted);
    leased.relay_is_back().await;
    assert_eq!(final_release::kept(&bot("work")).await, Ok(None));
    let work = leased.listed("work").await;
    assert_eq!(work["holder"]["machineId"], "second-machine");

    leased.create("ops").await;
    leased.delete_elsewhere("ops").await.unwrap();
    final_release::keep(final_release::FinalRelease {
        supervisor_id: bot("ops"),
        fence: 1,
        checkpoint_id: "c".repeat(64),
    })
    .await
    .unwrap();
    leased.relay_is_back().await;
    assert_eq!(final_release::kept(&bot("ops")).await, Ok(None));
}

/// The owner stopped the hub on A. Its stop is about A: hosting or moving the bot to B runs it
/// there (D14), and never leaves B holding the lease with a stopped hub.
#[cfg(unix)]
#[tokio::test]
async fn a_bot_whose_hub_was_stopped_runs_where_it_is_hosted_next() {
    for moving in [false, true] {
        let leased = Leased::start().await;
        leased.run_work_on_a().await;
        let stopped = stop_hub().await;
        assert!(stopped.contains("ok"), "{stopped}");
        let a = leased.first_machine();
        let home = leased.become_b(a).await;

        let answer = if moving {
            let moved = leased.move_here("work").await.unwrap();
            assert_eq!(moved["moved"], true, "{moved}");
            moved
        } else {
            leased.host("work").await.unwrap()
        };
        assert_runs_on_b(&leased, &answer, &home).await;
        let database = home.path().join(".ferryx/hubs/work/hub.sqlite");
        assert!(!stored_stop(&database, &bot("work")).await);
    }
}

/// A runs `work` and B asks for it: A releases it for B with its final checkpoint.
#[tokio::test]
async fn a_running_bot_moves_with_its_state() {
    let leased = Leased::start().await;
    leased.run_work_on_a().await;
    leased.ask(json!({"action": "unhost"})).await.unwrap();
    let mut a = leased.first_machine();
    a.hosted = HostedBot::Bot(bot("work"));
    leased.hold_on_a(&mut a).await;
    let home = leased.become_b(a).await;

    let moved = leased.move_here("work").await.unwrap();
    assert_eq!(moved["moved"], true, "{moved}");
    assert_runs_on_b(&leased, &moved, &home).await;
}

/// A vanished while it ran `work`, so its last report may be old: a move refuses to go back to it
/// and leaves the lease alone; hosting runs the bot from B's own copy and says so.
#[tokio::test]
async fn a_lapsed_bot_is_never_continued_as_if_it_was_handed_over() {
    let leased = Leased::start().await;
    leased.run_work_on_a().await;
    leased.ask(json!({"action": "unhost"})).await.unwrap();
    let mut a = leased.first_machine();
    leased.hold_on_a(&mut a).await;
    let home = leased.become_b(a).await;
    use crate::account::supervisor_lease::{GRACE_SECS, TTL_SECS};
    let lapsed = TTL_SECS + GRACE_SECS + 5;
    leased.other.ahead.store(lapsed, Ordering::SeqCst);

    let refusal = ferryx_hub::checkpoint::CHECKPOINT_PROVIDER_ROLLBACK_UNSUPPORTED;
    let (code, message) = leased.move_here("work").await.unwrap_err();
    assert_eq!(code, refusal, "{message}");
    assert!(message.contains("supervisor bots host"), "{message}");
    assert_eq!(hosted_state(), HostedBot::Unhosted, "B is back to no bot");
    assert_eq!(leased.listed("work").await["holder"], Value::Null);
    assert!(leased.other.released.lock().is_empty(), "B never held it");

    let hosted = leased.host("work").await.unwrap();
    assert_eq!(hosted["holder"]["machineId"], "second-machine", "{hosted}");
    assert_eq!(hosted["stopped"], false, "{hosted}");
    assert_eq!(hosted["reason"]["code"], refusal, "{hosted}");
    assert!(!has_as_state(&home), "not the lapsed machine's last report");
    let message = hosted["reason"]["message"].as_str().unwrap();
    assert!(message.contains("started empty here"), "{message}");
    // A takeover nobody asked for says the same in the list.
    assert_eq!(leased.listed("work").await["warning"]["code"], refusal);
}

/// The relay recorded the claim of `work` and its answer was lost, so the switch did not happen:
/// the relay hears again at once that this machine hosts `home`.
#[tokio::test]
async fn a_claim_whose_answer_was_lost_is_corrected_at_once() {
    let leased = Leased::start().await;
    leased.create("home").await;
    leased.create("work").await;
    leased.host("home").await.unwrap();
    let mut hosting = leased.relay.hosting();
    let before = hosting.borrow_and_update().len();
    let state = Arc::clone(leased.machine.server.remote_state());
    let follower = tokio::spawn(crate::hub_runtime::bots::follow_hosting(state));
    // Well under the follower's ordinary retry.
    let limit = std::time::Duration::from_secs(20);
    let started = hosting.wait_for(|sent| sent.len() > before);
    let _ = tokio::time::timeout(limit, started)
        .await
        .expect("the follower reports at start")
        .unwrap();

    *leased.relay.lose_report_answer.lock() = Some("work".to_owned());
    let refused = leased.host("work").await.unwrap_err();
    assert_eq!(refused.0, "SUPERVISOR_RELAY_UNREACHABLE");
    assert_eq!(leased.machine.hosted().as_deref(), Some("home"));
    let corrected = hosting.wait_for(|sent| {
        let claimed = sent.iter().rposition(|bot| bot == "work");
        claimed.is_some_and(|at| sent[at + 1..].iter().any(|bot| bot == "home"))
    });
    let _ = tokio::time::timeout(limit, corrected)
        .await
        .expect("the right bot is reported again")
        .unwrap();
    follower.abort();
}

/// Puts the thread's handover back when a test ends, however it ends.
struct HandedOver;

impl HandedOver {
    fn set(on: bool) {
        crate::hub_runtime::lifecycle::TEST_HANDED_OVER.with(|slot| slot.set(on));
    }
}

impl Drop for HandedOver {
    fn drop(&mut self) {
        Self::set(false);
    }
}

/// A handover that commits while the new bot's hub opens: the successor owns the hub, so this
/// daemon closes what it opened, and after it no switch changes anything.
#[tokio::test]
async fn a_switch_opens_no_hub_beside_the_successors() {
    let machine = Machine::start(|_| {
        Box::pin(async {
            HandedOver::set(true);
            Ok(())
        })
    })
    .await;
    let _reset = HandedOver;
    let host = |id: &str| machine.ask(json!({"action": "host", "supervisorId": id}));

    assert_eq!(
        host("work").await.unwrap_err().0,
        "OPERATION_OUTCOME_UNKNOWN"
    );
    assert_eq!(hosted_state(), HostedBot::Bot(bot("work")));
    let saved = load_supervisors_in(machine.home.path())
        .unwrap()
        .hosted_bot();
    assert_eq!(saved, Some(bot("work")), "the successor hosts the new bot");
    assert!(
        slot_get(&SUPERVISOR_VIEW).is_none(),
        "no hub stays open here"
    );

    assert_eq!(host("ops").await.unwrap_err().0, "INVALID_STATE");
    assert_eq!(machine.opened(), ["work"]);
    let saved = load_supervisors_in(machine.home.path())
        .unwrap()
        .hosted_bot();
    assert_eq!(saved, Some(bot("work")));
}

/// An unhost made while the relay is unreachable reaches it with the next session.
#[tokio::test]
async fn an_unhost_made_offline_is_reported_once_the_relay_is_back() {
    let leased = Leased::start().await;
    leased.create("work").await;
    leased.host("work").await.unwrap();
    leased.relay.down.store(true, Ordering::SeqCst);
    leased.ask(json!({"action": "unhost"})).await.unwrap();
    leased.relay.down.store(false, Ordering::SeqCst);
    let hosted_by = leased.listed("work").await["hostedBy"].clone();
    assert_eq!(hosted_by, json!(["owned-machine"]));
    let mut hosting = leased.relay.hosting();
    hosting.mark_unchanged();
    let state = Arc::clone(leased.machine.server.remote_state());
    let follower = tokio::spawn(crate::hub_runtime::bots::follow_hosting(state));
    let limit = std::time::Duration::from_secs(20);
    tokio::time::timeout(limit, hosting.changed())
        .await
        .expect("the session's report arrives")
        .unwrap();
    assert_eq!(hosting.borrow().last().map(String::as_str), Some(""));
    follower.abort();
    assert_eq!(leased.listed("work").await["hostedBy"], json!([]));
}

impl Machine {
    /// `open` decides what opening a bot's hub does, by its id.
    async fn start(open: impl Fn(String) -> Opened + Send + Sync + 'static) -> Self {
        let hosted = HOSTED_TEST_LOCK.lock().await;
        let home = tempfile::tempdir().unwrap();
        let settings =
            ferryx_hub::supervisor_home::MachineSupervisors::single(Some(bot("home")), None);
        save_supervisors_in(home.path(), &settings).unwrap();
        let previous = set_hosted_state_for_test(Some(HostedBot::Bot(bot("home"))));
        let config = HubConfig {
            database_path: Some(home.path().join(".ferryx/hubs/home/hub.sqlite")),
            ..HubConfig::default()
        };
        let server = Arc::new(DaemonServer::new());
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let (mut launch, _) = test_launch(pool, config, &CountingEffects::new());
        launch.server = Arc::clone(&server) as Arc<dyn HubDaemonHost>;
        let running = Arc::new(tokio::sync::Mutex::new(None));
        publish_hub(&launch, &running);
        let inputs = HubInputs {
            server: Arc::clone(&launch.server),
            config: launch.config.clone(),
        };
        slot_set(&HUB_INPUTS, Some(inputs));
        slot_set(&HUB_SERVER, Some(Arc::clone(&launch.server)));
        let relay = TestRegistry::new(&[
            ("default", None),
            ("home", Some("mach-a")),
            ("work", Some("mach-b")),
            ("ops", None),
        ]);
        let opened = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&opened);
        set_test_env(Some(TestEnv {
            home: home.path().to_owned(),
            relay: Some(relay.clone()),
            open: Arc::new(move |config| {
                let id = bot_of(&config);
                recorded.lock().push(id.clone());
                open(id)
            }),
            peer: None,
        }));
        Self {
            home,
            server,
            relay,
            opened,
            previous,
            _launch: launch,
            _running: running,
            _hosted: hosted,
        }
    }

    async fn opening() -> Self {
        Self::start(|_| Box::pin(async { Ok(()) })).await
    }

    /// One owner request over a daemon connection.
    async fn ask(&self, request: Value) -> Result<Value, (String, String)> {
        self.ask_as(own_process_origin().await, request).await
    }

    async fn ask_as(&self, origin: PeerOrigin, request: Value) -> Result<Value, (String, String)> {
        let name = format!("the daemon answers {request}");
        within(&name, self.ask_unbounded(origin, request)).await
    }

    async fn ask_unbounded(
        &self,
        origin: PeerOrigin,
        request: Value,
    ) -> Result<Value, (String, String)> {
        let (client, server_side) = tokio::io::duplex(64 * 1024);
        let server = Arc::clone(&self.server);
        let serving =
            tokio::spawn(
                async move { server.handle_client_with_origin(server_side, origin).await },
            );
        let (read_half, mut write_half) = tokio::io::split(client);
        write_half
            .write_all(self.line(request).as_bytes())
            .await
            .unwrap();
        let mut line = String::new();
        tokio::io::BufReader::new(read_half)
            .read_line(&mut line)
            .await
            .unwrap();
        serving.abort();
        match serde_json::from_str::<DaemonResponse>(line.trim()).unwrap() {
            DaemonResponse::SupervisorControlOk { result } => Ok(result),
            DaemonResponse::Error { code, message, .. } => Err((code.unwrap_or_default(), message)),
            other => panic!("unexpected answer {other:?}"),
        }
    }

    fn line(&self, request: Value) -> String {
        let mut frame = json!({ "type": "supervisorBots", "request": request });
        if let Some(token) = self.server.transport_token() {
            frame["token"] = json!(token);
        }
        format!("{frame}\n")
    }

    /// The hosted bot, asserted the same in memory, in supervisors.json and in the hub inputs.
    fn hosted(&self) -> Option<String> {
        let memory = hosted_state().bot().map(ToString::to_string);
        let file = load_supervisors_in(self.home.path()).unwrap().hosted_bot();
        assert_eq!(file.map(|bot| bot.to_string()), memory);
        if let Some(memory) = &memory {
            let inputs = slot_get(&HUB_INPUTS).expect("a hosting machine has hub inputs");
            assert_eq!(&bot_of(&inputs.config), memory);
        }
        memory
    }

    fn opened(&self) -> Vec<String> {
        self.opened.lock().clone()
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        set_test_env(None);
        set_lease_gate(None);
        slot_set(&HUB_INPUTS, None);
        slot_set(&HUB_SERVER, None);
        slot_set(&SUPERVISOR_VIEW, None);
        slot_set(&SUPERVISOR_LAUNCH, None);
        set_hosted_state_for_test(self.previous.take());
    }
}

#[tokio::test]
async fn hosting_a_bot_through_the_daemon_replaces_the_hub_and_keeps_every_session() {
    let machine = Machine::opening().await;
    let sessions = machine.server.session_router.list_sessions().await;

    let hosted = machine
        .ask(json!({"action": "host", "supervisorId": "work"}))
        .await
        .unwrap();
    assert_eq!(hosted["hostedBot"], "work");
    assert_eq!(hosted["changed"], true);
    assert_eq!(hosted["holder"]["machineId"], "mach-b", "a standby is told");
    assert_eq!(machine.hosted().as_deref(), Some("work"));
    assert_eq!(machine.opened(), ["work"]);

    let list = machine.ask(json!({"action": "list"})).await.unwrap();
    let work = list["bots"]
        .as_array()
        .unwrap()
        .iter()
        .find(|bot| bot["supervisorId"] == "work")
        .unwrap()
        .clone();
    assert_eq!(work["state"], "held");
    assert_eq!(work["hostedHere"], true);
    assert_eq!(work["holder"]["machineId"], "mach-b");
    assert_eq!(list["hostedBot"], "work");
    assert_eq!(list["memorySyncGroup"], "work");

    let again = machine
        .ask(json!({"action": "host", "supervisorId": "work"}))
        .await
        .unwrap();
    assert_eq!(again["changed"], false);
    assert_eq!(
        machine.opened(),
        ["work"],
        "an unchanged host opens nothing"
    );

    let unhosted = machine.ask(json!({"action": "unhost"})).await.unwrap();
    assert_eq!(unhosted["hostedBot"], Value::Null);
    assert_eq!(machine.hosted(), None);
    assert_eq!(machine.opened(), ["work"], "unhost opens nothing");
    assert_eq!(
        machine.server.session_router.list_sessions().await,
        sessions
    );
    assert!(machine.server.handover_manager.accept_gate_open());
}

#[tokio::test]
async fn a_bot_whose_hub_does_not_open_gives_the_previous_bot_back() {
    let machine = Machine::start(|id| {
        Box::pin(async move {
            match id.as_str() {
                "work" => Err("the database is locked".to_owned()),
                _ => Ok(()),
            }
        })
    })
    .await;
    let (code, message) = machine
        .ask(json!({"action": "host", "supervisorId": "work"}))
        .await
        .unwrap_err();
    assert_eq!(code, "SUPERVISOR_SWITCH_FAILED");
    assert!(message.contains("the database is locked"), "{message}");
    assert_eq!(machine.hosted().as_deref(), Some("home"));
    assert_eq!(
        machine.opened(),
        ["work", "home"],
        "the old hub is reopened"
    );
}

#[tokio::test]
async fn a_host_the_relay_cannot_confirm_changes_nothing() {
    let machine = Machine::opening().await;
    let host = |id: &str| machine.ask(json!({"action": "host", "supervisorId": id}));
    assert_eq!(host("gone").await.unwrap_err().0, "SUPERVISOR_UNKNOWN");
    machine.relay.down.store(true, Ordering::SeqCst);
    assert_eq!(
        host("ops").await.unwrap_err().0,
        "SUPERVISOR_RELAY_UNREACHABLE"
    );
    assert_eq!(machine.hosted().as_deref(), Some("home"));
    assert!(machine.opened().is_empty());

    // The machine is not stuck without a relay: it lists what it hosts and may host no bot.
    let list = machine.ask(json!({"action": "list"})).await.unwrap();
    assert_eq!(
        list["registryError"]["code"],
        "SUPERVISOR_RELAY_UNREACHABLE"
    );
    let ids: Vec<_> = list["bots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|bot| bot["supervisorId"].clone())
        .collect();
    assert_eq!(ids, ["default", "home"]);
    machine.ask(json!({"action": "unhost"})).await.unwrap();
    assert_eq!(machine.hosted(), None);
}

/// The caller hangs up while the new hub opens: the switch still finishes.
#[tokio::test]
async fn a_caller_that_hangs_up_does_not_stop_the_switch() {
    let release = Arc::new(tokio::sync::Notify::new());
    let (entered_tx, mut entered) = tokio::sync::mpsc::unbounded_channel();
    let (finished_tx, mut finished) = tokio::sync::mpsc::unbounded_channel();
    let gate = Arc::clone(&release);
    let machine = Machine::start(move |id| {
        let (gate, entered, finished) =
            (Arc::clone(&gate), entered_tx.clone(), finished_tx.clone());
        Box::pin(async move {
            entered.send(()).unwrap();
            gate.notified().await;
            finished.send(id).unwrap();
            Ok(())
        })
    })
    .await;
    let origin = own_process_origin().await;
    let (mut client, server_side) = tokio::io::duplex(64 * 1024);
    let server = Arc::clone(&machine.server);
    let serving =
        tokio::spawn(async move { server.handle_client_with_origin(server_side, origin).await });
    client
        .write_all(
            machine
                .line(json!({"action": "host", "supervisorId": "work"}))
                .as_bytes(),
        )
        .await
        .unwrap();
    within("the new hub opens", entered.recv()).await.unwrap();
    drop(client);
    serving.abort();
    assert!(serving.await.unwrap_err().is_cancelled());

    release.notify_one();
    let limit = std::time::Duration::from_secs(20);
    let done = tokio::time::timeout(limit, finished.recv()).await;
    assert_eq!(done.expect("the switch went on").as_deref(), Some("work"));
    // The transition lock is free once the switch returned.
    drop(HUB_TRANSITION.lock().await);
    assert_eq!(machine.hosted().as_deref(), Some("work"));
    assert_eq!(machine.opened(), ["work"]);
}

#[tokio::test]
async fn two_racing_hosts_end_with_one_bot_everywhere() {
    let machine = Machine::opening().await;
    let (work, ops) = tokio::join!(
        machine.ask(json!({"action": "host", "supervisorId": "work"})),
        machine.ask(json!({"action": "host", "supervisorId": "ops"})),
    );
    work.unwrap();
    ops.unwrap();
    let hosted = machine.hosted().expect("one bot is hosted");
    assert_eq!(machine.opened().len(), 2);
    assert_eq!(machine.opened().last(), Some(&hosted));
}

/// The trap of a switch run inside a request bound to the old bot: the new hub would open under
/// that admission and read nothing.
#[tokio::test]
async fn a_switch_runs_outside_the_callers_admission() {
    let (seen_tx, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let machine = Machine::start(move |_| {
        let seen = seen_tx.clone();
        Box::pin(async move {
            seen.send((admitted_bot(), admitted_is_hosted())).unwrap();
            Ok(())
        })
    })
    .await;
    let host = crate::hub_runtime::bots::run(
        machine.server.remote_state(),
        crate::daemon::protocol::SupervisorBotsAction::Host {
            supervisor_id: "work".into(),
        },
        "test",
    );
    let (answer, _) = with_admitted(Some(bot("home")), host).await;
    answer.unwrap();
    let seen = within("the switch is seen", seen.recv()).await;
    assert_eq!(seen, Some((None, true)));
}

/// A move hosts the bot and then takes its lease; when the lease cannot be taken the machine
/// goes back to the bot it ran.
#[tokio::test]
async fn a_move_that_takes_no_lease_gives_the_previous_bot_back() {
    let machine = Machine::opening().await;
    let refused = machine
        .ask(json!({"action": "move", "supervisorId": "work", "to": "local"}))
        .await;
    assert_eq!(refused.unwrap_err().0, "SUPERVISOR_UNAVAILABLE");
    assert_eq!(machine.hosted().as_deref(), Some("home"));
    assert_eq!(machine.opened(), ["work", "home"]);
}

/// The hosted bot's config could not be read at start, so its hub never opened (no hub inputs):
/// the owner still leaves it, and a failed switch from it opens nothing in its place.
#[tokio::test]
async fn a_hosted_bot_with_a_broken_config_can_be_left() {
    let machine = Machine::start(|id| {
        Box::pin(async move {
            match id.as_str() {
                "work" => Err("the database is locked".to_owned()),
                _ => Ok(()),
            }
        })
    })
    .await;
    slot_set(&SUPERVISOR_VIEW, None);
    slot_set(&SUPERVISOR_LAUNCH, None);
    slot_set(&HUB_INPUTS, None);
    let host = |id: &str| machine.ask(json!({"action": "host", "supervisorId": id}));
    assert_eq!(
        host("work").await.unwrap_err().0,
        "SUPERVISOR_SWITCH_FAILED"
    );
    assert_eq!(hosted_state(), HostedBot::Bot(bot("home")));
    assert!(!hub_parked(), "no hub opens on a config nobody read");
    assert_eq!(host("ops").await.unwrap()["changed"], true);
    assert_eq!(machine.opened(), ["work", "ops"]);

    slot_set(&HUB_INPUTS, None);
    let unhosted = machine.ask(json!({"action": "unhost"})).await.unwrap();
    assert_eq!(unhosted["changed"], true);
    assert_eq!(machine.hosted(), None);
}

/// The account no longer has the bot this machine hosts: the list says so and the bot stays
/// hosted until the owner chooses.
#[tokio::test]
async fn a_hosted_bot_the_account_lost_is_listed_as_deleted() {
    let machine = Machine::opening().await;
    let bots = &machine.relay.bots;
    bots.lock().retain(|bot| bot.supervisor_id != "home");
    let list = machine.ask(json!({"action": "list"})).await.unwrap();
    let home = list["bots"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(home["supervisorId"], "home");
    assert_eq!(home["state"], "deleted");
    assert_eq!(home["hostedHere"], true);
    assert_eq!(machine.hosted().as_deref(), Some("home"));
}

#[tokio::test]
async fn a_daemon_that_runs_no_hub_refuses_to_switch() {
    let machine = Machine::opening().await;
    slot_set(&HUB_SERVER, None);
    for request in [
        json!({"action": "host", "supervisorId": "ops"}),
        json!({"action": "unhost"}),
        json!({"action": "move", "supervisorId": "ops", "to": "local"}),
    ] {
        let refused = machine.ask(request).await.unwrap_err();
        assert_eq!(refused.0, "SUPERVISOR_UNAVAILABLE");
    }
    assert_eq!(hosted_state(), HostedBot::Bot(bot("home")));
}

#[tokio::test]
async fn the_registry_verbs_keep_the_relays_refusals() {
    let machine = Machine::opening().await;
    let created = machine
        .ask(json!({"action": "create", "name": "Side"}))
        .await
        .unwrap();
    assert_eq!(created["bot"]["name"], "Side");
    assert_eq!(created["bot"]["state"], "free");
    let id = created["bot"]["supervisorId"].clone();
    let duplicate = machine.ask(json!({"action": "create", "name": "Side"}));
    assert_eq!(duplicate.await.unwrap_err().0, "SUPERVISOR_NAME_TAKEN");
    let renamed = machine
        .ask(json!({"action": "rename", "supervisorId": id, "name": "Other"}))
        .await
        .unwrap();
    assert_eq!(renamed["bot"]["name"], "Other");

    let delete = |id: Value| machine.ask(json!({"action": "delete", "supervisorId": id}));
    assert_eq!(delete(id.clone()).await.unwrap(), json!({ "deleted": id }));
    assert_eq!(
        delete(json!("work")).await.unwrap_err().0,
        "SUPERVISOR_HOSTED"
    );
    // Hosted here without a live lease: the relay alone would delete it.
    for bot in machine.relay.bots.lock().iter_mut() {
        bot.holder = None;
    }
    let (code, message) = delete(json!("home")).await.unwrap_err();
    assert_eq!(code, "SUPERVISOR_HOSTED");
    assert!(message.contains("unhost"), "{message}");
    assert!(machine
        .relay
        .bots
        .lock()
        .iter()
        .any(|bot| bot.supervisor_id == "home"));
}

#[tokio::test]
async fn the_sync_group_is_chosen_only_while_no_bot_is_hosted() {
    let machine = Machine::opening().await;
    let group = |id: Value| machine.ask(json!({"action": "syncGroup", "supervisorId": id}));
    let refused = group(json!("ops")).await.unwrap_err();
    assert_eq!(refused.0, "SUPERVISOR_GROUP_IS_HOSTED");
    machine.ask(json!({"action": "unhost"})).await.unwrap();
    group(json!("ops")).await.unwrap();
    let saved = || load_supervisors_in(machine.home.path()).unwrap();
    assert_eq!(saved().memory_sync_group, Some(bot("ops")));
    group(Value::Null).await.unwrap();
    assert_eq!(saved().memory_sync_group, None);
}

/// Every change of the group ends the running memory driver and starts the new group's on its own
/// store. The left group's store stays, which keeps what it owns out of the new one.
#[tokio::test]
async fn a_group_change_reaches_the_running_memory_driver() {
    use crate::hub_runtime::memory_sync;
    let machine = Machine::opening().await;
    let data = machine.home.path().join("data");
    // The daemon loads the store of the bot it starts with in a task of its own. Loads take turns,
    // so this one waits for a load under way: it may have read the process's home already, and
    // would open that home's bot in `data` once the paths are set. Without paths no store opens,
    // so the answer does not matter. A load that starts later reads this machine's home.
    let _ = within(
        "the daemon's first memory load ends",
        memory_sync::reload_active_bot(),
    )
    .await;
    memory_sync::use_test_paths(Some((machine.home.path().to_owned(), data.clone())));
    // Before the starter: a load that starts later finds the group of its time running.
    machine.ask(json!({"action": "unhost"})).await.unwrap();
    let drivers: Arc<parking_lot::Mutex<Vec<String>>> = Default::default();
    let log = Arc::clone(&drivers);
    memory_sync::use_test_driver_starter(Some(Arc::new(move |bot, mut stop| {
        log.lock().push(format!("{bot} runs"));
        let log = Arc::clone(&log);
        tokio::spawn(async move {
            let _ = stop.wait_for(|stop| *stop).await;
            log.lock().push(format!("{bot} ended"));
        })
    })));
    let group = |id: Value| machine.ask(json!({"action": "syncGroup", "supervisorId": id}));
    let ran = || std::mem::take(&mut *drivers.lock());

    group(json!("ops")).await.unwrap();
    assert_eq!(ran(), ["ops runs"]);
    group(json!("home")).await.unwrap();
    assert_eq!(ran(), ["ops ended", "home runs"]);
    let left = memory_sync::other_store_paths(&data, &bot("home")).unwrap();
    assert_eq!(left, [memory_sync::store_path_in(&data, &bot("ops"))]);
    // Hosting another bot ends the group: a hosting machine syncs with its own bot.
    let host = json!({"action": "host", "supervisorId": "ops"});
    machine.ask(host).await.unwrap();
    assert_eq!(ran(), ["home ended", "ops runs"]);
    machine.ask(json!({"action": "unhost"})).await.unwrap();
    assert_eq!(ran(), ["ops ended"]);

    memory_sync::use_test_driver_starter(None);
    memory_sync::use_test_paths(None);
}

#[tokio::test]
async fn an_unidentified_process_may_list_bots_and_change_nothing() {
    let machine = Machine::opening().await;
    let list = machine.ask_as(PeerOrigin::Unknown, json!({"action": "list"}));
    list.await.unwrap();
    for request in [
        json!({"action": "create", "name": "Side"}),
        json!({"action": "rename", "supervisorId": "ops", "name": "Side"}),
        json!({"action": "delete", "supervisorId": "ops"}),
        json!({"action": "host", "supervisorId": "ops"}),
        json!({"action": "unhost"}),
        json!({"action": "move", "supervisorId": "ops", "to": "local"}),
        json!({"action": "syncGroup", "supervisorId": null}),
    ] {
        let refused = machine.ask_as(PeerOrigin::Unknown, request.clone()).await;
        assert_eq!(refused.unwrap_err().0, "FORBIDDEN", "{request}");
    }
    assert_eq!(machine.hosted().as_deref(), Some("home"));
    assert_eq!(machine.relay.bots.lock().len(), 4);
}

/// A call to another machine's bot carries only a supervisor operation that names that bot.
#[tokio::test]
async fn a_call_must_name_the_bot_it_is_for() {
    let machine = Machine::opening().await;
    let read = |named: &str| {
        json!({"action": "call", "supervisorId": "work", "operation": {
            "kind": "supervisorControl", "supervisorId": named,
            "action": {"action": "goal", "request": {"op": "show"}}}})
    };
    let refused = machine.ask(read("ops")).await.unwrap_err();
    assert_eq!(refused.0, "INVALID_REQUEST");
    let refused = machine
        .ask(json!({"action": "call", "supervisorId": "work", "operation": {"kind": "health"}}))
        .await;
    assert!(refused.is_err());
}

/// `ferryx-cli mcp --bot <id>`: the owner requests it forwards name that bot, not the hosted one.
#[cfg(unix)]
#[tokio::test]
async fn the_mcp_server_forwards_owner_requests_for_the_bot_it_was_given() {
    use crate::cli::supervisor_bots::{set_named_bot, tests::FakeDaemon};
    let _guard = HOSTED_TEST_LOCK.lock().await;
    let previous = set_hosted_state_for_test(Some(HostedBot::Bot(bot("home"))));
    let accepted = || DaemonResponse::SupervisorRequestV1Ok {
        receipt: json!({"revision": 1}),
    };
    let daemon = FakeDaemon::start(vec![accepted(), accepted()]);
    let envelope = json!({"requestId": "r-1"});
    forward_to_daemon(envelope.clone(), true).await.unwrap();
    set_named_bot(Some(bot("work")));
    forward_to_daemon(envelope, true).await.unwrap();
    let named: Vec<Value> = daemon
        .received()
        .iter()
        .map(|request| request["supervisorId"].clone())
        .collect();
    assert_eq!(named, ["home", "work"]);
    assert_eq!(opened_bot().as_deref(), Some("work"));
    drop(daemon);
    set_hosted_state_for_test(previous);

    let bad = ["ferryx-cli", "mcp", "--bot", "No/Id"].map(str::to_owned);
    assert_eq!(run_mcp(&bad), 2);
}
