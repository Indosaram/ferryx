//! Move and promotion against the real lease rules ([`ferryx_account::supervisor_lease`]) on a
//! temporary account store, with explicit relay times. The paired channel and the import are
//! fakes that record what they were asked.

use super::*;
use ferryx_account::supervisor_lease as lease;

const USER: &str = "user-1";
const A: &str = "mach-a";
const B: &str = "mach-b";

/// The relay: one account with machines A and B, answered by the production lease rules.
struct Relay {
    dir: tempfile::TempDir,
    now: parking_lot::Mutex<u64>,
}

impl Relay {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let conn =
            ferryx_account::store::store_sqlite::open_sqlite_connection(dir.path()).unwrap();
        conn.execute(
            "INSERT INTO users (user_id, email, created_at) VALUES (?1, 'o@example.com', 0)",
            [USER],
        )
        .unwrap();
        for machine in [A, B] {
            conn.execute(
                "INSERT INTO machines (machine_record_id, user_id, machine_id, display_name, public_key, \
                 attach_public_key, relay_origin, platform, enrollment_epoch, enrolled_at) \
                 VALUES (?1, ?2, ?1, ?1, 'k', 'k', 'r', 'macos', 1, 0)",
                rusqlite::params![machine, USER],
            )
            .unwrap();
        }
        Self {
            dir,
            now: parking_lot::Mutex::new(1_000),
        }
    }

    fn at(&self, secs: u64) {
        *self.now.lock() = secs;
    }

    fn tx<T>(
        &self,
        step: impl FnOnce(&rusqlite::Transaction<'_>, u64) -> Result<T, lease::LeaseError>,
    ) -> Result<T, lease::LeaseError> {
        let now = *self.now.lock();
        lease::lease_transaction(self.dir.path(), |tx| step(tx, now))
    }

    fn row(&self) -> ferryx_account::store::SupervisorLeaseRecord {
        lease::current_in(self.dir.path(), USER, lease::DEFAULT_SUPERVISOR_ID)
            .unwrap()
            .expect("a lease row")
    }

    fn acquire(
        &self,
        machine: &str,
        checkpoint: Option<&str>,
        force: bool,
    ) -> Result<u64, lease::LeaseError> {
        self.tx(|tx, now| {
            lease::acquire(
                tx,
                USER,
                lease::DEFAULT_SUPERVISOR_ID,
                machine,
                now,
                checkpoint,
                force,
            )
        })
        .map(|row| row.fence)
    }

    /// The relay's query answer, as `query_outcome` + `describe_lease` give it.
    fn query(&self, machine: &str) -> SupervisorLeaseAck {
        let now = *self.now.lock();
        let row = lease::current_in(self.dir.path(), USER, lease::DEFAULT_SUPERVISOR_ID).unwrap();
        let epoch = lease::lease_read(self.dir.path(), lease::relay_epoch).unwrap();
        let (outcome, reason) = match &row {
            Some(row) if !row.released && now < row.expires_at + lease::GRACE_SECS => {
                if row.holder_machine_id == machine {
                    (SupervisorLeaseOutcome::Granted, None)
                } else {
                    (
                        SupervisorLeaseOutcome::Refused,
                        Some("LEASE_HELD".to_owned()),
                    )
                }
            }
            _ => (SupervisorLeaseOutcome::Released, None),
        };
        SupervisorLeaseAck {
            request_id: "q".into(),
            outcome,
            fence: row.as_ref().map(|row| row.fence),
            holder_machine_id: row.as_ref().map(|row| row.holder_machine_id.clone()),
            holder_label: row
                .as_ref()
                .map(|row| format!("Laptop {}", row.holder_machine_id)),
            expires_in_secs: None,
            previous_expires_in_secs: None,
            account_machine_count: Some(2),
            reason_code: reason,
            lease_capable_machines: None,
            account_lease_machines: None,
            released: row
                .as_ref()
                .and_then(|row| lease::release_report(row, epoch, now)),
            checkpoint_id: row.and_then(|row| row.checkpoint_id),
            no_holder: None,
        }
    }
}

/// Machine `me`'s lease client against the relay; acquires feed the checkpoint state the way
/// the lease client does.
struct Lease<'a> {
    relay: &'a Relay,
    me: &'static str,
    state: &'a CheckpointState,
    acquires: parking_lot::Mutex<Vec<bool>>,
    /// Machines a hand-back named.
    hand_backs: parking_lot::Mutex<Vec<String>>,
    /// The relay never answers a hand-back.
    hand_back_lost: bool,
}

