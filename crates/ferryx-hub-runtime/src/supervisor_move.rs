//! Production wiring of [`crate::supervisor_checkpoint::move_here`]: the holder reached over
//! the paired end-to-end encrypted channel only, todo 7's staged import, and this daemon's
//! lease client.

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::hub_runtime::holder_link::{self, AccountGrants, Holder, HolderLink, PairedHosts};
use crate::paired_host::client::ClientError;
use crate::paired_host::inventory::HostView;
use crate::paired_host::secure_http::HttpResponse;
use crate::paired_host::service::PairedHostService;
use crate::remote::state::RemoteGatewayState;
use crate::supervisor_checkpoint::{self as cp, ImportKind, MoveError};

/// The daemon's paired-host inventory, installed with the lease client (gateway routes have
/// only the gateway state).
static HOSTS: std::sync::RwLock<Option<PairedHostService>> = std::sync::RwLock::new(None);

pub fn install_hosts(hosts: PairedHostService) {
    *HOSTS.write().unwrap_or_else(|e| e.into_inner()) = Some(hosts);
}

/// The env file a move's import writes for bot `bot`: `default`'s configured file (else its
/// home's `env`), and only the bot's own home `env` for any other bot, never `default`'s.
fn move_env_file(
    home: &std::path::Path,
    bot: &ferryx_hub::supervisor_home::SupervisorId,
    default_env: Option<std::path::PathBuf>,
) -> std::path::PathBuf {
    let own = || ferryx_hub::supervisor_home::supervisor_home_in(home, bot).join("env");
    if bot.is_default() {
        default_env.unwrap_or_else(own)
    } else {
        own()
    }
}

/// The installed inventory, `None` before the hub opened.
pub fn installed_hosts() -> Option<PairedHostService> {
    HOSTS.read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The installed inventory's paired hosts; empty before the hub opened or when it is unreadable.
pub async fn paired_host_views() -> Vec<crate::paired_host::inventory::HostView> {
    let hosts = HOSTS.read().unwrap_or_else(|e| e.into_inner()).clone();
    match hosts {
        Some(hosts) => hosts.list().await.unwrap_or_default(),
        None => Vec::new(),
    }
}

/// Maps the host ids an earlier import left unmapped that this machine can map now (its own
/// relay URL, a computer paired since), and lifts the holds on goals whose hosts are all mapped.
/// Runs once when the hub opens; a machine paired since an import is only seen by this pass.
pub async fn remap_unmapped_hosts(pool: ferryx_hub::goals::SqlitePool) {
    let own = crate::hub_runtime::lease_machine_id().await;
    let paired: Vec<_> = paired_host_views()
        .await
        .into_iter()
        .map(|host| ferryx_hub::checkpoint::PairedHostMapping {
            host_id: host.host_id,
            machine_id: host.machine_id,
        })
        .collect();
    remap_hosts(&pool, &own, &paired).await;
}

/// [`remap_unmapped_hosts`] once this machine's id and its paired computers are known.
async fn remap_hosts(
    pool: &ferryx_hub::goals::SqlitePool,
    own: &str,
    paired: &[ferryx_hub::checkpoint::PairedHostMapping],
) {
    let now = crate::hub_runtime::unix_now() as i64;
    match ferryx_hub::checkpoint_import::map_host_ids(pool, own, paired, now).await {
        Ok(mapping) => tracing::info!(
            still_unmapped = mapping.unmapped_hosts.len(),
            restored = mapping.restored_goals.len(),
            "unmapped supervisor host ids remapped"
        ),
        Err(error) => tracing::warn!(%error, "unmapped supervisor host ids were not remapped"),
    }
}

/// One request to the paired host on a machine over the shared end-to-end encrypted session:
/// [`crate::paired_host::client::supervisor_secure_request`] in production.
#[async_trait]
pub trait SecureChannel: Send + Sync {
    async fn request(
        &self,
        machine_id: &str,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        limit: usize,
    ) -> Result<HttpResponse, ClientError>;
}

#[async_trait]
impl SecureChannel for PairedHostService {
    async fn request(
        &self,
        machine_id: &str,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        limit: usize,
    ) -> Result<HttpResponse, ClientError> {
        crate::paired_host::client::supervisor_secure_request(
            self, machine_id, method, path, body, limit,
        )
        .await
    }
}

/// The holder over the paired encrypted channel. Before each request this machine's pairing to
/// the holder is ensured through the holder link ([`HolderLink::holder_host`]): a standby of
/// the same account without a grant on the holder redeems one, a failed attempt is not
/// repeated within its backoff.
struct PairedMovePeer<'a> {
    link: &'a HolderLink,
    hosts: &'a dyn PairedHosts,
    account: &'a dyn AccountGrants,
    channel: &'a dyn SecureChannel,
    /// The bot being moved or pulled, read once when the move or pull started (D20).
    bot: ferryx_hub::supervisor_home::SupervisorId,
}

/// The capability names `machine` advertises.
async fn peer_capabilities(
    channel: &dyn SecureChannel,
    machine: &str,
) -> Result<Vec<String>, MoveError> {
    let response = channel
        .request(machine, "GET", "/api/v1/capabilities", None, 64 * 1024)
        .await
        .map_err(peer_error)?;
    if response.status != 200 {
        return Err(peer_refusal(response.status, &response.body));
    }
    let value: Value = serde_json::from_slice(&response.body).unwrap_or(Value::Null);
    Ok(value["capabilities"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|name| name.as_str().map(str::to_owned))
        .collect())
}

/// The `supervisorId` a request about `bot` carries to a peer with `capabilities`: always,
/// `default` included, to a `supervisorBotsV1` peer. An older peer only knows `default` and gets
/// no id; any other bot is refused before anything is sent to it.
fn wire_bot(
    capabilities: &[String],
    bot: &ferryx_hub::supervisor_home::SupervisorId,
) -> Result<Option<String>, MoveError> {
    let tells_bots_apart = ferryx_agent_control_proto::capability_advertised(
        capabilities,
        ferryx_agent_control_proto::fence::SUPERVISOR_BOTS_CAPABILITY,
    );
    match (tells_bots_apart, bot.is_default()) {
        (true, _) => Ok(Some(bot.to_string())),
        (false, true) => Ok(None),
        (false, false) => Err(MoveError::new(
            409,
            ferryx_agent_control_proto::fence::SUPERVISOR_PEER_TOO_OLD,
            "the holder cannot tell supervisor bots apart; update it first",
        )),
    }
}

/// Asks the machine `to` (its account machine id, or a paired host's id or label) to host `bot`
/// and take its lease: its own `POST /api/v1/supervisor/bots/{id}/move` over the paired
/// encrypted channel. Returns that machine's answer.
pub async fn ask_machine_to_take(
    hosts: &PairedHostService,
    bot: &ferryx_hub::supervisor_home::SupervisorId,
    to: &str,
) -> Result<Value, MoveError> {
    let paired_hosts = holder_link::ServicePairedHosts(hosts.clone());
    ask_to_take_over(
        // Not the standby's link: that one keeps following the hosted bot's holder.
        &crate::hub_runtime::foreign_bot::foreign_link(bot),
        &paired_hosts,
        &holder_link::AccountService,
        hosts,
        bot,
        to,
    )
    .await
}

async fn ask_to_take_over(
    link: &HolderLink,
    hosts: &dyn PairedHosts,
    account: &dyn AccountGrants,
    channel: &dyn SecureChannel,
    bot: &ferryx_hub::supervisor_home::SupervisorId,
    to: &str,
) -> Result<Value, MoveError> {
    let known = hosts
        .list()
        .await
        .map_err(|message| MoveError::new(503, cp::HOLDER_UNREACHABLE, message))?;
    let mut named: Vec<&str> = known
        .iter()
        .filter(|host| host.machine_id == to || host.host_id == to || host.display_label == to)
        .map(|host| host.machine_id.as_str())
        .collect();
    named.sort_unstable();
    named.dedup();
    let target = match named.as_slice() {
        [] => to,
        [one] => one,
        _ => {
            return Err(MoveError::new(
                400,
                "INVALID_REQUEST",
                format!("more than one paired machine is named '{to}'; use its machine id"),
            ))
        }
    };
    let peer = PairedMovePeer {
        link,
        hosts,
        account,
        channel,
        bot: bot.clone(),
    };
    peer.ensure_paired(target).await?;
    let capabilities = peer_capabilities(channel, target).await?;
    if wire_bot(&capabilities, bot)?.is_none() {
        return Err(MoveError::new(
            409,
            ferryx_agent_control_proto::fence::SUPERVISOR_PEER_TOO_OLD,
            "that machine cannot switch supervisor bots; update it first",
        ));
    }
    // Before that machine asks the holder to stop: it could not open what it would be handed.
    if !ferryx_agent_control_proto::capability_advertised(
        &capabilities,
        ferryx_agent_control_proto::fence::SUPERVISOR_WORK_CORE_CAPABILITY,
    ) {
        return Err(MoveError::new(
            409,
            ferryx_agent_control_proto::fence::SUPERVISOR_PEER_TOO_OLD,
            "that machine cannot open this version's supervisor; update it first",
        ));
    }
    let body = json!({ "to": ferryx_hub::agent_control::LOCAL_HOST_ID });
    let body = serde_json::to_vec(&body).unwrap_or_default();
    let response = peer
        .request(
            target,
            "POST",
            &format!("/api/v1/supervisor/bots/{bot}/move"),
            Some(body.as_slice()),
            64 * 1024,
        )
        .await
        .map_err(|error| {
            if error.code != cp::HOLDER_UNREACHABLE {
                return error;
            }
            // That machine answered the probe above, so the move may have reached it and still run.
            MoveError::new(
                504,
                "OPERATION_OUTCOME_UNKNOWN",
                "that machine did not answer in time, so the outcome of the move is unknown; list the bots to see which machine holds the bot",
            )
        })?;
    if response.status != 200 {
        return Err(peer_refusal(response.status, &response.body));
    }
    serde_json::from_slice(&response.body).map_err(|error| {
        MoveError::new(
            502,
            "HOLDER_REFUSED",
            format!("unreadable answer from that machine: {error}"),
        )
    })
}

fn checkpoint_path(bot: Option<String>) -> String {
    match bot {
        Some(bot) => format!("{CHECKPOINT_PATH}?supervisorId={bot}"),
        None => CHECKPOINT_PATH.to_owned(),
    }
}

impl PairedMovePeer<'_> {
    /// HOLDER_UNREACHABLE when this machine is not (and cannot get) paired to `holder`.
    async fn ensure_paired(&self, holder: &str) -> Result<HostView, MoveError> {
        let unpaired = || peer_error(ClientError::local("HOST_UNAVAILABLE"));
        if holder.is_empty() {
            return Err(unpaired());
        }
        let holder = Holder {
            machine_id: Some(holder.to_owned()),
            label: None,
        };
        self.link
            .holder_host(&holder, self.hosts, self.account)
            .await
            .ok_or_else(unpaired)
    }

    /// One request to the holder once this machine is paired to it; HOLDER_UNREACHABLE when it
    /// is not (and cannot get) paired. The agent-control refusal (403 marked
    /// `details.refusal = agentControl`) means the holder refused this machine's grant (one
    /// paired before the account vouched for machines, e.g. by the desktop): one
    /// fresh account grant is redeemed ([`HolderLink::repair_refused`], bounded by its pairing
    /// backoff) and the request is retried once.
    async fn request(
        &self,
        holder: &str,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        limit: usize,
    ) -> Result<HttpResponse, MoveError> {
        let host = self.ensure_paired(holder).await?;
        let response = self
            .channel
            .request(holder, method, path, body, limit)
            .await
            .map_err(peer_error)?;
        if !agent_control_refusal(&response) {
            return Ok(response);
        }
        let link_holder = Holder {
            machine_id: Some(holder.to_owned()),
            label: None,
        };
        match self
            .link
            .repair_refused(&link_holder, self.hosts, self.account, &host)
            .await
        {
            Some(_) => self
                .channel
                .request(holder, method, path, body, limit)
                .await
                .map_err(peer_error),
            None => Ok(response),
        }
    }
}