#[async_trait::async_trait]
impl MoveLease for Lease<'_> {
    fn machine_id(&self) -> String {
        self.me.to_owned()
    }

    async fn query(&self) -> Option<SupervisorLeaseAck> {
        Some(self.relay.query(self.me))
    }

    async fn acquire(&self, force: bool) -> bool {
        self.acquires.lock().push(force);
        let local = self.state.local().map(|local| local.id);
        match self.relay.acquire(self.me, local.as_deref(), force) {
            Ok(_) => {
                self.state.note_refusal(None);
                true
            }
            Err(error) => {
                let row = self.relay.row();
                self.state.note_refusal(Some(LeaseRefusal {
                    code: error.code().to_owned(),
                    expected_checkpoint: row.checkpoint_id,
                    holder_machine_id: Some(row.holder_machine_id),
                    holder_label: None,
                }));
                false
            }
        }
    }

    /// What the lease client sends: an unforced acquire of the reservation, then a release
    /// reserved for `previous`.
    async fn hand_back(&self, previous: &str, checkpoint: Option<&str>) -> bool {
        self.hand_backs.lock().push(previous.to_owned());
        if self.hand_back_lost {
            return false;
        }
        let Ok(fence) = self.relay.acquire(self.me, checkpoint, false) else {
            return false;
        };
        self.relay
            .tx(|tx, now| {
                lease::release_to(
                    tx,
                    USER,
                    lease::DEFAULT_SUPERVISOR_ID,
                    self.me,
                    fence,
                    now,
                    checkpoint,
                    previous,
                )
            })
            .unwrap()
    }
}

/// The old holder A: it serves its newest checkpoint; on release-to it stops, publishes a
/// final checkpoint and releases reserved for the target, as the holder endpoint does.
/// `reachable: false` is a holder that is gone.
struct Holder<'a> {
    relay: &'a Relay,
    fence: u64,
    /// The newest checkpoint it serves: `goals and lease`, then the final one once released.
    archive: parking_lot::Mutex<Vec<u8>>,
    reachable: bool,
    released_to: parking_lot::Mutex<Option<String>>,
    /// Fetches after the release still to fail as unreachable before the holder serves again.
    fetch_failures: parking_lot::Mutex<u32>,
}

impl Holder<'_> {
    /// The id of the checkpoint it serves now.
    fn newest(&self) -> String {
        checkpoint_id_of(&self.archive.lock())
    }
}

#[async_trait::async_trait]
impl MovePeer for Holder<'_> {
    async fn release_to(&self, holder: &str, target: &str) -> Result<Option<String>, MoveError> {
        assert_eq!(holder, A, "the move asks the machine the relay names");
        if !self.reachable {
            return Err(MoveError::new(503, HOLDER_UNREACHABLE, "gone"));
        }
        self.archive.lock().extend_from_slice(b" + final");
        let id = self.newest();
        let released = self
            .relay
            .tx(|tx, now| {
                lease::release_to(
                    tx,
                    USER,
                    lease::DEFAULT_SUPERVISOR_ID,
                    A,
                    self.fence,
                    now,
                    Some(id.as_str()),
                    target,
                )
            })
            .unwrap();
        assert!(released);
        *self.released_to.lock() = Some(target.to_owned());
        Ok(Some(id))
    }

    async fn fetch(&self, _holder: &str) -> Result<(String, Vec<u8>), MoveError> {
        let failing = self.released_to.lock().is_some() && {
            let mut failures = self.fetch_failures.lock();
            let failing = *failures > 0;
            *failures = failures.saturating_sub(1);
            failing
        };
        if !self.reachable || failing {
            return Err(MoveError::new(503, HOLDER_UNREACHABLE, "gone"));
        }
        let archive = self.archive.lock().clone();
        Ok((checkpoint_id_of(&archive), archive))
    }
}

#[derive(Default)]
struct Importer {
    imported: parking_lot::Mutex<Vec<(PathBuf, ImportKind)>>,
    preflighted: parking_lot::Mutex<Vec<PathBuf>>,
    discarded: parking_lot::Mutex<u32>,
    refuse: Option<&'static str>,
    refuse_preflight: Option<&'static str>,
    /// Refuses a restore the way the provider gate refuses an `omo` checkpoint (no rollback).
    refuse_restore: bool,
}

impl Importer {
    fn imported(&self) -> Vec<PathBuf> {
        self.imported
            .lock()
            .iter()
            .map(|(path, _)| path.clone())
            .collect()
    }
}

#[async_trait::async_trait]
impl MoveImport for Importer {
    async fn preflight(&self, archive: &Path) -> Result<(), MoveError> {
        assert!(
            archive.exists(),
            "the preflight reads the stored checkpoint"
        );
        self.preflighted.lock().push(archive.to_owned());
        match self.refuse_preflight {
            Some(code) => Err(MoveError::new(409, code, "refused")),
            None => Ok(()),
        }
    }

    async fn import(&self, archive: &Path, kind: ImportKind) -> Result<(), MoveError> {
        if let Some(code) = self.refuse {
            return Err(MoveError::new(409, code, "refused"));
        }
        if self.refuse_restore && kind == ImportKind::Restore {
            return Err(MoveError::new(
                409,
                ferryx_hub::checkpoint::CHECKPOINT_PROVIDER_ROLLBACK_UNSUPPORTED,
                "refused",
            ));
        }
        assert!(archive.exists(), "the import reads the stored checkpoint");
        self.imported.lock().push((archive.to_owned(), kind));
        Ok(())
    }

    async fn discard(&self) {
        *self.discarded.lock() += 1;
    }
}

fn holder<'a>(relay: &'a Relay, fence: u64, reachable: bool) -> Holder<'a> {
    Holder {
        relay,
        fence,
        archive: parking_lot::Mutex::new(b"goals and lease".to_vec()),
        reachable,
        released_to: Default::default(),
        fetch_failures: Default::default(),
    }
}

fn lease<'a>(relay: &'a Relay, state: &'a CheckpointState) -> Lease<'a> {
    Lease {
        relay,
        me: B,
        state,
        acquires: Default::default(),
        hand_backs: Default::default(),
        hand_back_lost: false,
    }
}

fn store() -> (tempfile::TempDir, CheckpointStore) {
    let dir = tempfile::tempdir().unwrap();
    let store = CheckpointStore::new(dir.path().join(CHECKPOINT_DIR));
    (dir, store)
}

#[tokio::test]
async fn a_move_with_a_live_holder_transfers_the_checkpoint_and_the_lease() {
    let relay = Relay::new();
    let fence = relay.acquire(A, None, false).unwrap();
    let (_dir, store) = store();
    let state = CheckpointState::default();
    let (holder, lease, importer) = (
        holder(&relay, fence, true),
        lease(&relay, &state),
        Importer::default(),
    );

    let moved = move_here(&lease, &holder, &importer, &store, &state, false, 1_000).await;

    assert_eq!(moved, Ok(true));
    assert_eq!(
        holder.released_to.lock().as_deref(),
        Some(B),
        "A released reserved for B"
    );
    let row = relay.row();
    assert_eq!(row.holder_machine_id, B);
    assert_eq!(row.fence, fence + 1, "the target holds the next fence");
    let id = holder.newest();
    assert_eq!(row.checkpoint_id.as_deref(), Some(id.as_str()));
    assert_eq!(
        *importer.imported.lock(),
        vec![(store.path_of(&id), ImportKind::Handoff)],
        "the final checkpoint was imported as a hand-off"
    );
    assert_eq!(
        importer.preflighted.lock().len(),
        1,
        "the holder's checkpoint was checked first"
    );
    assert_eq!(*lease.acquires.lock(), vec![false], "never forced");
    assert!(lease.hand_backs.lock().is_empty());
    // The old holder is a standby now: its renew is refused.
    let renew = relay
        .tx(|tx, now| lease::renew(tx, USER, lease::DEFAULT_SUPERVISOR_ID, A, fence, now, None));
    assert_eq!(renew.unwrap_err(), lease::LeaseError::NotHolder);
    assert_eq!(relay.query(A).outcome, SupervisorLeaseOutcome::Refused);
}

/// Plan todo 12: a checkpoint this machine would refuse (here the provider gate's code) is
/// refused before the holder is asked to release: A keeps running the supervisor.
#[tokio::test]
async fn a_checkpoint_the_target_would_refuse_is_refused_before_the_holder_releases() {
    let relay = Relay::new();
    let fence = relay.acquire(A, None, false).unwrap();
    let (_dir, store) = store();
    let state = CheckpointState::default();
    let importer = Importer {
        refuse_preflight: Some(ferryx_hub::checkpoint::CHECKPOINT_PROVIDER_ROLLBACK_UNSUPPORTED),
        ..Default::default()
    };
    let (holder, lease) = (holder(&relay, fence, true), lease(&relay, &state));

    let error = move_here(&lease, &holder, &importer, &store, &state, false, 1_000)
        .await
        .unwrap_err();

    assert_eq!(
        error.code,
        ferryx_hub::checkpoint::CHECKPOINT_PROVIDER_ROLLBACK_UNSUPPORTED
    );
    assert_eq!(
        *importer.preflighted.lock(),
        vec![store.path_of(&holder.newest())]
    );
    assert_eq!(
        *holder.released_to.lock(),
        None,
        "the holder was never asked to release"
    );
    let row = relay.row();
    assert!(!row.released);
    assert_eq!((row.holder_machine_id.as_str(), row.fence), (A, fence));
    assert!(
        relay
            .tx(|tx, now| lease::renew(tx, USER, lease::DEFAULT_SUPERVISOR_ID, A, fence, now, None))
            .is_ok(),
        "A still holds"
    );
    assert!(importer.imported.lock().is_empty() && lease.acquires.lock().is_empty());
}

/// Plan todo 12: an import that fails after A released does not leave the lease reserved for
/// B until the reservation lapses: B hands it back, and A can take it again at once.
#[tokio::test]
async fn a_failed_import_after_the_release_hands_the_lease_back_to_the_old_holder() {
    let relay = Relay::new();
    let fence = relay.acquire(A, None, false).unwrap();
    let (_dir, store) = store();
    let state = CheckpointState::default();
    let importer = Importer {
        refuse: Some(ferryx_hub::checkpoint::SUPERVISOR_IDENTITY_MISMATCH),
        ..Default::default()
    };
    let (holder, lease) = (holder(&relay, fence, true), lease(&relay, &state));

    let error = move_here(&lease, &holder, &importer, &store, &state, false, 1_000)
        .await
        .unwrap_err();

    assert_eq!(
        error.code,
        ferryx_hub::checkpoint::SUPERVISOR_IDENTITY_MISMATCH
    );
    assert_eq!(error.details["handedBack"], true);
    assert!(
        lease.acquires.lock().is_empty(),
        "no acquire after a refused import"
    );
    assert_eq!(*lease.hand_backs.lock(), vec![A.to_owned()]);
    let final_checkpoint = holder.newest();
    let row = relay.row();
    assert!(row.released);
    assert_eq!(
        row.reserved_for.as_deref(),
        Some(A),
        "reserved for the old holder now"
    );
    assert_eq!(
        row.checkpoint_id.as_deref(),
        Some(final_checkpoint.as_str()),
        "A's final checkpoint stays recorded"
    );
    // A takes it back inside what was B's reservation, presenting its final checkpoint.
    let retaken = relay
        .acquire(A, Some(final_checkpoint.as_str()), false)
        .unwrap();
    assert_eq!(retaken, fence + 2);
    assert_eq!(relay.row().holder_machine_id, A);
}