/// The holder's agent-control access refusal (403 FORBIDDEN with the fixed marker,
/// [`ferryx_agent_control_proto::policy::is_agent_control_refusal`]); any other answer is the holder's.
fn agent_control_refusal(response: &HttpResponse) -> bool {
    if response.status != 403 {
        return false;
    }
    let value: Value = serde_json::from_slice(&response.body).unwrap_or(Value::Null);
    value["error"]["code"] == "FORBIDDEN"
        && value["error"]["details"]
            .as_object()
            .is_some_and(ferryx_agent_control_proto::policy::is_agent_control_refusal)
}

fn peer_error(error: crate::paired_host::client::ClientError) -> MoveError {
    match error.machine_error {
        Some(machine) => MoveError::new(502, &machine.code, machine.message.clone()),
        None => MoveError::new(
            503,
            cp::HOLDER_UNREACHABLE,
            format!("the holder cannot be reached ({})", error.code),
        ),
    }
}

fn peer_refusal(status: u16, body: &[u8]) -> MoveError {
    let value: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let code = value["error"]["code"].as_str().unwrap_or("HOLDER_REFUSED");
    let message = value["error"]["message"]
        .as_str()
        .unwrap_or("the holder refused the move");
    MoveError::new(status, code, message)
}

#[async_trait]
impl cp::MovePeer for PairedMovePeer<'_> {
    async fn release_to(&self, holder: &str, target: &str) -> Result<Option<String>, MoveError> {
        self.ensure_paired(holder).await?;
        let mut body = json!({ "targetMachineId": target });
        let capabilities = peer_capabilities(self.channel, holder).await?;
        if let Some(bot) = wire_bot(&capabilities, &self.bot)? {
            body["supervisorId"] = json!(bot);
        }
        // An older holder refuses unknown fields, so only one that checks this is told.
        let work_core = ferryx_agent_control_proto::fence::SUPERVISOR_WORK_CORE_CAPABILITY;
        if ferryx_agent_control_proto::capability_advertised(&capabilities, work_core) {
            body["capabilities"] = json!([work_core]);
        }
        let body = serde_json::to_vec(&body).unwrap_or_default();
        let response = self
            .request(
                holder,
                "POST",
                "/api/v1/supervisor/release-to",
                Some(body.as_slice()),
                64 * 1024,
            )
            .await?;
        if response.status != 200 {
            return Err(peer_refusal(response.status, &response.body));
        }
        let value: Value = serde_json::from_slice(&response.body).unwrap_or(Value::Null);
        Ok(value["checkpointId"].as_str().map(str::to_owned))
    }

    async fn fetch(&self, holder: &str) -> Result<(String, Vec<u8>), MoveError> {
        self.ensure_paired(holder).await?;
        let capabilities = peer_capabilities(self.channel, holder).await?;
        let path = checkpoint_path(wire_bot(&capabilities, &self.bot)?);
        let response = self
            .request(holder, "GET", &path, None, checkpoint_limit())
            .await?;
        served_checkpoint(response)
    }
}

const CHECKPOINT_PATH: &str = "/api/v1/supervisor/checkpoint";

fn checkpoint_limit() -> usize {
    usize::try_from(ferryx_hub::checkpoint::CHECKPOINT_MAX_COMPRESSED_BYTES).unwrap_or(usize::MAX)
}

/// `(id, archive)` of a `GET /api/v1/supervisor/checkpoint` answer.
fn served_checkpoint(response: HttpResponse) -> Result<(String, Vec<u8>), MoveError> {
    if response.status != 200 {
        return Err(peer_refusal(response.status, &response.body));
    }
    let id = response
        .header(cp::CHECKPOINT_ID_HEADER)
        .map(str::to_owned)
        .unwrap_or_default();
    Ok((id, response.body))
}

/// Todo 7's staged import into this machine's hub directory. `replace_local` is the owner's
/// explicit `--replace-local`: only then is a hub holding another supervisor archived and
/// replaced; otherwise its `SUPERVISOR_IDENTITY_MISMATCH` refusal stands.
#[derive(Clone)]
struct HubMoveImport {
    hub_dir: std::path::PathBuf,
    machine_id: String,
    paired: Vec<ferryx_hub::checkpoint::PairedHostMapping>,
    replace_local: bool,
    /// The bot hosted when this importer was built (one per move or promotion); `None` refuses
    /// the import.
    bot: Option<ferryx_hub::supervisor_home::SupervisorId>,
}

impl HubMoveImport {
    /// Auto-promotion's importer: never `replace_local`, so a hub holding another supervisor
    /// keeps refusing the import (only an owner's `--replace-local` move replaces it).
    fn for_promotion(
        hub_dir: std::path::PathBuf,
        machine_id: String,
        paired: Vec<ferryx_hub::checkpoint::PairedHostMapping>,
        bot: Option<ferryx_hub::supervisor_home::SupervisorId>,
    ) -> Self {
        Self {
            hub_dir,
            machine_id,
            paired,
            replace_local: false,
            bot,
        }
    }
}

#[async_trait]
impl cp::MoveImport for HubMoveImport {
    async fn preflight(&self, archive: &std::path::Path) -> Result<(), MoveError> {
        match ferryx_hub::checkpoint_import::preflight(archive, &self.hub_dir, ImportKind::Handoff)
            .await
        {
            Ok(()) => Ok(()),
            // The owner's `--replace-local` archives the local supervisor before the import.
            Err(error)
                if self.replace_local
                    && error.code() == ferryx_hub::checkpoint::SUPERVISOR_IDENTITY_MISMATCH =>
            {
                Ok(())
            }
            Err(error) => Err(MoveError::new(409, error.code(), error.to_string())),
        }
    }

    async fn import(&self, archive: &std::path::Path, kind: ImportKind) -> Result<(), MoveError> {
        let home = crate::hub_runtime::bots::home().map_err(|_| {
            MoveError::new(
                500,
                "HOME_UNRESOLVED",
                "neither HOME nor USERPROFILE names a home directory",
            )
        })?;
        // A move carries only the hosted bot's home (D11): `default` keeps its configured env
        // file, any other bot writes only `~/.ferryx/hubs/<id>/env`.
        let Some(bot) = self.bot.as_ref() else {
            return Err(MoveError::new(
                503,
                "SUPERVISOR_UNAVAILABLE",
                "the hosted supervisor bot is not configured",
            ));
        };
        let env_file = move_env_file(&home, bot, ferryx_hub::hub_env::env_file_path());
        let options = || ferryx_hub::checkpoint_import::ImportOptions {
            memory_root: home.join(".omo").join("memory").join("agents"),
            env_file: env_file.clone(),
            profile_omo_jsonc: None,
            now_ts: crate::hub_runtime::unix_now() as i64,
            write_private: ferryx_hub::checkpoint_import::default_private_writer(),
        };
        stage_import(
            archive,
            &self.hub_dir,
            &self.machine_id,
            &self.paired,
            self.replace_local,
            kind,
            options,
        )
        .await
        .map_err(|error| MoveError::new(409, &error.code, error.message))
    }

    async fn discard(&self) {
        let incoming = self
            .hub_dir
            .join(ferryx_hub::checkpoint_import::INCOMING_DB);
        if let Err(error) = tokio::fs::remove_file(&incoming).await {
            tracing::warn!(%error, "the staged checkpoint import was not discarded");
        }
    }
}

/// A refused or failed import or archive: its stable code and message.
#[derive(Debug)]
struct ReplaceError {
    code: String,
    message: String,
}

/// The live half of the restore gate: what this machine's shipped provider manifests say about
/// the provider the archive names.
///
/// The hub gate ([`ferryx_hub::checkpoint_import`]) judges only the archive's own declared facts,
/// because `ferryx-hub` cannot see this crate's manifests. This layer can, so it refuses an id
/// no shipped manifest answers to - a typo or a provider this build does not know is not
/// evidence that a conversation can be rewound. A provider that *is* shipped still has to
/// declare `rollbackConversation` for the restore to proceed, so today this refuses every
/// restore: all 16 shipped manifests declare nothing, which is the correct value, not a gap.
/// A move's hand-off ([`ImportKind::Handoff`]) is not a restore and does not run it.
///
/// An archive naming no provider (every checkpoint written before the field existed) is not
/// refused here: there is no provider to judge, and `format_version` guards the shape instead.
async fn refuse_unless_live_provider_rollback(
    archive: &std::path::Path,
) -> Result<(), ReplaceError> {
    let archive = archive.to_owned();
    let manifest = ferryx_foundation::task::spawn_blocking(move || {
        ferryx_hub::checkpoint::peek_manifest(&archive)
    })
    .await
    .map_err(|error| ReplaceError {
        code: "INTERNAL_ERROR".into(),
        message: error.to_string(),
    })?
    .map_err(|error| ReplaceError {
        code: error.code().to_owned(),
        message: error.to_string(),
    })?;
    let provider = manifest.and_then(|manifest| manifest.provider);
    let Some(provider) = provider else {
        return Ok(());
    };
    crate::agent_control::policy::authorize_provider_rollback_by_id(&provider.id).map_err(|error| {
        ReplaceError {
            code: ferryx_hub::checkpoint::CHECKPOINT_PROVIDER_ROLLBACK_UNSUPPORTED.to_owned(),
            message: error.message,
        }
    })
}

/// Todo 7's staged import into `hub_dir`. When this hub holds another supervisor (the import
/// refuses `SUPERVISOR_IDENTITY_MISMATCH`), that refusal stands unless `replace_local` (the
/// owner's explicit `--replace-local`, plan todo 13): then the local database is first
/// archived as `hub.sqlite.pre-lease-<ts>` (its open goals stay adoptable) and the import
/// runs once more. A matching identity imports without an archive. Only a
/// [`ImportKind::Restore`] passes the provider gates.
async fn stage_import(
    archive: &std::path::Path,
    hub_dir: &std::path::Path,
    machine_id: &str,
    paired: &[ferryx_hub::checkpoint::PairedHostMapping],
    replace_local: bool,
    kind: ImportKind,
    options: impl Fn() -> ferryx_hub::checkpoint_import::ImportOptions,
) -> Result<(), ReplaceError> {
    use ferryx_hub::checkpoint_import::import_kind as import;
    let failed = |error: ferryx_hub::checkpoint_import::ImportError| ReplaceError {
        code: error.code().to_owned(),
        message: error.to_string(),
    };
    if kind == ImportKind::Restore {
        refuse_unless_live_provider_rollback(archive).await?;
    }
    let refused = match import(archive, hub_dir, machine_id, paired, options(), kind).await {
        Ok(_) => return Ok(()),
        Err(error)
            if replace_local
                && error.code() == ferryx_hub::checkpoint::SUPERVISOR_IDENTITY_MISMATCH =>
        {
            error
        }
        Err(error) => return Err(failed(error)),
    };
    let dir = hub_dir.to_owned();
    let now = options().now_ts;
    let archived = ferryx_foundation::task::spawn_blocking(move || {
        ferryx_hub::adoption::archive_before_replace(&dir, now)
    })
    .await
    .map_err(|error| ReplaceError {
        code: "INTERNAL_ERROR".into(),
        message: error.to_string(),
    })?
    .map_err(|error| ReplaceError {
        code: "STORAGE".into(),
        message: error.to_string(),
    })?;
    match archived {
        Some(path) => {
            tracing::info!(archive = %path.display(), "the local supervisor was archived before its replacement")
        }
        // Already archived (or no database): the import still refuses only for another reason.
        None => tracing::debug!(error = %refused, "the local supervisor was archived before"),
    }
    import(archive, hub_dir, machine_id, paired, options(), kind)
        .await
        .map(|_| ())
        .map_err(failed)
}