#[tokio::test]
async fn a_live_but_unreachable_holder_keeps_the_lease() {
    let relay = Relay::new();
    let fence = relay.acquire(A, None, false).unwrap();
    let (_dir, store) = store();
    let state = CheckpointState::default();
    let (holder, lease, importer) = (
        holder(&relay, fence, false),
        lease(&relay, &state),
        Importer::default(),
    );

    let error = move_here(&lease, &holder, &importer, &store, &state, true, 1_000)
        .await
        .unwrap_err();

    assert_eq!(
        (error.status, error.code.as_str()),
        (409, SUPERVISOR_STANDBY)
    );
    assert_eq!(error.details["holderMachineId"], A);
    assert_eq!(error.details["holderLabel"], "Laptop mach-a");
    assert!(
        lease.acquires.lock().is_empty(),
        "even force does not take a live lease"
    );
    assert_eq!(relay.row().holder_machine_id, A);
}

/// A holds with checkpoint `synced` recorded, then disappears; B's newest is `local`.
fn expired_with(relay: &Relay, synced: &[u8]) -> u64 {
    let id = checkpoint_id_of(synced);
    let fence = relay.acquire(A, Some(id.as_str()), false).unwrap();
    relay.at(1_000 + lease::TTL_SECS + lease::GRACE_SECS);
    fence
}

#[tokio::test]
async fn an_expired_holder_with_a_matching_checkpoint_is_taken_over_without_force() {
    let relay = Relay::new();
    let fence = expired_with(&relay, b"synced");
    let (_dir, store) = store();
    let state = CheckpointState::default();
    let synced = store
        .save(&checkpoint_id_of(b"synced"), b"synced", 1_100, true)
        .unwrap();
    state.set_local(Some(synced.clone()));
    let (holder, lease, importer) = (
        holder(&relay, fence, false),
        lease(&relay, &state),
        Importer::default(),
    );

    let moved = move_here(&lease, &holder, &importer, &store, &state, false, 1_200).await;

    assert_eq!(moved, Ok(true));
    assert_eq!(*lease.acquires.lock(), vec![false]);
    assert_eq!(importer.imported(), vec![store.path_of(&synced.id)]);
    assert_eq!(
        importer.imported.lock()[0].1,
        ImportKind::Restore,
        "a lapsed lease may lag its holder: a restore"
    );
    assert_eq!(relay.row().holder_machine_id, B);
    assert_eq!(relay.row().fence, fence + 1);
}

#[tokio::test]
async fn a_stale_checkpoint_needs_force_and_names_what_is_lost() {
    let relay = Relay::new();
    let fence = expired_with(&relay, b"synced");
    let (_dir, store) = store();
    let state = CheckpointState::default();
    state.set_local(Some(
        store
            .save(&checkpoint_id_of(b"older"), b"older", 900, true)
            .unwrap(),
    ));
    let (holder, lease, importer) = (
        holder(&relay, fence, false),
        lease(&relay, &state),
        Importer::default(),
    );

    let error = move_here(&lease, &holder, &importer, &store, &state, false, 1_200)
        .await
        .unwrap_err();

    assert_eq!(error.code, SUPERVISOR_FORCE_REQUIRED);
    assert_eq!(error.details["holderLabel"], "Laptop mach-a");
    assert_eq!(error.details["checkpointAt"], 900);
    assert!(
        error
            .message
            .contains("changes since 900 on Laptop mach-a will be lost"),
        "{}",
        error.message
    );
    assert!(
        lease.acquires.lock().is_empty(),
        "no acquire without the confirm flag"
    );
    assert_eq!(relay.row().holder_machine_id, A);

    // The explicit confirm takes over, forced, continuing from this machine's checkpoint.
    let moved = move_here(&lease, &holder, &importer, &store, &state, true, 1_200).await;
    assert_eq!(moved, Ok(true));
    assert_eq!(*lease.acquires.lock(), vec![true]);
    assert_eq!(
        importer.imported(),
        vec![store.path_of(&checkpoint_id_of(b"older"))]
    );
    assert_eq!(
        importer.imported.lock()[0].1,
        ImportKind::Restore,
        "a forced takeover restores an older state"
    );
    assert_eq!(relay.row().holder_machine_id, B);
}