/// The lease client as a move drives it.
struct HandleMoveLease {
    handle: crate::daemon::supervisor_lease_client::SupervisorLeaseHandle,
    machine_id: String,
}

#[async_trait]
impl cp::MoveLease for HandleMoveLease {
    fn machine_id(&self) -> String {
        self.machine_id.clone()
    }

    async fn query(&self) -> Option<crate::remote::protocol::SupervisorLeaseAck> {
        self.handle.query().await
    }

    async fn acquire(&self, force: bool) -> bool {
        self.handle.acquire(force).await;
        self.handle.is_holder_now()
    }

    async fn hand_back(&self, previous: &str, checkpoint: Option<&str>) -> bool {
        self.handle.hand_back(previous, checkpoint).await
    }
}

/// Moves the supervisor to this machine: `ferryx hub move-here`, the only manual move (no UI
/// or device route offers one). `by` names who asked.
/// `replace_local` (the owner's explicit `--replace-local`) archives and replaces a local
/// supervisor with another identity; without it that import is refused.
pub async fn move_supervisor_here(
    state: &RemoteGatewayState,
    hosts: &PairedHostService,
    force: bool,
    replace_local: bool,
    by: &str,
) -> Result<bool, MoveError> {
    let unavailable = || {
        MoveError::new(
            503,
            "SUPERVISOR_UNAVAILABLE",
            "the supervisor hub is not open in this daemon",
        )
    };
    let handle = crate::hub_runtime::lease_handle().ok_or_else(unavailable)?;
    let hub_dir = crate::hub_runtime::open_hub_dir().ok_or_else(unavailable)?;
    // Read once: the checkpoint store, hub directory and importer must belong to one bot.
    let bot = crate::hub_runtime::hosted_bot();
    let dir = bot
        .as_ref()
        .and_then(cp::checkpoint_dir_for)
        .ok_or_else(|| {
            MoveError::new(
                503,
                "SUPERVISOR_UNAVAILABLE",
                "the Ferryx data directory cannot be resolved",
            )
        })?;
    let machine_id = crate::hub_runtime::lease_machine_id().await;
    let paired = hosts
        .list()
        .await
        .map(|hosts| {
            hosts
                .into_iter()
                .map(|host| ferryx_hub::checkpoint::PairedHostMapping {
                    host_id: host.host_id,
                    machine_id: host.machine_id,
                })
                .collect()
        })
        .unwrap_or_default();
    let lease = HandleMoveLease {
        handle,
        machine_id: machine_id.clone(),
    };
    let importer = HubMoveImport {
        hub_dir,
        machine_id,
        paired,
        replace_local,
        bot: bot.clone(),
    };
    // A switch since `bot` was read would leave `hub_dir` naming the other bot's hub.
    if !crate::hub_runtime::admitted_is_hosted() || crate::hub_runtime::hosted_bot() != bot {
        return Err(unavailable());
    }
    let paired_hosts = holder_link::ServicePairedHosts(hosts.clone());
    let peer = PairedMovePeer {
        link: &holder_link::LINK,
        hosts: &paired_hosts,
        account: &holder_link::AccountService,
        channel: hosts,
        bot: bot.clone().ok_or_else(unavailable)?,
    };
    let peer: &dyn cp::MovePeer = &peer;
    #[cfg(any(test, feature = "test-support"))]
    let test_peer = crate::hub_runtime::bots::test_peer();
    #[cfg(any(test, feature = "test-support"))]
    let peer = test_peer.as_deref().unwrap_or(peer);
    let store = cp::CheckpointStore::new(dir);
    let moved = cp::move_here(
        &lease,
        peer,
        &importer,
        &store,
        &cp::shared(),
        force,
        crate::hub_runtime::unix_now(),
    )
    .await?;
    tracing::info!(by, moved, force, replace_local, "supervisor move requested");
    if moved {
        crate::hub_runtime::mark_committed();
    }
    crate::remote::server::agent_control_service::publish_supervisor_changed(
        state,
        json!({ "hub": "moved" }),
    );
    Ok(moved)
}

/// One import at a time. A switch aborts the takeover, not the import under it, which would
/// otherwise stage its archive after a later one.
static IMPORTING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Auto-promotion's import: the takeover the relay granted against this machine's newest
/// pulled checkpoint is staged before the hub reopens. Promotion never replaces a local supervisor
/// with another identity (only an owner's `--replace-local` move does). `own_copy`: whether the
/// hub in `hub_dir` ran the bot before.
///
/// Only a lapsed holder's report that the bot's conversation cannot go back to lets the hub go on
/// with this machine's own copy: waiting would not make it usable, and whether that report was the
/// newest state was never known. Any other failure is returned and the import stays owed.
pub async fn import_pending(hub_dir: &std::path::Path, own_copy: bool) -> Result<(), MoveError> {
    let state = cp::shared();
    let Some((id, kind)) = state.pending_import() else {
        return Ok(());
    };
    // Staged already: by the move that brought the lease here, or before an attempt that failed.
    if state.reflects(&id) {
        return Ok(());
    }
    #[cfg(any(test, feature = "test-support"))]
    crate::hub_runtime::takeover_reaches("import").await;
    let bot = crate::hub_runtime::hosted_bot();
    let Some(dir) = bot.as_ref().and_then(cp::checkpoint_dir_for) else {
        return Err(MoveError::new(
            503,
            "SUPERVISOR_UNAVAILABLE",
            "the checkpoints of the hosted supervisor bot cannot be found",
        ));
    };
    let hosts = HOSTS.read().unwrap_or_else(|e| e.into_inner()).clone();
    let paired = match hosts {
        Some(hosts) => hosts
            .list()
            .await
            .map(|hosts| {
                hosts
                    .into_iter()
                    .map(|host| ferryx_hub::checkpoint::PairedHostMapping {
                        host_id: host.host_id,
                        machine_id: host.machine_id,
                    })
                    .collect()
            })
            .unwrap_or_default(),
        None => Vec::new(),
    };
    let importer = HubMoveImport::for_promotion(
        hub_dir.to_owned(),
        crate::hub_runtime::lease_machine_id().await,
        paired,
        bot,
    );
    match import_checkpoint(&state, &cp::CheckpointStore::new(dir), &importer, &id, kind).await {
        Err(error)
            if error.code == ferryx_hub::checkpoint::CHECKPOINT_PROVIDER_ROLLBACK_UNSUPPORTED =>
        {
            tracing::warn!(code = %error.code, "promotion did not import the synced checkpoint: {}", error.message);
            state.note_import_refused(error, own_copy);
            Ok(())
        }
        imported => imported,
    }
}

/// Stages stored checkpoint `id` through `importer` as `kind` (a hand-off for a clean stop's
/// final checkpoint, see [`cp::CheckpointState::note_granted`]); on success the hub reflects it.
async fn import_checkpoint(
    state: &cp::CheckpointState,
    store: &cp::CheckpointStore,
    importer: &HubMoveImport,
    id: &str,
    kind: ImportKind,
) -> Result<(), MoveError> {
    let (importer, archive) = (importer.clone(), store.path_of(id));
    ferryx_foundation::task::spawn(async move {
        let _one = IMPORTING.lock().await;
        cp::MoveImport::import(&importer, &archive, kind).await
    })
    .await
    .unwrap_or_else(|error| Err(MoveError::new(500, "INTERNAL_ERROR", error.to_string())))?;
    state.set_own(id);
    tracing::info!(checkpoint = %id, ?kind, "promotion imported the synced checkpoint");
    Ok(())
}

/// Pairs this machine to `holder` through the holder link (an account grant when it has none,
/// at most one attempt per [`holder_link::PAIRING_RETRY`]); a no-op before the hub opened.
pub async fn pair_to_holder(holder: Holder) {
    let hosts = HOSTS.read().unwrap_or_else(|e| e.into_inner()).clone();
    let Some(hosts) = hosts else { return };
    let paired_hosts = holder_link::ServicePairedHosts(hosts);
    let _ = holder_link::LINK
        .holder_host(&holder, &paired_hosts, &holder_link::AccountService)
        .await;
}

/// A standby's replication step: pairs to the holder its lease names (an account grant when
/// this machine has none), then pulls the holder's newest checkpoint over the paired encrypted
/// channel when it is not stored here yet. True when a checkpoint of the holder is stored here
/// after it. One pull at a time ([`one_pull_at_a_time`]): the first-standby retry and the
/// publisher's periodic pull never archive this hub concurrently.
pub async fn pull_from_holder() -> bool {
    one_pull_at_a_time(pull_from_holder_now()).await
}

/// Serializes the standby pulls of this process.
static PULL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Runs `pull` once no other standby pull of this process runs.
async fn one_pull_at_a_time<F: std::future::Future>(pull: F) -> F::Output {
    let _serial = PULL.lock().await;
    pull.await
}

async fn pull_from_holder_now() -> bool {
    let Some(handle) = crate::hub_runtime::lease_handle() else {
        return false;
    };
    let hosts = HOSTS.read().unwrap_or_else(|e| e.into_inner()).clone();
    let bot = crate::hub_runtime::hosted_bot();
    let dir = bot.as_ref().and_then(cp::checkpoint_dir_for);
    let (Some(hosts), Some(bot), Some(dir)) = (hosts, bot, dir) else {
        return false;
    };
    let Some(ack) = handle.query().await else {
        return false;
    };
    let store = cp::CheckpointStore::new(dir);
    let paired_hosts = holder_link::ServicePairedHosts(hosts.clone());
    let peer = PairedMovePeer {
        link: &holder_link::LINK,
        hosts: &paired_hosts,
        account: &holder_link::AccountService,
        channel: &hosts,
        bot,
    };
    let Some(stored) = pull(
        &ack,
        &store,
        &peer,
        &cp::shared(),
        crate::hub_runtime::unix_now(),
    )
    .await
    else {
        return false;
    };
    learn_holder_identity(&store, &stored).await;
    true
}

/// Auto-promotion's pull of the checkpoint a free lease records
/// ([`crate::daemon::supervisor_lease_client::RecordedCheckpointSync`]): over the paired
/// encrypted channel, from the lease row's last holder (paired to on demand, as a standby pairs
/// to its holder) and then from the other sources this machine is already paired to, so no
/// standby pairs to every account machine. One pull at a time ([`one_pull_at_a_time`]).
pub struct PeerCheckpointSync;

#[async_trait]
impl crate::daemon::supervisor_lease_client::RecordedCheckpointSync for PeerCheckpointSync {
    async fn sync(
        &self,
        recorded: &str,
        holder: Option<String>,
        peers: Vec<String>,
        me: &str,
    ) -> Option<cp::StoredCheckpoint> {
        one_pull_at_a_time(sync_recorded_now(recorded, holder, peers, me)).await
    }
}

async fn sync_recorded_now(
    recorded: &str,
    holder: Option<String>,
    peers: Vec<String>,
    me: &str,
) -> Option<cp::StoredCheckpoint> {
    let hosts = installed_hosts()?;
    let bot = crate::hub_runtime::hosted_bot()?;
    let store = cp::CheckpointStore::new(cp::checkpoint_dir_for(&bot)?);
    let now = crate::hub_runtime::unix_now();
    if let Some(stored) = restore_newest(&store, recorded, now).await {
        return Some(stored);
    }
    let paired: Vec<String> = hosts
        .list()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|host| host.machine_id)
        .collect();
    let sources: Vec<String> = holder
        .iter()
        .cloned()
        .chain(
            peers
                .into_iter()
                .filter(|peer| paired.contains(peer) && Some(peer) != holder.as_ref()),
        )
        .collect();
    let paired_hosts = holder_link::ServicePairedHosts(hosts.clone());
    let peer = RecordedSources {
        holder,
        link_peer: PairedMovePeer {
            link: &holder_link::LINK,
            hosts: &paired_hosts,
            account: &holder_link::AccountService,
            channel: &hosts,
            bot,
        },
    };
    cp::pull_recorded_from(&peer, &store, &sources, me, recorded, now).await
}