/// N3: A released to B with its final checkpoint, but B's fetch failed, so B neither imported
/// nor acquired. The retried move finds the lease `Released`, reserved for B and recording a
/// checkpoint B lacks: it pulls that checkpoint from A (the row's holder), imports it and
/// acquires unforced through the reservation, instead of demanding a lossy force.
#[tokio::test]
async fn a_retried_move_after_a_failed_fetch_pulls_the_final_checkpoint_from_the_old_holder() {
    let relay = Relay::new();
    let fence = relay.acquire(A, None, false).unwrap();
    let (_dir, store) = store();
    let state = CheckpointState::default();
    let importer = Importer::default();
    let (holder, lease) = (
        holder(&relay, fence, true),
        Lease {
            hand_back_lost: true,
            ..lease(&relay, &state)
        },
    );
    *holder.fetch_failures.lock() = 1;

    let error = move_here(&lease, &holder, &importer, &store, &state, false, 1_000)
        .await
        .unwrap_err();
    assert_eq!(error.code, HOLDER_UNREACHABLE);
    assert_eq!(
        error.details["handedBack"], false,
        "the relay never answered the hand-back"
    );
    let id = holder.newest();
    let row = relay.row();
    assert!(row.released);
    assert_eq!(row.reserved_for.as_deref(), Some(B));
    assert_eq!(row.checkpoint_id.as_deref(), Some(id.as_str()));
    assert!(lease.acquires.lock().is_empty());
    assert!(
        store.find(&id).is_none(),
        "nothing stored by the failed fetch"
    );

    let moved = move_here(&lease, &holder, &importer, &store, &state, false, 1_010).await;

    assert_eq!(moved, Ok(true));
    assert_eq!(*lease.acquires.lock(), vec![false], "never forced");
    assert_eq!(
        importer.imported(),
        vec![store.path_of(&id)],
        "the final checkpoint was imported"
    );
    assert!(store.find(&id).is_some_and(|stored| stored.pulled));
    let row = relay.row();
    assert_eq!((row.holder_machine_id.as_str(), row.fence), (B, fence + 1));
}

/// T12 follow-up (review MAJOR 2): the move failed after A released and the hand-back was never
/// answered, so the lease stays released for the move with A's final checkpoint recorded. The
/// retried move continues the move as a hand-off: an `omo` checkpoint (no provider rollback)
/// imports and B takes the lease, instead of every retry being refused as a restore.
#[tokio::test]
async fn a_retried_move_after_a_failed_hand_back_imports_the_final_checkpoint_as_a_hand_off() {
    let relay = Relay::new();
    let fence = relay.acquire(A, None, false).unwrap();
    let (_dir, store) = store();
    let state = CheckpointState::default();
    let importer = Importer {
        refuse_restore: true,
        ..Default::default()
    };
    let (holder, lease) = (
        holder(&relay, fence, true),
        Lease {
            hand_back_lost: true,
            ..lease(&relay, &state)
        },
    );
    *holder.fetch_failures.lock() = 1;

    let error = move_here(&lease, &holder, &importer, &store, &state, false, 1_000)
        .await
        .unwrap_err();
    assert_eq!(error.code, HOLDER_UNREACHABLE);
    assert_eq!(error.details["handedBack"], false);
    let released = relay
        .query(B)
        .released
        .expect("the relay reports the release");
    assert_eq!(released.reserved_for.as_deref(), Some(B));

    let moved = move_here(&lease, &holder, &importer, &store, &state, false, 1_010).await;

    assert_eq!(moved, Ok(true));
    let id = holder.newest();
    assert_eq!(
        *importer.imported.lock(),
        vec![(store.path_of(&id), ImportKind::Handoff)]
    );
    assert_eq!(*lease.acquires.lock(), vec![false], "never forced");
    let row = relay.row();
    assert_eq!((row.holder_machine_id.as_str(), row.fence), (B, fence + 1));
}

/// Review M4: a move release recorded before a relay epoch bump (a restored or promoted replica)
/// may lag what its holder ran, so it is not reported as a move and its checkpoint stays a
/// restore: the provider gate still refuses an `omo` checkpoint instead of a silent rollback.
#[tokio::test]
async fn a_move_release_from_an_older_relay_epoch_is_imported_as_a_restore() {
    let relay = Relay::new();
    let fence = relay.acquire(A, None, false).unwrap();
    let (_dir, store) = store();
    let state = CheckpointState::default();
    let importer = Importer {
        refuse_restore: true,
        ..Default::default()
    };
    let (holder, lease) = (holder(&relay, fence, true), lease(&relay, &state));
    let id = holder.newest();
    assert!(relay
        .tx(|tx, now| lease::release_to(
            tx,
            USER,
            lease::DEFAULT_SUPERVISOR_ID,
            A,
            fence,
            now,
            Some(id.as_str()),
            B
        ))
        .unwrap());
    relay.tx(|tx, _| lease::bump_relay_epoch(tx)).unwrap();
    assert_eq!(
        relay.query(B).released,
        Some(crate::remote::protocol::SupervisorLeaseReleased {
            final_checkpoint: Some(false),
            ..Default::default()
        }),
        "neither a move target nor a final checkpoint is reported from an older epoch"
    );

    let error = move_here(&lease, &holder, &importer, &store, &state, false, 1_010)
        .await
        .unwrap_err();

    assert_eq!(
        error.code,
        ferryx_hub::checkpoint::CHECKPOINT_PROVIDER_ROLLBACK_UNSUPPORTED
    );
    assert!(importer.imported.lock().is_empty(), "nothing staged");
    assert!(lease.acquires.lock().is_empty());
    assert_eq!(relay.row().holder_machine_id, A);
}