/// Where a recorded checkpoint is pulled from: the lease row's last holder through the holder
/// link (paired to on demand, and followed, as a standby follows its holder), any other machine
/// through a link of its own ([`source_link`]), so the holder link keeps following the holder and
/// a refused grant is repaired there too.
struct RecordedSources<'a> {
    holder: Option<String>,
    link_peer: PairedMovePeer<'a>,
}

/// The link to a machine that may have a recorded checkpoint and is not its last holder, kept so
/// its repair backoff holds from one pull to the next.
fn source_link(machine_id: &str) -> std::sync::Arc<HolderLink> {
    static LINKS: parking_lot::Mutex<
        std::collections::BTreeMap<String, std::sync::Arc<HolderLink>>,
    > = parking_lot::Mutex::new(std::collections::BTreeMap::new());
    let mut links = LINKS.lock();
    let link = links
        .entry(machine_id.to_owned())
        .or_insert_with(|| std::sync::Arc::new(HolderLink::new()));
    std::sync::Arc::clone(link)
}

/// What is left to do when the machine with the state keeps refusing this machine's grant.
const GRANT_REFUSED_ADVICE: &str = "this machine asks the account for a new pairing by itself; if \
     this stays, allow this machine in the agent control settings there";

#[async_trait]
impl cp::MovePeer for RecordedSources<'_> {
    async fn release_to(&self, _holder: &str, _target: &str) -> Result<Option<String>, MoveError> {
        Err(MoveError::new(
            500,
            "INTERNAL_ERROR",
            "a checkpoint pull releases nothing",
        ))
    }

    async fn fetch(&self, source: &str) -> Result<(String, Vec<u8>), MoveError> {
        if self.holder.as_deref() == Some(source) {
            let fetched = self.link_peer.fetch(source).await;
            let link = self.link_peer.link;
            // Within the repair backoff the link reports a refused machine as unreachable.
            let refused = fetched
                .as_ref()
                .is_err_and(|error| error.status == 403 || link.grant_refused());
            cp::shared().note_source_refusal(refused.then(|| {
                cp::SourceRefusal {
                    machine_id: source.to_owned(),
                    advice: link
                        .pairing_reason()
                        .unwrap_or(GRANT_REFUSED_ADVICE)
                        .to_owned(),
                }
            }));
            return fetched;
        }
        let link = source_link(source);
        let peer = PairedMovePeer {
            link: &link,
            hosts: self.link_peer.hosts,
            account: self.link_peer.account,
            channel: self.link_peer.channel,
            bot: self.link_peer.bot.clone(),
        };
        peer.fetch(source).await
    }
}

/// One pull of `holder`'s checkpoint of `bot` the way auto-promotion does it, over `channel`.
#[cfg(any(test, feature = "test-support"))]
pub async fn fetch_recorded_over(
    link: &HolderLink,
    hosts: &dyn PairedHosts,
    account: &dyn AccountGrants,
    channel: &dyn SecureChannel,
    bot: ferryx_hub::supervisor_home::SupervisorId,
    holder: &str,
) -> Result<(String, Vec<u8>), MoveError> {
    let sources = RecordedSources {
        holder: Some(holder.to_owned()),
        link_peer: PairedMovePeer {
            link,
            hosts,
            account,
            channel,
            bot,
        },
    };
    cp::MovePeer::fetch(&sources, holder).await
}

/// Checkpoint `id` when it is stored here already (an earlier pull), saved again so it is
/// this machine's newest; `None` when it is not stored.
async fn restore_newest(
    store: &cp::CheckpointStore,
    id: &str,
    now: u64,
) -> Option<cp::StoredCheckpoint> {
    let (store, id) = (store.clone(), id.to_owned());
    ferryx_foundation::task::spawn_blocking(move || {
        let found = store.find(&id)?;
        let bytes = std::fs::read(store.path_of(&id)).ok()?;
        store.save(&id, &bytes, now, found.pulled).ok()
    })
    .await
    .ok()
    .flatten()
}

/// The checkpoint a held lease (`ack`) records, stored here: found, or fetched from the holder
/// through `peer` and saved (then this machine's newest in `state`). A lease held by another
/// machine first pairs this machine to that holder, whether or not it records a checkpoint
/// yet, so a standby pairs as soon as it learns the holder. `None` when the lease is not held,
/// pairing failed, the lease records no checkpoint, or the pull failed.
async fn pull(
    ack: &crate::remote::protocol::SupervisorLeaseAck,
    store: &cp::CheckpointStore,
    peer: &PairedMovePeer<'_>,
    state: &cp::CheckpointState,
    now: u64,
) -> Option<String> {
    if ack.outcome != crate::remote::protocol::SupervisorLeaseOutcome::Refused {
        return None;
    }
    let holder = ack.holder_machine_id.as_deref()?;
    if let Err(error) = peer.ensure_paired(holder).await {
        tracing::debug!(code = %error.code, "not paired to the supervisor holder: {}", error.message);
        return None;
    }
    let recorded = ack.checkpoint_id.clone()?;
    let (lookup, id) = (store.clone(), recorded.clone());
    if ferryx_foundation::task::spawn_blocking(move || lookup.find(&id).is_some())
        .await
        .unwrap_or(false)
    {
        return Some(recorded);
    }
    match cp::MovePeer::fetch(peer, holder).await {
        Ok((id, bytes)) => match cp::save_blocking(store, &id, bytes, now).await {
            Ok(saved) => {
                state.set_local(Some(saved));
                Some(id)
            }
            Err(error) => {
                tracing::warn!(code = %error.code, "pulled supervisor checkpoint not stored: {}", error.message);
                None
            }
        },
        Err(error) => {
            tracing::debug!(code = %error.code, "supervisor checkpoint not pulled: {}", error.message);
            None
        }
    }
}

/// The supervisor id of the holder, from the newest holder checkpoint this standby stored;
/// `None` until one was read.
static HOLDER_SUPERVISOR_ID: std::sync::RwLock<Option<String>> = std::sync::RwLock::new(None);

/// The holder's supervisor id as this standby last learned it from the holder's checkpoint;
/// before any pull since this daemon started, the one the newest pulled checkpoint stored here
/// names. `None` when no holder checkpoint was read.
pub async fn known_holder_supervisor_id() -> Option<String> {
    if let Some(known) = HOLDER_SUPERVISOR_ID
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
    {
        return Some(known);
    }
    let dir = cp::checkpoint_dir()?;
    ferryx_foundation::task::spawn_blocking(move || {
        let store = cp::CheckpointStore::new(dir);
        let newest = store.newest().filter(|entry| entry.pulled)?;
        ferryx_hub::adoption::checkpoint_supervisor_id(&store.path_of(&newest.id))
            .ok()
            .flatten()
    })
    .await
    .ok()
    .flatten()
}