/// While a move's reservation runs, no other machine counts as promotable: the relay would refuse
/// it (`LEASE_RESERVED`), even the releasing holder whose row it is. The target may take it.
#[test]
fn a_running_move_reservation_blocks_auto_promotion_of_every_other_machine() {
    let relay = Relay::new();
    let fence = relay.acquire(A, None, false).unwrap();
    relay
        .tx(|tx, now| {
            lease::release_to(
                tx,
                USER,
                lease::DEFAULT_SUPERVISOR_ID,
                A,
                fence,
                now,
                None,
                B,
            )
        })
        .unwrap();
    let state = CheckpointState::default();

    state.note_query(&relay.query(A), A);
    assert!(!state.may_auto_acquire());
    assert_eq!(
        state
            .block_reason()
            .map(|block| block.code().to_owned())
            .as_deref(),
        Some("LEASE_RESERVED")
    );
    state.note_query(&relay.query(B), B);
    assert!(state.may_auto_acquire(), "the move target");

    relay.at(1_000 + lease::RESERVATION_SECS);
    state.note_query(&relay.query(A), A);
    assert!(
        state.may_auto_acquire(),
        "lapsed: the row's own holder again"
    );
}

/// A free lease whose recorded checkpoint cannot be pulled (the holder is gone) still needs
/// force; the pull attempt changes nothing.
#[tokio::test]
async fn an_unpullable_recorded_checkpoint_still_needs_force() {
    let relay = Relay::new();
    let fence = expired_with(&relay, b"synced");
    let (_dir, store) = store();
    let state = CheckpointState::default();
    let (holder, lease, importer) = (
        holder(&relay, fence, false),
        lease(&relay, &state),
        Importer::default(),
    );

    let error = move_here(&lease, &holder, &importer, &store, &state, false, 1_200)
        .await
        .unwrap_err();

    assert_eq!(error.code, SUPERVISOR_FORCE_REQUIRED);
    assert!(state.local().is_none());
    assert!(lease.acquires.lock().is_empty());
}

#[tokio::test]
async fn a_forced_move_into_a_hub_with_another_supervisor_is_refused() {
    let relay = Relay::new();
    let fence = expired_with(&relay, b"synced");
    let (_dir, store) = store();
    let state = CheckpointState::default();
    state.set_local(Some(
        store
            .save(&checkpoint_id_of(b"older"), b"older", 900, true)
            .unwrap(),
    ));
    let importer = Importer {
        refuse: Some(ferryx_hub::checkpoint::SUPERVISOR_IDENTITY_MISMATCH),
        ..Default::default()
    };
    let (holder, lease) = (holder(&relay, fence, false), lease(&relay, &state));

    let error = move_here(&lease, &holder, &importer, &store, &state, true, 1_200)
        .await
        .unwrap_err();

    assert_eq!(
        error.code,
        ferryx_hub::checkpoint::SUPERVISOR_IDENTITY_MISMATCH
    );
    assert!(
        lease.acquires.lock().is_empty(),
        "force does not skip the identity check"
    );
    assert_eq!(relay.row().holder_machine_id, A);
    assert!(!state.reflects(&checkpoint_id_of(b"older")));
}

#[tokio::test]
async fn a_clean_stop_publishes_the_final_checkpoint_before_it_releases() {
    let log = parking_lot::Mutex::new(Vec::new());
    let steps = &log;
    let outcome = publish_then_release(
        move || async move {
            steps.lock().push("publish");
            Ok(Some("final".to_owned()))
        },
        move || async move {
            steps.lock().push("release");
            true
        },
    )
    .await;
    assert_eq!(
        outcome,
        CleanStop::Released {
            checkpoint: Some("final".into())
        }
    );
    assert_eq!(*log.lock(), vec!["publish", "release"]);

    // The relay did not release: reported, not hidden.
    let outcome = publish_then_release(
        || async { Ok(Some("final".to_owned())) },
        || async { false },
    )
    .await;
    assert_eq!(
        outcome,
        CleanStop::NotReleased {
            checkpoint: Some("final".into())
        }
    );
}

#[tokio::test]
async fn a_clean_stop_without_a_final_checkpoint_keeps_the_lease() {
    let flag = parking_lot::Mutex::new(false);
    let released = &flag;
    let outcome = publish_then_release(
        || async { Err("export failed".to_owned()) },
        move || async move {
            *released.lock() = true;
            true
        },
    )
    .await;
    assert_eq!(
        outcome,
        CleanStop::NotPublished {
            error: "export failed".into()
        }
    );
    assert!(!*flag.lock(), "no release recording an older checkpoint");
}

#[test]
fn auto_promotion_needs_the_recorded_checkpoint() {
    let relay = Relay::new();
    expired_with(&relay, b"synced");
    let (_dir, store) = store();
    let state = CheckpointState::default();

    // No checkpoint here: no promotion, and status says why.
    state.note_query(&relay.query(B), B);
    assert!(!state.may_auto_acquire());
    assert_eq!(promotion_code(&state), Some("CHECKPOINT_MISSING"));

    // A stale one: still none.
    state.set_local(Some(
        store
            .save(&checkpoint_id_of(b"older"), b"older", 900, true)
            .unwrap(),
    ));
    state.note_query(&relay.query(B), B);
    assert!(!state.may_auto_acquire());
    assert_eq!(promotion_code(&state), Some("CHECKPOINT_STALE"));
    let status = state.status(1_000);
    assert_eq!(status.checkpoint_id, Some(checkpoint_id_of(b"older")));
    assert_eq!(status.checkpoint_age_secs, Some(100));
    assert!(status
        .block_reason
        .is_some_and(|reason| reason.contains("stale")));

    // The matching one: promotable, and the relay grants it unforced.
    let synced = store
        .save(&checkpoint_id_of(b"synced"), b"synced", 1_100, true)
        .unwrap();
    state.set_local(Some(synced.clone()));
    state.note_query(&relay.query(B), B);
    assert!(state.may_auto_acquire());
    assert_eq!(promotion_code(&state), None);
    assert!(relay.acquire(B, Some(synced.id.as_str()), false).is_ok());

    // A machine whose owner stopped the hub never takes part.
    state.set_hub_stopped(true);
    assert!(!state.may_auto_acquire());
    assert_eq!(promotion_code(&state), Some("HUB_STOPPED"));
}

#[test]
fn a_live_holder_blocks_auto_promotion() {
    let relay = Relay::new();
    relay.acquire(A, None, false).unwrap();
    let state = CheckpointState::default();
    state.note_query(&relay.query(B), B);
    assert!(!state.may_auto_acquire());
    assert_eq!(promotion_code(&state), Some("LEASE_HELD"));
}

fn promotion_code(state: &CheckpointState) -> Option<&'static str> {
    state.block_reason().map(|block| match block {
        PromotionBlock::HubStopped => "HUB_STOPPED",
        PromotionBlock::CheckpointMissing { .. } => "CHECKPOINT_MISSING",
        PromotionBlock::CheckpointStale { .. } => "CHECKPOINT_STALE",
        PromotionBlock::HolderLive { .. } => "LEASE_HELD",
        PromotionBlock::Refused { .. } => "REFUSED",
    })
}