/// Reads the supervisor id stored checkpoint `id` names (the holder's identity), records it
/// and archives this hub when it holds another identity (plan todo 13). A checkpoint without
/// an identity, or one that cannot be read, leaves the holder's identity unknown: nothing is
/// archived.
async fn learn_holder_identity(store: &cp::CheckpointStore, id: &str) {
    let path = store.path_of(id);
    let read = ferryx_foundation::task::spawn_blocking(move || {
        ferryx_hub::adoption::checkpoint_supervisor_id(&path)
    })
    .await;
    let supervisor_id = match read {
        Ok(Ok(Some(supervisor_id))) => supervisor_id,
        Ok(Ok(None)) => return,
        Ok(Err(error)) => {
            tracing::warn!(%error, "the holder's supervisor id could not be read from its checkpoint");
            return;
        }
        Err(error) => {
            tracing::warn!(%error, "the holder checkpoint read task failed");
            return;
        }
    };
    *HOLDER_SUPERVISOR_ID
        .write()
        .unwrap_or_else(|e| e.into_inner()) = Some(supervisor_id.clone());
    crate::hub_runtime::archive_for_holder(&supervisor_id).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paired_host::client::ClientError;
    use crate::supervisor_checkpoint::{CheckpointState, CheckpointStore, MoveImport};
    use std::path::{Path, PathBuf};

    const NOW: i64 = 1_800_000_000;

    /// A hub database in `dir` whose supervisor belongs to `owner` (a fresh supervisor id).
    async fn hub_with_owner(dir: &Path, owner: &str) -> ferryx_hub::goals::SqlitePool {
        std::fs::create_dir_all(dir).unwrap();
        let pool = ferryx_hub::storage::connect(&dir.join("hub.sqlite"))
            .await
            .unwrap();
        ferryx_hub::supervisor::provision_owner(
            &pool,
            owner,
            "ferryx",
            "github.com/example/ferryx",
            "host-a",
            "/repo/.git",
        )
        .await
        .unwrap();
        pool
    }

    /// Machine A's hub (same owner, its own supervisor id) exported to a checkpoint archive.
    async fn exported_checkpoint(root: &Path) -> PathBuf {
        let source = root.join("source");
        let pool = hub_with_owner(&source, "owner:u1").await;
        let exported = ferryx_hub::checkpoint::export(
            &pool,
            &ferryx_hub::checkpoint::ExportRequest::new(
                source.clone(),
                "machine-a".into(),
                root.join("checkpoint.tar.zst"),
                ferryx_hub::checkpoint_import::default_private_writer(),
            ),
        )
        .await
        .unwrap();
        pool.close().await;
        exported.path
    }

    fn import_options(
        root: &Path,
        target: &Path,
    ) -> impl Fn() -> ferryx_hub::checkpoint_import::ImportOptions {
        let (memory_root, env_file) = (root.join("memory-agents"), target.join("env"));
        move || ferryx_hub::checkpoint_import::ImportOptions {
            memory_root: memory_root.clone(),
            env_file: env_file.clone(),
            profile_omo_jsonc: None,
            now_ts: NOW,
            write_private: ferryx_hub::checkpoint_import::default_private_writer(),
        }
    }

    /// The main archive files in `dir` (an archive's `-wal` copy is not another archive).
    fn archives(dir: &Path) -> usize {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| {
                name.starts_with(ferryx_hub::adoption::ARCHIVE_PREFIX) && !name.ends_with("-wal")
            })
            .count()
    }

    /// The owner's `--replace-local`: a local supervisor that has another identity is archived
    /// before the import (todo 13's `archive_before_replace`), then the checkpoint is staged.
    #[tokio::test]
    async fn a_replace_local_move_onto_another_local_supervisor_archives_it_before_the_import() {
        let root = tempfile::tempdir().unwrap();
        let exported = exported_checkpoint(root.path()).await;
        let target = root.path().join("target");
        hub_with_owner(&target, "owner:u1").await.close().await;

        stage_import(
            &exported,
            &target,
            "machine-b",
            &[],
            true,
            ImportKind::Handoff,
            import_options(root.path(), &target),
        )
        .await
        .unwrap();

        assert!(
            target
                .join(format!("{}{NOW}", ferryx_hub::adoption::ARCHIVE_PREFIX))
                .is_file(),
            "archived first"
        );
        assert!(
            target
                .join(ferryx_hub::checkpoint_import::INCOMING_DB)
                .exists(),
            "the checkpoint is staged"
        );
        assert_eq!(archives(&target), 1);
    }

    /// Without `--replace-local` todo 7's identity refusal stands: nothing archived or staged.
    #[tokio::test]
    async fn a_move_onto_another_local_supervisor_without_replace_local_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let exported = exported_checkpoint(root.path()).await;
        let target = root.path().join("target");
        hub_with_owner(&target, "owner:u1").await.close().await;

        let error = stage_import(
            &exported,
            &target,
            "machine-b",
            &[],
            false,
            ImportKind::Handoff,
            import_options(root.path(), &target),
        )
        .await
        .unwrap_err();

        assert_eq!(
            error.code,
            ferryx_hub::checkpoint::SUPERVISOR_IDENTITY_MISMATCH
        );
        assert_eq!(archives(&target), 0, "nothing archived");
        assert!(
            !target
                .join(ferryx_hub::checkpoint_import::INCOMING_DB)
                .exists(),
            "nothing staged"
        );
    }

    /// Machine A's hub exported and stored as a pulled checkpoint; returns its id.
    async fn stored_checkpoint(root: &Path, store: &CheckpointStore) -> String {
        let source = root.join("source");
        let pool = hub_with_owner(&source, "slack:T1:U-owner").await;
        let request = ferryx_hub::checkpoint::ExportRequest::new(
            source,
            "mach-a".to_owned(),
            root.join("export.tar.zst"),
            ferryx_hub::checkpoint_import::default_private_writer(),
        );
        let exported = ferryx_hub::checkpoint::export(&pool, &request)
            .await
            .unwrap();
        pool.close().await;
        let bytes = std::fs::read(&exported.path).unwrap();
        store
            .save(&exported.checkpoint_id, &bytes, 1_000, true)
            .unwrap()
            .id
    }

    fn importer(hub_dir: PathBuf) -> HubMoveImport {
        HubMoveImport {
            hub_dir,
            machine_id: "mach-b".to_owned(),
            paired: Vec::new(),
            replace_local: false,
            bot: Some(ferryx_hub::supervisor_home::SupervisorId::default()),
        }
    }

    #[tokio::test]
    async fn a_promotion_import_stages_the_synced_checkpoint_in_the_hub_dir() {
        let root = tempfile::tempdir().unwrap();
        let store = CheckpointStore::new(root.path().join(cp::CHECKPOINT_DIR));
        let id = stored_checkpoint(root.path(), &store).await;
        let hub_dir = root.path().join("hub");
        std::fs::create_dir_all(&hub_dir).unwrap();
        let (state, importer) = (CheckpointState::default(), importer(hub_dir.clone()));

        assert_eq!(
            import_checkpoint(&state, &store, &importer, &id, ImportKind::Restore).await,
            Ok(())
        );

        let incoming = hub_dir.join(ferryx_hub::checkpoint_import::INCOMING_DB);
        assert!(
            incoming.exists(),
            "the checkpoint is staged for the next hub open"
        );
        assert!(state.reflects(&id));
        importer.discard().await;
        assert!(
            !incoming.exists(),
            "a discarded import leaves nothing staged"
        );
    }

    #[tokio::test]
    async fn a_promotion_import_into_a_hub_with_another_supervisor_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let store = CheckpointStore::new(root.path().join(cp::CHECKPOINT_DIR));
        let id = stored_checkpoint(root.path(), &store).await;
        let hub_dir = root.path().join("hub");
        hub_with_owner(&hub_dir, "slack:T2:U-other")
            .await
            .close()
            .await;
        let (state, importer) = (CheckpointState::default(), importer(hub_dir.clone()));

        let error = import_checkpoint(&state, &store, &importer, &id, ImportKind::Restore)
            .await
            .unwrap_err();

        assert_eq!(
            (error.status, error.code.as_str()),
            (409, ferryx_hub::checkpoint::SUPERVISOR_IDENTITY_MISMATCH)
        );
        assert!(
            !hub_dir
                .join(ferryx_hub::checkpoint_import::INCOMING_DB)
                .exists(),
            "nothing staged"
        );
        assert!(!state.reflects(&id));
    }

    #[tokio::test]
    async fn an_import_without_a_hosted_bot_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let hub_dir = root.path().join("hub");
        let importer = HubMoveImport {
            bot: None,
            ..importer(hub_dir.clone())
        };

        let error = cp::MoveImport::import(
            &importer,
            &root.path().join("checkpoint.tar.zst"),
            ImportKind::Restore,
        )
        .await
        .unwrap_err();

        assert_eq!(
            (error.status, error.code.as_str()),
            (503, "SUPERVISOR_UNAVAILABLE")
        );
        assert!(!hub_dir.exists(), "nothing staged");
    }

    /// Promotion's own importer never replaces the local supervisor: a hub with another
    /// identity is neither archived nor staged over.
    #[tokio::test]
    async fn the_promotion_importer_never_replaces_a_local_supervisor() {
        let root = tempfile::tempdir().unwrap();
        let store = CheckpointStore::new(root.path().join(cp::CHECKPOINT_DIR));
        let id = stored_checkpoint(root.path(), &store).await;
        let hub_dir = root.path().join("hub");
        hub_with_owner(&hub_dir, "slack:T2:U-other")
            .await
            .close()
            .await;
        let importer = HubMoveImport::for_promotion(
            hub_dir.clone(),
            "mach-b".to_owned(),
            Vec::new(),
            Some(ferryx_hub::supervisor_home::SupervisorId::default()),
        );
        assert!(!importer.replace_local);

        let error = import_checkpoint(
            &CheckpointState::default(),
            &store,
            &importer,
            &id,
            ImportKind::Restore,
        )
        .await
        .unwrap_err();

        assert_eq!(
            error.code,
            ferryx_hub::checkpoint::SUPERVISOR_IDENTITY_MISMATCH
        );
        assert_eq!(
            archives(&hub_dir),
            0,
            "the local supervisor was not archived"
        );
        assert!(
            !hub_dir
                .join(ferryx_hub::checkpoint_import::INCOMING_DB)
                .exists(),
            "nothing staged"
        );
    }

    #[test]
    fn the_paired_channel_maps_an_unreachable_holder_and_keeps_refusal_codes() {
        let unreachable = ClientError {
            code: "HOST_UNAVAILABLE".into(),
            machine_error: None,
            request_id: None,
            ambiguous: false,
        };
        assert_eq!(peer_error(unreachable).code, cp::HOLDER_UNREACHABLE);
        let refused = ClientError {
            code: "SUPERVISOR_STANDBY".into(),
            machine_error: Some(Box::new(crate::remote::machine_protocol::MachineError {
                code: cp::SUPERVISOR_STANDBY.into(),
                message: "another machine runs the supervisor".into(),
                retryable: false,
                request_id: "r1".into(),
                details: Default::default(),
            })),
            request_id: None,
            ambiguous: false,
        };
        let error = peer_error(refused);
        assert_eq!(
            (error.status, error.code.as_str()),
            (502, cp::SUPERVISOR_STANDBY)
        );

        let body = br#"{"error":{"code":"SUPERVISOR_STANDBY","message":"held"}}"#;
        let error = peer_refusal(409, body);
        assert_eq!(
            (error.status, error.code.as_str(), error.message.as_str()),
            (409, cp::SUPERVISOR_STANDBY, "held")
        );
        assert_eq!(peer_refusal(500, b"not json").code, "HOLDER_REFUSED");
    }

    use crate::hub_runtime::holder_link::tests::{FakeAccount, FakeHosts};
    use crate::remote::protocol::{SupervisorLeaseAck, SupervisorLeaseOutcome};

    /// The holder's encrypted channel as `supervisor_secure_request` behaves: only a machine
    /// with a machine-scope paired host in `hosts` is reached (else HOST_UNAVAILABLE); it
    /// serves `archive` as its newest checkpoint. Requests are recorded. While `forbid` is
    /// above zero the holder answers 403 FORBIDDEN (a grant without the account's marker).
    struct FakeChannel<'a> {
        hosts: &'a FakeHosts,
        archive: Vec<u8>,
        requests: parking_lot::Mutex<Vec<String>>,
        forbid: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl SecureChannel for FakeChannel<'_> {
        async fn request(
            &self,
            machine_id: &str,
            method: &str,
            path: &str,
            _body: Option<&[u8]>,
            _limit: usize,
        ) -> Result<HttpResponse, ClientError> {
            let paired = self.hosts.hosts.lock().iter().any(|host| {
                host.machine_id == machine_id
                    && host.grant_scope == crate::paired_host::inventory::GrantScope::Machine
            });
            if !paired {
                return Err(ClientError::local("HOST_UNAVAILABLE"));
            }
            // The capability probe is neither recorded nor refused: these tests count requests
            // about the checkpoint itself, on a peer without `supervisorBotsV1`.
            if path == "/api/v1/capabilities" {
                return Ok(HttpResponse {
                    status: 200,
                    headers: Vec::new(),
                    body: br#"{"capabilities":[]}"#.to_vec(),
                });
            }
            self.requests.lock().push(format!("{method} {path}"));
            if self.forbid.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                self.forbid
                    .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                return Ok(HttpResponse {
                    status: 403,
                    headers: Vec::new(),
                    body: br#"{"error":{"code":"FORBIDDEN","message":"agent control is off","details":{"refusal":"agentControl"}}}"#.to_vec(),
                });
            }
            Ok(HttpResponse {
                status: 200,
                headers: vec![(
                    cp::CHECKPOINT_ID_HEADER.to_owned(),
                    cp::checkpoint_id_of(&self.archive),
                )],
                body: self.archive.clone(),
            })
        }
    }

    /// The relay's answer to a standby's query: held by `mach-b`, recording `checkpoint`.
    fn held_by_b(checkpoint: &str) -> SupervisorLeaseAck {
        SupervisorLeaseAck {
            request_id: "q".into(),
            outcome: SupervisorLeaseOutcome::Refused,
            fence: Some(3),
            holder_machine_id: Some("mach-b".into()),
            holder_label: Some("Laptop B".into()),
            expires_in_secs: None,
            previous_expires_in_secs: None,
            checkpoint_id: Some(checkpoint.to_owned()),
            account_machine_count: Some(2),
            reason_code: Some("LEASE_HELD".into()),
            lease_capable_machines: None,
            account_lease_machines: None,
            released: None,
            no_holder: None,
        }
    }

    /// Plan task 5: a standby with no paired host for the holder its lease ack names redeems
    /// an account grant on it, then pulls and stores the holder's checkpoint.
    #[tokio::test]
    async fn a_standby_unpaired_to_the_holder_redeems_a_grant_and_then_pulls_its_checkpoint() {
        let root = tempfile::tempdir().unwrap();
        let store = CheckpointStore::new(root.path().join(cp::CHECKPOINT_DIR));
        let (link, hosts, state) = (
            HolderLink::new(),
            FakeHosts::default(),
            CheckpointState::default(),
        );
        let account = FakeAccount {
            session: true,
            grants: parking_lot::Mutex::new(Vec::new()),
        };
        let channel = FakeChannel {
            hosts: &hosts,
            archive: b"holder checkpoint".to_vec(),
            requests: Default::default(),
            forbid: Default::default(),
        };
        let id = cp::checkpoint_id_of(&channel.archive);
        let peer = PairedMovePeer {
            link: &link,
            hosts: &hosts,
            account: &account,
            channel: &channel,
            bot: ferryx_hub::supervisor_home::SupervisorId::default(),
        };

        let pulled = pull(&held_by_b(&id), &store, &peer, &state, 1_000).await;

        assert_eq!(pulled.as_deref(), Some(id.as_str()));
        assert_eq!(
            *account.grants.lock(),
            vec!["mach-b".to_owned()],
            "one account grant on the holder"
        );
        assert_eq!(*hosts.redeemed.lock(), vec!["mach-b".to_owned()]);
        assert_eq!(
            *channel.requests.lock(),
            vec!["GET /api/v1/supervisor/checkpoint".to_owned()]
        );
        assert!(
            store.find(&id).is_some_and(|stored| stored.pulled),
            "the holder's checkpoint is stored here"
        );
        assert_eq!(state.local().map(|local| local.id), Some(id));
        assert_eq!(link.pairing_state(), "paired");
    }

    /// A refused redeem leaves "not paired to holder" and is not attempted again inside the
    /// pairing backoff; once it has passed, the next pull tries again.
    #[tokio::test(start_paused = true)]
    async fn a_failed_redeem_is_not_retried_inside_the_pairing_backoff() {
        let root = tempfile::tempdir().unwrap();
        let store = CheckpointStore::new(root.path().join(cp::CHECKPOINT_DIR));
        let (link, state) = (HolderLink::new(), CheckpointState::default());
        let hosts = FakeHosts {
            refuse_redeem: true,
            ..FakeHosts::default()
        };
        let account = FakeAccount {
            session: true,
            grants: parking_lot::Mutex::new(Vec::new()),
        };
        let channel = FakeChannel {
            hosts: &hosts,
            archive: b"holder checkpoint".to_vec(),
            requests: Default::default(),
            forbid: Default::default(),
        };
        let ack = held_by_b(&cp::checkpoint_id_of(&channel.archive));
        let peer = PairedMovePeer {
            link: &link,
            hosts: &hosts,
            account: &account,
            channel: &channel,
            bot: ferryx_hub::supervisor_home::SupervisorId::default(),
        };

        assert_eq!(pull(&ack, &store, &peer, &state, 1_000).await, None);
        assert_eq!(hosts.redeemed.lock().len(), 1);
        assert_eq!(link.pairing_state(), "not paired to holder");

        tokio::time::advance(holder_link::PAIRING_RETRY - std::time::Duration::from_secs(1)).await;
        assert_eq!(pull(&ack, &store, &peer, &state, 1_001).await, None);
        assert_eq!(
            account.grants.lock().len(),
            1,
            "no second grant inside the backoff"
        );
        assert_eq!(
            hosts.redeemed.lock().len(),
            1,
            "no second redeem inside the backoff"
        );
        assert_eq!(link.pairing_state(), "not paired to holder");

        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        assert_eq!(pull(&ack, &store, &peer, &state, 1_002).await, None);
        assert_eq!(
            hosts.redeemed.lock().len(),
            2,
            "tried again once the backoff passed"
        );
        assert!(
            channel.requests.lock().is_empty(),
            "nothing was requested from an unpaired holder"
        );
        assert!(state.local().is_none());
    }

    /// Q6: a holder that has not published a checkpoint yet is still paired to at once; only
    /// the pull waits for a recorded checkpoint.
    #[tokio::test]
    async fn a_lease_held_without_a_checkpoint_still_pairs_the_standby_to_the_holder() {
        let root = tempfile::tempdir().unwrap();
        let store = CheckpointStore::new(root.path().join(cp::CHECKPOINT_DIR));
        let (link, hosts, state) = (
            HolderLink::new(),
            FakeHosts::default(),
            CheckpointState::default(),
        );
        let account = FakeAccount {
            session: true,
            grants: parking_lot::Mutex::new(Vec::new()),
        };
        let channel = FakeChannel {
            hosts: &hosts,
            archive: b"holder checkpoint".to_vec(),
            requests: Default::default(),
            forbid: Default::default(),
        };
        let peer = PairedMovePeer {
            link: &link,
            hosts: &hosts,
            account: &account,
            channel: &channel,
            bot: ferryx_hub::supervisor_home::SupervisorId::default(),
        };
        let ack = SupervisorLeaseAck {
            checkpoint_id: None,
            ..held_by_b("unused")
        };

        assert_eq!(
            pull(&ack, &store, &peer, &state, 1_000).await,
            None,
            "nothing to pull yet"
        );

        assert_eq!(
            *account.grants.lock(),
            vec!["mach-b".to_owned()],
            "one account grant on the holder"
        );
        assert_eq!(*hosts.redeemed.lock(), vec!["mach-b".to_owned()]);
        assert_eq!(link.pairing_state(), "paired");
        assert!(
            channel.requests.lock().is_empty(),
            "no checkpoint was requested"
        );
        assert!(state.local().is_none());
    }

    /// MAJOR-A: a standby already paired to the holder by the desktop (a grant without the
    /// account's machine marker) gets 403 on the checkpoint pull while agent control is off.
    /// It redeems exactly one fresh account grant and the pull succeeds on the retry.
    #[tokio::test]
    async fn a_forbidden_checkpoint_pull_redeems_one_fresh_grant_and_succeeds_on_the_retry() {
        let root = tempfile::tempdir().unwrap();
        let store = CheckpointStore::new(root.path().join(cp::CHECKPOINT_DIR));
        let (link, hosts, state) = (
            HolderLink::new(),
            FakeHosts::default(),
            CheckpointState::default(),
        );
        hosts
            .hosts
            .lock()
            .push(crate::hub_runtime::holder_link::tests::host(
                "mach-b",
                crate::paired_host::inventory::AuthStatus::Paired,
            ));
        let account = FakeAccount {
            session: true,
            grants: parking_lot::Mutex::new(Vec::new()),
        };
        let channel = FakeChannel {
            hosts: &hosts,
            archive: b"holder checkpoint".to_vec(),
            requests: Default::default(),
            forbid: std::sync::atomic::AtomicUsize::new(1),
        };
        let id = cp::checkpoint_id_of(&channel.archive);
        let peer = PairedMovePeer {
            link: &link,
            hosts: &hosts,
            account: &account,
            channel: &channel,
            bot: ferryx_hub::supervisor_home::SupervisorId::default(),
        };

        let pulled = pull(&held_by_b(&id), &store, &peer, &state, 1_000).await;

        assert_eq!(pulled.as_deref(), Some(id.as_str()));
        assert_eq!(
            *account.grants.lock(),
            vec!["mach-b".to_owned()],
            "exactly one account grant"
        );
        assert_eq!(
            *hosts.redeemed.lock(),
            vec!["mach-b".to_owned()],
            "exactly one redeem"
        );
        assert_eq!(
            *channel.requests.lock(),
            vec![
                "GET /api/v1/supervisor/checkpoint".to_owned(),
                "GET /api/v1/supervisor/checkpoint".to_owned()
            ],
            "the refused pull and its one retry"
        );
        assert_eq!(link.pairing_state(), "paired");
    }

    /// F4 MINOR-1: a 403 FORBIDDEN without the agent-control marker (e.g. a view-only or
    /// excluded device) is the holder's answer: reported, never repaired.
    #[test]
    fn only_the_marked_agent_control_refusal_counts_as_one() {
        let response = |status: u16, body: &[u8]| HttpResponse {
            status,
            headers: Vec::new(),
            body: body.to_vec(),
        };
        let marked =
            br#"{"error":{"code":"FORBIDDEN","message":"m","details":{"refusal":"agentControl"}}}"#;
        assert!(agent_control_refusal(&response(403, marked)));
        assert!(!agent_control_refusal(&response(
            403,
            br#"{"error":{"code":"FORBIDDEN","message":"m"}}"#
        )));
        assert!(!agent_control_refusal(&response(
            403,
            br#"{"error":{"code":"FORBIDDEN","message":"m","details":{"refusal":"other"}}}"#
        )));
        assert!(!agent_control_refusal(&response(409, marked)));
    }

    /// A release-to the holder keeps refusing with 403 is reported, not looped on: one fresh
    /// grant, one retry, and a second call inside the backoff redeems nothing more.
    #[tokio::test(start_paused = true)]
    async fn a_release_to_that_stays_forbidden_redeems_once_and_does_not_loop() {
        let (link, hosts) = (HolderLink::new(), FakeHosts::default());
        hosts
            .hosts
            .lock()
            .push(crate::hub_runtime::holder_link::tests::host(
                "mach-b",
                crate::paired_host::inventory::AuthStatus::Paired,
            ));
        let account = FakeAccount {
            session: true,
            grants: parking_lot::Mutex::new(Vec::new()),
        };
        let channel = FakeChannel {
            hosts: &hosts,
            archive: Vec::new(),
            requests: Default::default(),
            forbid: std::sync::atomic::AtomicUsize::new(usize::MAX),
        };
        let peer = PairedMovePeer {
            link: &link,
            hosts: &hosts,
            account: &account,
            channel: &channel,
            bot: ferryx_hub::supervisor_home::SupervisorId::default(),
        };

        let error = cp::MovePeer::release_to(&peer, "mach-b", "mach-a")
            .await
            .unwrap_err();
        assert_eq!((error.status, error.code.as_str()), (403, "FORBIDDEN"));
        assert_eq!(hosts.redeemed.lock().len(), 1);
        assert_eq!(
            channel.requests.lock().len(),
            2,
            "the refused call and one retry"
        );

        let error = cp::MovePeer::release_to(&peer, "mach-b", "mach-a")
            .await
            .unwrap_err();
        assert_eq!(error.code, "FORBIDDEN");
        assert_eq!(
            account.grants.lock().len(),
            1,
            "no second grant inside the backoff"
        );
        assert_eq!(
            hosts.redeemed.lock().len(),
            1,
            "no second redeem inside the backoff"
        );
        assert_eq!(
            channel.requests.lock().len(),
            3,
            "one more call on the fresh grant, no retry"
        );

        let error = cp::MovePeer::release_to(&peer, "mach-b", "mach-a")
            .await
            .unwrap_err();
        assert_eq!(
            error.code,
            cp::HOLDER_UNREACHABLE,
            "the refused grant is set aside inside the backoff"
        );
        assert_eq!(hosts.redeemed.lock().len(), 1);
        assert_eq!(
            channel.requests.lock().len(),
            3,
            "nothing is sent on a refused grant"
        );
    }

    /// F3: two standby pulls of this process never overlap.
    #[tokio::test]
    async fn standby_pulls_run_one_at_a_time() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let running = std::sync::Arc::new(AtomicUsize::new(0));
        let overlapped = std::sync::Arc::new(AtomicBool::new(false));
        let pull = |running: std::sync::Arc<AtomicUsize>,
                    overlapped: std::sync::Arc<AtomicBool>| async move {
            if running.fetch_add(1, Ordering::SeqCst) > 0 {
                overlapped.store(true, Ordering::SeqCst);
            }
            // Gives the other pull every chance to enter while this one runs.
            for _ in 0..16 {
                tokio::task::yield_now().await;
            }
            running.fetch_sub(1, Ordering::SeqCst);
        };
        let first = one_pull_at_a_time(pull(running.clone(), overlapped.clone()));
        let second = one_pull_at_a_time(pull(running.clone(), overlapped.clone()));
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(first, second)
        })
        .await
        .expect("bounded");
        assert!(!overlapped.load(Ordering::SeqCst), "the pulls overlapped");
    }

    // ---- the provider a checkpoint names (T4's gate, fed by a real writer) ----

    /// The production writer resolves the supervisor conversation's provider from the shipped
    /// manifests, and that provider is one the restore gates can actually judge.
    ///
    /// This is the fact the audit found missing: `manifest.provider` used to have no production
    /// writer, so both gates only ever saw `None` from a real archive. An id, a declared
    /// capability and an id the gate resolves (rather than refusing as unknown) are what make the
    /// refusal reachable.
    #[test]
    fn the_exporter_names_a_provider_the_gates_can_judge() {
        // The supervisor's own turns run on the retained `mhc` engine, which the registry files
        // as `maho` (its command name), not as omo.
        assert_eq!(
            crate::agent_detect::registry::resolve("mhc").map(|spec| spec.id),
            Some("maho"),
            "the supervisor engine is maho's binary"
        );
        let provider = crate::supervisor_checkpoint::supervisor_conversation_provider()
            .expect("the supervisor conversation has a provider");
        // `maho` has no manifest of its own: it runs omo's TUI, so omo.toml describes those
        // screens. Both gates resolve ids against the manifests, so the archive must name the
        // manifest id; recording the registry id would name a provider no manifest answers to.
        assert_eq!(
            provider.id, "omo",
            "maho runs omo's TUI, so omo's manifest is the one that answers for it"
        );
        assert!(
            crate::agent_detect::registry::launch_binary("omo", "mhc").is_some(),
            "mhc is omo's launcher variant too, which is why omo's manifest covers the pane"
        );
        assert!(
            crate::agent_detect::provider_adapter(&provider.id).is_some(),
            "the recorded id is one the shipped manifests answer to, so the gate can judge it"
        );
        // T3: every shipped manifest declares nothing, so the honest value today is `false`. When
        // a provider measures rollback this assertion flips with it, which is the signal that the
        // refusal below stops firing - never a silent change.
        assert!(
            !provider.rollback_conversation,
            "no shipped manifest declares rollbackConversation yet"
        );
    }

    /// The whole chain on a real archive: export through the same writer the checkpoint publisher
    /// uses, read the manifest back with the reader the gate uses, refuse it. Nothing here edits
    /// archive bytes.
    #[tokio::test]
    async fn a_real_export_names_its_provider_and_the_live_gate_refuses_the_restore() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let pool = hub_with_owner(&source, "owner:u1").await;
        let archive = root.path().join("checkpoint.tar.zst");
        let mut request = ferryx_hub::checkpoint::ExportRequest::new(
            source.clone(),
            "machine-a".into(),
            archive.clone(),
            ferryx_hub::checkpoint_import::default_private_writer(),
        );
        // Exactly what `publish_checkpoint_naming` does.
        request.provider = crate::supervisor_checkpoint::supervisor_conversation_provider();
        let exported = ferryx_hub::checkpoint::export(&pool, &request)
            .await
            .unwrap();
        pool.close().await;

        let written = exported
            .manifest
            .provider
            .clone()
            .expect("the exported manifest names a provider");
        let read = ferryx_hub::checkpoint::peek_manifest(&archive)
            .unwrap()
            .and_then(|manifest| manifest.provider)
            .expect("the reader the gate uses sees the same provider");
        assert_eq!(
            read, written,
            "writer and reader agree on the archive's provider"
        );

        // The live half refuses, naming the provider: it calls
        // `authorize_provider_rollback_by_id` on the id a real archive now carries.
        let error = refuse_unless_live_provider_rollback(&archive)
            .await
            .expect_err("a provider that declared no rollback is refused");
        assert_eq!(
            error.code,
            ferryx_hub::checkpoint::CHECKPOINT_PROVIDER_ROLLBACK_UNSUPPORTED
        );
        assert!(
            error
                .message
                .contains(&format!("provider '{}'", written.id)),
            "the refusal names the provider: {}",
            error.message
        );

        // And the hub half refuses the same archive before it stages anything.
        let target = root.path().join("target");
        let refused = ferryx_hub::checkpoint_import::import(
            &archive,
            &target,
            "machine-b",
            &[],
            ferryx_hub::checkpoint_import::ImportOptions {
                memory_root: root.path().join("memory-agents"),
                env_file: target.join("env"),
                profile_omo_jsonc: None,
                now_ts: NOW,
                write_private: ferryx_hub::checkpoint_import::default_private_writer(),
            },
        )
        .await
        .expect_err("the archive-side gate refuses it too");
        assert_eq!(
            refused.code(),
            ferryx_hub::checkpoint::CHECKPOINT_PROVIDER_ROLLBACK_UNSUPPORTED
        );
        assert!(!target.exists(), "the refusal wrote nothing");
    }

    /// Plan todo 12: a real export names `omo`, which declares no conversation rollback. As a
    /// restore it is still refused; as a move's hand-off (the holder's final checkpoint) it
    /// passes the preflight and is staged.
    #[tokio::test]
    async fn a_real_omo_export_moves_as_a_hand_off_and_is_still_refused_as_a_restore() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let pool = hub_with_owner(&source, "owner:u1").await;
        let archive = root.path().join("checkpoint.tar.zst");
        let mut request = ferryx_hub::checkpoint::ExportRequest::new(
            source.clone(),
            "machine-a".into(),
            archive.clone(),
            ferryx_hub::checkpoint_import::default_private_writer(),
        );
        request.provider = crate::supervisor_checkpoint::supervisor_conversation_provider();
        ferryx_hub::checkpoint::export(&pool, &request)
            .await
            .unwrap();
        pool.close().await;
        let target = root.path().join("target");

        let error = stage_import(
            &archive,
            &target,
            "machine-b",
            &[],
            false,
            ImportKind::Restore,
            import_options(root.path(), &target),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.code,
            ferryx_hub::checkpoint::CHECKPOINT_PROVIDER_ROLLBACK_UNSUPPORTED
        );
        assert!(!target.exists(), "the refused restore wrote nothing");

        let importer = HubMoveImport {
            hub_dir: target.clone(),
            machine_id: "machine-b".into(),
            paired: Vec::new(),
            replace_local: false,
            bot: Some(ferryx_hub::supervisor_home::SupervisorId::default()),
        };
        cp::MoveImport::preflight(&importer, &archive)
            .await
            .expect("the hand-off passes the move preflight");
        stage_import(
            &archive,
            &target,
            "machine-b",
            &[],
            false,
            ImportKind::Handoff,
            import_options(root.path(), &target),
        )
        .await
        .expect("the hand-off is staged");
        assert!(target
            .join(ferryx_hub::checkpoint_import::INCOMING_DB)
            .exists());
    }

    /// The move preflight refuses a hub holding another supervisor before the holder releases,
    /// unless the owner's `--replace-local` will archive it; either way it writes nothing.
    #[tokio::test]
    async fn the_move_preflight_refuses_another_local_supervisor_unless_replace_local() {
        let root = tempfile::tempdir().unwrap();
        let exported = exported_checkpoint(root.path()).await;
        let target = root.path().join("target");
        hub_with_owner(&target, "owner:u1").await.close().await;
        let move_into = |replace_local| HubMoveImport {
            hub_dir: target.clone(),
            machine_id: "machine-b".into(),
            paired: Vec::new(),
            replace_local,
            bot: Some(ferryx_hub::supervisor_home::SupervisorId::default()),
        };

        let error = cp::MoveImport::preflight(&move_into(false), &exported)
            .await
            .unwrap_err();
        assert_eq!(
            (error.status, error.code.as_str()),
            (409, ferryx_hub::checkpoint::SUPERVISOR_IDENTITY_MISMATCH)
        );
        cp::MoveImport::preflight(&move_into(true), &exported)
            .await
            .expect("--replace-local archives it first");
        assert_eq!(archives(&target), 0, "the preflight archived nothing");
        assert!(
            !target
                .join(ferryx_hub::checkpoint_import::INCOMING_DB)
                .exists(),
            "nothing staged"
        );
    }

    /// A `provider: null` archive - what every checkpoint written before this field had a writer
    /// carries, and what a hub with no provider knowledge still records - imports through both
    /// gates.
    #[tokio::test]
    async fn a_legacy_null_provider_archive_passes_both_gates() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let pool = hub_with_owner(&source, "owner:u1").await;
        let archive = root.path().join("checkpoint.tar.zst");
        // `ExportRequest::new` leaves `provider` as `None`: the exact pre-writer shape.
        let exported = ferryx_hub::checkpoint::export(
            &pool,
            &ferryx_hub::checkpoint::ExportRequest::new(
                source.clone(),
                "machine-a".into(),
                archive.clone(),
                ferryx_hub::checkpoint_import::default_private_writer(),
            ),
        )
        .await
        .unwrap();
        pool.close().await;
        assert_eq!(exported.manifest.provider, None);

        refuse_unless_live_provider_rollback(&archive)
            .await
            .expect("an archive naming no provider has nothing to refuse");

        let target = root.path().join("target");
        stage_import(
            &archive,
            &target,
            "machine-b",
            &[],
            false,
            ImportKind::Restore,
            || ferryx_hub::checkpoint_import::ImportOptions {
                memory_root: root.path().join("memory-agents"),
                env_file: target.join("env"),
                profile_omo_jsonc: None,
                now_ts: NOW,
                write_private: ferryx_hub::checkpoint_import::default_private_writer(),
            },
        )
        .await
        .expect("a legacy archive still imports");
        assert!(
            target
                .join(ferryx_hub::checkpoint_import::INCOMING_DB)
                .exists(),
            "the legacy archive is staged"
        );
    }

    /// D11: a move of `work` writes only `work`'s own env file, never `default`'s configured
    /// one; a move of `default` keeps the configured file.
    #[test]
    fn a_move_writes_only_the_hosted_bots_env_file() {
        let home = Path::new("/home/owner");
        let configured = Some(PathBuf::from("/etc/ferryx/hub.env"));
        let work = ferryx_hub::supervisor_home::SupervisorId::parse("work").unwrap();
        assert_eq!(
            move_env_file(home, &work, configured.clone()),
            ferryx_hub::supervisor_home::supervisor_home_in(home, &work).join("env")
        );
        assert_ne!(
            move_env_file(home, &work, configured.clone()),
            move_env_file(home, &Default::default(), None)
        );
        assert_eq!(
            move_env_file(home, &Default::default(), configured.clone()),
            configured.unwrap()
        );
        assert_eq!(
            move_env_file(home, &Default::default(), None),
            ferryx_hub::supervisor_home::supervisor_home_in(home, &Default::default()).join("env")
        );
        // The checkpoint store a move publishes, pulls and imports from is the bot's own.
        assert_eq!(
            cp::checkpoint_dir_name(&Default::default()),
            "supervisor-checkpoint"
        );
        assert_eq!(cp::checkpoint_dir_name(&work), "supervisor-checkpoint-work");
    }

    /// A holder that switched to bot `work`: it refuses a request naming another bot and
    /// serves (releases, hands its archive to) one that names none.
    struct SwitchedHolder {
        bots_capable: bool,
        served: parking_lot::Mutex<Vec<String>>,
    }

    #[async_trait]
    impl SecureChannel for SwitchedHolder {
        async fn request(
            &self,
            _machine_id: &str,
            method: &str,
            path: &str,
            body: Option<&[u8]>,
            _limit: usize,
        ) -> Result<HttpResponse, ClientError> {
            let answer = |status: u16, body: Vec<u8>| {
                Ok(HttpResponse {
                    status,
                    headers: vec![(
                        cp::CHECKPOINT_ID_HEADER.to_owned(),
                        cp::checkpoint_id_of(&body),
                    )],
                    body,
                })
            };
            if path == "/api/v1/capabilities" {
                let names = if self.bots_capable {
                    vec![ferryx_agent_control_proto::fence::SUPERVISOR_BOTS_CAPABILITY]
                } else {
                    Vec::new()
                };
                return answer(
                    200,
                    json!({ "capabilities": names }).to_string().into_bytes(),
                );
            }
            let body: Value = body
                .and_then(|body| serde_json::from_slice(body).ok())
                .unwrap_or(Value::Null);
            let named = path
                .split_once("?supervisorId=")
                .map(|(_, bot)| bot)
                .or(body["supervisorId"].as_str());
            if named.is_some_and(|bot| bot != "work") {
                let refusal = json!({"error": {"code": "SUPERVISOR_NOT_HOSTED", "message": "x"}});
                return answer(409, refusal.to_string().into_bytes());
            }
            self.served.lock().push(format!("{method} {path}"));
            answer(200, b"work archive".to_vec())
        }
    }

    #[tokio::test]
    async fn a_move_of_default_never_releases_or_stores_a_switched_holders_bot() {
        let root = tempfile::tempdir().unwrap();
        let store = CheckpointStore::new(root.path().join(cp::CHECKPOINT_DIR));
        let (link, hosts, state) = (
            HolderLink::new(),
            FakeHosts::default(),
            CheckpointState::default(),
        );
        hosts
            .hosts
            .lock()
            .push(crate::hub_runtime::holder_link::tests::host(
                "mach-b",
                crate::paired_host::inventory::AuthStatus::Paired,
            ));
        let account = FakeAccount {
            session: true,
            grants: parking_lot::Mutex::new(Vec::new()),
        };
        let channel = SwitchedHolder {
            bots_capable: true,
            served: Default::default(),
        };
        let peer = PairedMovePeer {
            link: &link,
            hosts: &hosts,
            account: &account,
            channel: &channel,
            bot: ferryx_hub::supervisor_home::SupervisorId::default(),
        };

        let refused = cp::MovePeer::release_to(&peer, "mach-b", "mach-a")
            .await
            .unwrap_err();
        let pulled = pull(
            &held_by_b(&cp::checkpoint_id_of(b"work archive")),
            &store,
            &peer,
            &state,
            1_000,
        )
        .await;

        assert_eq!(refused.code, "SUPERVISOR_NOT_HOSTED");
        assert_eq!(pulled, None);
        assert!(store.newest().is_none(), "no archive is stored");
        assert!(channel.served.lock().is_empty(), "work is left untouched");
    }

    /// A machine asked to take a bot: records each request about it.
    struct Taker {
        bots_capable: bool,
        work_core: bool,
        /// Never answers the move itself.
        silent: bool,
        asked: parking_lot::Mutex<Vec<(String, Value)>>,
    }

    #[async_trait]
    impl SecureChannel for Taker {
        async fn request(
            &self,
            machine_id: &str,
            method: &str,
            path: &str,
            body: Option<&[u8]>,
            _limit: usize,
        ) -> Result<HttpResponse, ClientError> {
            let answer = |body: Value| {
                Ok(HttpResponse {
                    status: 200,
                    headers: Vec::new(),
                    body: body.to_string().into_bytes(),
                })
            };
            if path == "/api/v1/capabilities" {
                use ferryx_agent_control_proto::fence;
                let mut names = Vec::new();
                if self.bots_capable {
                    names.push(fence::SUPERVISOR_BOTS_CAPABILITY);
                }
                if self.work_core {
                    names.push(fence::SUPERVISOR_WORK_CORE_CAPABILITY);
                }
                return answer(json!({ "capabilities": names }));
            }
            let body = serde_json::from_slice(body.unwrap()).unwrap();
            self.asked
                .lock()
                .push((format!("{machine_id} {method} {path}"), body));
            if self.silent {
                return Err(ClientError::local("REQUEST_TIMEOUT"));
            }
            answer(json!({"hostedBot": "work", "moved": true}))
        }
    }

    #[tokio::test]
    async fn another_machine_is_asked_to_take_a_bot_over_its_own_move_route() {
        use crate::hub_runtime::holder_link::tests::host;
        use crate::paired_host::inventory::AuthStatus;
        let account = FakeAccount {
            session: true,
            grants: parking_lot::Mutex::new(Vec::new()),
        };
        let hosts = FakeHosts::default();
        hosts.hosts.lock().push(host("mach-b", AuthStatus::Paired));
        let taker = |bots_capable| Taker {
            bots_capable,
            work_core: true,
            silent: false,
            asked: Default::default(),
        };
        let work = ferryx_hub::supervisor_home::SupervisorId::parse("work").unwrap();
        // The machine id, the paired host's id and its label all name the machine.
        for to in ["mach-b", "host-mach-b", "Laptop B"] {
            let channel = taker(true);
            let link = HolderLink::new();
            let answer = ask_to_take_over(&link, &hosts, &account, &channel, &work, to)
                .await
                .unwrap();
            assert_eq!(answer["moved"], true);
            assert_eq!(
                *channel.asked.lock(),
                [(
                    "mach-b POST /api/v1/supervisor/bots/work/move".to_owned(),
                    json!({"to": "local"})
                )],
                "{to}"
            );
        }

        // The request reached that machine and its answer never came: the move may still run.
        let silent = Taker {
            silent: true,
            ..taker(true)
        };
        let link = HolderLink::new();
        let lost = ask_to_take_over(&link, &hosts, &account, &silent, &work, "mach-b").await;
        assert_eq!(lost.unwrap_err().code, "OPERATION_OUTCOME_UNKNOWN");
        assert_eq!(silent.asked.lock().len(), 1);

        // An older machine would answer for the bot it runs, so it is not asked at all.
        let old = taker(false);
        for bot in [&work, &Default::default()] {
            let link = HolderLink::new();
            let refused = ask_to_take_over(&link, &hosts, &account, &old, bot, "mach-b").await;
            assert_eq!(
                refused.unwrap_err().code,
                ferryx_agent_control_proto::fence::SUPERVISOR_PEER_TOO_OLD
            );
        }
        // Nor is one that could not open the hub it would be handed.
        let unconverted = Taker {
            work_core: false,
            ..taker(true)
        };
        let link = HolderLink::new();
        let refused =
            ask_to_take_over(&link, &hosts, &account, &unconverted, &work, "mach-b").await;
        let refused = refused.unwrap_err();
        assert_eq!(
            (refused.status, refused.code.as_str()),
            (
                409,
                ferryx_agent_control_proto::fence::SUPERVISOR_PEER_TOO_OLD
            )
        );
        assert!(unconverted.asked.lock().is_empty());
        // Two machines with one label: the owner must say which.
        hosts.hosts.lock().push(host("mach-c", AuthStatus::Paired));
        let link = HolderLink::new();
        let refused = ask_to_take_over(&link, &hosts, &account, &old, &work, "Laptop B").await;
        assert_eq!(refused.unwrap_err().code, "INVALID_REQUEST");
        assert!(old.asked.lock().is_empty());
    }

    #[tokio::test]
    async fn a_recorded_pull_from_a_non_holder_names_its_bot() {
        let (link, hosts) = (HolderLink::new(), FakeHosts::default());
        let account = FakeAccount {
            session: true,
            grants: parking_lot::Mutex::new(Vec::new()),
        };
        let channel = SwitchedHolder {
            bots_capable: true,
            served: Default::default(),
        };
        let bot = ferryx_hub::supervisor_home::SupervisorId::parse("work").unwrap();
        let sources = RecordedSources {
            holder: Some("mach-b".to_owned()),
            link_peer: PairedMovePeer {
                link: &link,
                hosts: &hosts,
                account: &account,
                channel: &channel,
                bot,
            },
        };

        cp::MovePeer::fetch(&sources, "mach-c").await.unwrap();

        assert_eq!(
            *channel.served.lock(),
            ["GET /api/v1/supervisor/checkpoint?supervisorId=work"]
        );
    }

    #[tokio::test]
    async fn a_holder_without_bot_support_is_asked_only_about_default() {
        let channel = SwitchedHolder {
            bots_capable: false,
            served: Default::default(),
        };
        let bot = |id| ferryx_hub::supervisor_home::SupervisorId::parse(id).unwrap();

        let capabilities = peer_capabilities(&channel, "mach-b").await.unwrap();
        let old = wire_bot(&capabilities, &bot("default"));
        let refused = wire_bot(&capabilities, &bot("work"));

        assert_eq!(old.unwrap(), None);
        assert_eq!(
            refused.unwrap_err().code,
            ferryx_agent_control_proto::fence::SUPERVISOR_PEER_TOO_OLD
        );
    }

    /// A holder's release route: a converted one judges the body it is sent, an older one
    /// refuses any field it does not know.
    struct ReleasingHolder {
        work_core: bool,
    }

    #[async_trait]
    impl SecureChannel for ReleasingHolder {
        async fn request(
            &self,
            _machine_id: &str,
            _method: &str,
            path: &str,
            body: Option<&[u8]>,
            _limit: usize,
        ) -> Result<HttpResponse, ClientError> {
            let answer = |status: u16, body: Value| {
                Ok(HttpResponse {
                    status,
                    headers: Vec::new(),
                    body: body.to_string().into_bytes(),
                })
            };
            if path == "/api/v1/capabilities" {
                let names = if self.work_core {
                    vec![ferryx_agent_control_proto::fence::SUPERVISOR_WORK_CORE_CAPABILITY]
                } else {
                    Vec::new()
                };
                return answer(200, json!({ "capabilities": names }));
            }
            let body = body.unwrap();
            let refusal = if self.work_core {
                serde_json::from_slice::<crate::remote::supervisor_api::ReleaseToBody>(body)
                    .unwrap()
                    .target_refusal()
            } else {
                let sent: Value = serde_json::from_slice(body).unwrap();
                assert_eq!(sent, json!({"targetMachineId": "mach-a"}));
                None
            };
            match refusal {
                Some(refusal) => answer(
                    refusal.status,
                    json!({"error": {"code": refusal.code, "message": refusal.message}}),
                ),
                None => answer(200, json!({"checkpointId": "final"})),
            }
        }
    }

    #[tokio::test]
    async fn a_hub_is_released_only_to_a_target_that_can_open_it() {
        let (link, hosts) = (HolderLink::new(), FakeHosts::default());
        hosts
            .hosts
            .lock()
            .push(crate::hub_runtime::holder_link::tests::host(
                "mach-b",
                crate::paired_host::inventory::AuthStatus::Paired,
            ));
        let account = FakeAccount {
            session: true,
            grants: parking_lot::Mutex::new(Vec::new()),
        };
        // This build takes the hub from a converted holder and from an older one.
        for work_core in [true, false] {
            let channel = ReleasingHolder { work_core };
            let peer = PairedMovePeer {
                link: &link,
                hosts: &hosts,
                account: &account,
                channel: &channel,
                bot: ferryx_hub::supervisor_home::SupervisorId::default(),
            };

            let released = cp::MovePeer::release_to(&peer, "mach-b", "mach-a").await;

            assert_eq!(released.unwrap().as_deref(), Some("final"), "{work_core}");
        }

        // An older target names no capability, and a converted holder keeps the hub.
        let old = serde_json::from_value::<crate::remote::supervisor_api::ReleaseToBody>(
            json!({"targetMachineId": "mach-a", "supervisorId": "default"}),
        )
        .unwrap();
        let refused = old.target_refusal().unwrap();
        assert_eq!(
            (refused.status, refused.code.as_str()),
            (
                409,
                ferryx_agent_control_proto::fence::SUPERVISOR_PEER_TOO_OLD
            )
        );
    }
}

#[cfg(test)]
mod remap_tests {
    /// A goal held for a machine that was not paired (a `machine:<id>` host, no `unmapped:` id)
    /// is released by the next hub open after the pairing.
    #[tokio::test]
    async fn a_goal_held_for_an_unpaired_machine_continues_once_it_is_paired() {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let goal = ferryx_hub_work::testkit::admit_as(&pool, "remote", |request| {
            request.target.host_id = "local".to_owned();
        })
        .await
        .unwrap()
        .goal_id;
        sqlx::query("UPDATE supervisor_execution_bindings SET host_id = 'machine:machine-c'")
            .execute(&pool)
            .await
            .unwrap();
        let open = || async {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM work_blocks WHERE goal_id = ? AND closed_at_ms IS NULL",
            )
            .bind(&goal)
            .fetch_one(&pool)
            .await
            .unwrap()
        };
        super::remap_hosts(&pool, "machine-a", &[]).await;
        assert_eq!(open().await, 1);

        let paired = [ferryx_hub::checkpoint::PairedHostMapping {
            host_id: "paired-c".to_owned(),
            machine_id: "machine-c".to_owned(),
        }];
        super::remap_hosts(&pool, "machine-a", &paired).await;

        assert_eq!(open().await, 0);
    }
}