#[test]
fn the_store_keeps_the_newest_two_owner_only() {
    let (_dir, store) = store();
    let ids: Vec<String> = [b"one".as_slice(), b"two".as_slice(), b"three".as_slice()]
        .iter()
        .enumerate()
        .map(|(at, bytes)| {
            store
                .save(&checkpoint_id_of(bytes), bytes, at as u64, true)
                .unwrap()
                .id
        })
        .collect();
    assert_eq!(store.newest().map(|entry| entry.id), Some(ids[2].clone()));
    assert!(store.find(&ids[1]).is_some());
    assert!(
        !store.path_of(&ids[0]).exists(),
        "only the newest two are kept"
    );
    assert!(
        store.save(&ids[0], b"not one", 9, true).is_err(),
        "an archive must match its id"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(store.path_of(&ids[2]))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
}

/// A move and this machine's own standby pull store what they fetched at the same time: neither
/// fails, and the index lists both.
#[tokio::test]
async fn overlapping_saves_both_succeed_and_are_both_listed() {
    let (_dir, store) = store();
    for round in 0..64u64 {
        let (moved, pulled) = (format!("moved {round}"), format!("pulled {round}"));
        let ids = [&moved, &pulled].map(|bytes| checkpoint_id_of(bytes.as_bytes()));
        let (by_move, by_pull) = tokio::join!(
            save_blocking(&store, &ids[0], moved.into_bytes(), round),
            save_blocking(&store, &ids[1], pulled.into_bytes(), round),
        );
        by_move.unwrap();
        by_pull.unwrap();
        for id in &ids {
            assert!(store.find(id).is_some(), "round {round}: {id} is lost");
        }
        assert_eq!(
            store.archive_ids().len(),
            KEEP_NEWEST,
            "round {round}: an archive the index does not list stays"
        );
    }
}

/// A corrupt index does not leak archives: the next save keeps only the archive it stores
/// and rewrites a readable index.
#[test]
fn a_corrupt_index_prunes_orphaned_archives_on_the_next_save() {
    let (_dir, store) = store();
    let old: Vec<String> = [b"one".as_slice(), b"two".as_slice()]
        .iter()
        .enumerate()
        .map(|(at, bytes)| {
            store
                .save(&checkpoint_id_of(bytes), bytes, at as u64, true)
                .unwrap()
                .id
        })
        .collect();
    std::fs::write(store.dir.join(INDEX_FILE), b"{not json").unwrap();
    assert_eq!(store.newest(), None, "a corrupt index lists nothing");

    let fresh = store
        .save(&checkpoint_id_of(b"three"), b"three", 5, false)
        .unwrap();

    for id in &old {
        assert!(!store.path_of(id).exists(), "orphan {id} is pruned");
    }
    assert_eq!(store.newest(), Some(fresh.clone()));
    let index: Vec<StoredCheckpoint> =
        serde_json::from_slice(&std::fs::read(store.dir.join(INDEX_FILE)).unwrap()).unwrap();
    assert_eq!(index, vec![fresh]);
}

/// A's clean stop: it publishes `last` after its hub ended and releases recording it.
fn stopped_with(relay: &Relay, last: &[u8]) -> u64 {
    let id = checkpoint_id_of(last);
    let fence = relay.acquire(A, None, false).unwrap();
    assert!(relay
        .tx(|tx, now| lease::release(
            tx,
            USER,
            lease::DEFAULT_SUPERVISOR_ID,
            A,
            fence,
            now,
            Some(id.as_str())
        ))
        .unwrap());
    fence
}

/// Todo 7: the owner stopped the hub on A, so its bot has no holder and the lease records A's
/// final checkpoint, naming an `omo` conversation. Moving the bot to B continues that state; it
/// was refused as if it went back to an older one.
#[tokio::test]
async fn a_bot_whose_holder_stopped_cleanly_moves_with_its_final_checkpoint() {
    let relay = Relay::new();
    let fence = stopped_with(&relay, b"final");
    let (_dir, store) = store();
    let state = CheckpointState::default();
    let importer = Importer {
        refuse_restore: true,
        ..Default::default()
    };
    let (holder, lease) = (holder(&relay, fence, true), lease(&relay, &state));
    *holder.archive.lock() = b"final".to_vec();

    let moved = move_here(&lease, &holder, &importer, &store, &state, false, 1_010).await;

    assert_eq!(moved, Ok(true));
    assert_eq!(
        *importer.imported.lock(),
        vec![(
            store.path_of(&checkpoint_id_of(b"final")),
            ImportKind::Handoff
        )]
    );
    let row = relay.row();
    assert_eq!((row.holder_machine_id.as_str(), row.fence), (B, fence + 1));
}

/// A lapsed holder reported `synced` and may have run on: B neither imports it over the refusal
/// nor takes the lease, and says which machine to start.
#[tokio::test]
async fn a_move_of_a_lapsed_bot_is_still_a_restore_and_names_the_machine_to_start() {
    let relay = Relay::new();
    let fence = expired_with(&relay, b"synced");
    let (_dir, store) = store();
    let state = CheckpointState::default();
    state.set_local(Some(
        store
            .save(&checkpoint_id_of(b"synced"), b"synced", 1_100, true)
            .unwrap(),
    ));
    let importer = Importer {
        refuse_restore: true,
        ..Default::default()
    };
    let (holder, lease) = (holder(&relay, fence, false), lease(&relay, &state));

    let error = move_here(&lease, &holder, &importer, &store, &state, false, 1_200)
        .await
        .unwrap_err();

    assert_eq!(
        error.code,
        ferryx_hub::checkpoint::CHECKPOINT_PROVIDER_ROLLBACK_UNSUPPORTED
    );
    assert!(error.message.contains("Laptop mach-a"), "{}", error.message);
    assert!(importer.imported.lock().is_empty());
    assert!(lease.acquires.lock().is_empty());
    assert_eq!(relay.row().holder_machine_id, A);
}

/// Only a release that recorded the checkpoint itself says it is final: not one that recorded
/// none in the second of the holder's last report, nor the holder's removal from the account.
#[test]
fn only_a_release_that_recorded_its_checkpoint_is_final() {
    let told = |relay: &Relay| relay.query(B).released.unwrap().records_final_state();
    let last = checkpoint_id_of(b"last");

    let relay = Relay::new();
    stopped_with(&relay, b"last");
    assert_eq!(told(&relay), Some(true));

    let relay = Relay::new();
    let fence = relay.acquire(A, Some(last.as_str()), false).unwrap();
    relay
        .tx(|tx, now| {
            let renewed = lease::renew(
                tx,
                USER,
                lease::DEFAULT_SUPERVISOR_ID,
                A,
                fence,
                now,
                Some(last.as_str()),
            )?;
            assert_eq!(renewed.checkpoint_at, Some(now));
            lease::release(tx, USER, lease::DEFAULT_SUPERVISOR_ID, A, fence, now, None)
        })
        .unwrap();
    assert_eq!(relay.row().checkpoint_id.as_deref(), Some(last.as_str()));
    assert_eq!(told(&relay), Some(false));

    // A standby that finds such a row free takes it as a restore; from a relay that does not say
    // (`None`), a plain release still counts as the clean stop it always was there.
    for (says, kind) in [
        (Some(true), ImportKind::Handoff),
        (Some(false), ImportKind::Restore),
        (None, ImportKind::Handoff),
    ] {
        let state = CheckpointState::default();
        state.set_local(Some(StoredCheckpoint {
            id: last.clone(),
            at: 1,
            pulled: true,
        }));
        let mut ack = relay.query(B);
        ack.released.as_mut().unwrap().final_checkpoint = says;
        state.note_query(&ack, B);
        state.note_granted(Some(last.as_str()), false, Some(fence + 1));
        assert_eq!(
            state.pending_import(),
            Some((last.clone(), kind)),
            "{says:?}"
        );
    }
}

/// A takeover without the recorded state stays visible while this machine renews its lease, and the
/// next takeover starts clean.
#[test]
fn a_takeover_without_the_recorded_state_is_told_until_the_next_one() {
    let state = CheckpointState::default();
    state.note_granted(None, false, Some(1));
    state.note_import_refused(MoveError::new(409, "REFUSED", "too old"), true);
    state.note_granted(None, true, Some(1));
    let problem = state.status(0).takeover_problem.expect("still told");
    assert_eq!(problem.code, "REFUSED");
    assert!(
        problem.message.contains("own older copy"),
        "{}",
        problem.message
    );
    state.note_granted(None, false, Some(2));
    assert_eq!(state.status(0).takeover_problem, None);
}
