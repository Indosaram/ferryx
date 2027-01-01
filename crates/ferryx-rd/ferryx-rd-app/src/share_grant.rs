//! Host-side store of time-limited share grants.
//!
//! The owner issues a grant and hands its one-time ticket to a viewer. The store keeps only a
//! hash of the ticket, and redeeming it binds the grant to that viewer until the grant expires or
//! is revoked. Everything lives in memory, so a host restart ends every share.

use std::{
    collections::BTreeMap,
    fmt,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use ferryx_rd_proto::{
    ShareGrantIssueResponse, ShareGrantSummary, ShareScope, MAX_GRANTS, MAX_SHARE_LABEL_BYTES,
    MAX_SHARE_TTL_SECS,
};
use rand::{rngs::OsRng, RngCore};
use sha2::{Digest, Sha256};
use tokio::sync::watch;

/// The longest a join ticket stays redeemable, however long its grant lasts.
pub const MAX_TICKET_TTL_SECS: u64 = 600;
/// How often a waiting connection reads the clock again, since timers stop while a host sleeps.
const EXPIRY_RECHECK_SECS: u64 = 5;

/// Current Unix time in seconds.
pub type ShareClock = Arc<dyn Fn() -> u64 + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ShareGrantError {
    #[error("a share lasts between 1 second and 24 hours")]
    InvalidTtl,
    #[error("a share label is at most 128 bytes")]
    InvalidLabel,
    #[error("this machine already has the most shares it can hold; revoke one first")]
    TooManyGrants,
    #[error("this share has ended or does not exist")]
    Ended,
    #[error("this join ticket is not valid")]
    InvalidTicket,
    #[error("this join ticket was already used")]
    TicketUsed,
    #[error("this join ticket has expired")]
    TicketExpired,
    #[error("this share was joined from another device")]
    OtherViewer,
    #[error("this share is view-only")]
    ViewOnly,
}

struct Grant {
    label: String,
    scope: ShareScope,
    issued_at: u64,
    expires_at: u64,
    ticket_hash: [u8; 32],
    ticket_expires_at: u64,
    /// The viewer that redeemed the ticket.
    viewer: Option<String>,
    /// Dropped with the grant, which ends every [`ShareConnection`] of it.
    alive: watch::Sender<()>,
}

pub struct ShareGrantStore {
    clock: ShareClock,
    grants: Mutex<BTreeMap<String, Grant>>,
}

impl Default for ShareGrantStore {
    fn default() -> Self {
        Self::with_clock(Arc::new(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_secs())
        }))
    }
}

impl ShareGrantStore {
    pub fn with_clock(clock: ShareClock) -> Self {
        Self {
            clock,
            grants: Mutex::default(),
        }
    }

    /// The grants that have not expired, and the time they were checked at.
    fn live(&self) -> (MutexGuard<'_, BTreeMap<String, Grant>>, u64) {
        let mut grants = self.grants.lock().expect("share grant store poisoned");
        let now = (self.clock)();
        grants.retain(|_, grant| now < grant.expires_at);
        (grants, now)
    }

    /// The response is the only place the ticket ever appears in plain text.
    pub fn issue(
        &self,
        label: &str,
        scope: ShareScope,
        ttl_secs: u32,
    ) -> Result<ShareGrantIssueResponse, ShareGrantError> {
        if !(1..=MAX_SHARE_TTL_SECS).contains(&ttl_secs) {
            return Err(ShareGrantError::InvalidTtl);
        }
        if label.len() > MAX_SHARE_LABEL_BYTES {
            return Err(ShareGrantError::InvalidLabel);
        }
        let (mut grants, now) = self.live();
        if grants.len() >= MAX_GRANTS {
            return Err(ShareGrantError::TooManyGrants);
        }
        let grant_id = random_hex::<16>();
        let ticket = random_hex::<32>();
        let ttl = u64::from(ttl_secs);
        let expires_at = now.saturating_add(ttl);
        grants.insert(
            grant_id.clone(),
            Grant {
                label: label.to_owned(),
                scope,
                issued_at: now,
                expires_at,
                ticket_hash: hash(&ticket),
                ticket_expires_at: now.saturating_add(ttl.min(MAX_TICKET_TTL_SECS)),
                viewer: None,
                alive: watch::channel(()).0,
            },
        );
        Ok(ShareGrantIssueResponse {
            grant_id,
            scope,
            ttl_secs,
            issued_at_unix: now,
            expires_at_unix: expires_at,
            ticket,
        })
    }

    /// Spends the ticket and binds the grant to `viewer`, who may [`connect`](Self::connect)
    /// again until the grant ends.
    pub fn redeem(
        &self,
        grant_id: &str,
        ticket: &str,
        viewer: &str,
    ) -> Result<ShareConnection, ShareGrantError> {
        let (mut grants, now) = self.live();
        let grant = grants.get_mut(grant_id).ok_or(ShareGrantError::Ended)?;
        if grant.ticket_hash != hash(ticket) {
            return Err(ShareGrantError::InvalidTicket);
        }
        if grant.viewer.is_some() {
            return Err(ShareGrantError::TicketUsed);
        }
        if now >= grant.ticket_expires_at {
            return Err(ShareGrantError::TicketExpired);
        }
        grant.viewer = Some(viewer.to_owned());
        Ok(self.connection(grant_id, grant))
    }

    /// The access `viewer` got when it redeemed this grant's ticket.
    pub fn connect(
        &self,
        grant_id: &str,
        viewer: &str,
    ) -> Result<ShareConnection, ShareGrantError> {
        let (grants, _) = self.live();
        let grant = grants.get(grant_id).ok_or(ShareGrantError::Ended)?;
        if grant.viewer.as_deref() != Some(viewer) {
            return Err(ShareGrantError::OtherViewer);
        }
        Ok(self.connection(grant_id, grant))
    }

    fn connection(&self, grant_id: &str, grant: &Grant) -> ShareConnection {
        ShareConnection {
            grant_id: grant_id.to_owned(),
            scope: grant.scope,
            expires_at: grant.expires_at,
            clock: Arc::clone(&self.clock),
            alive: grant.alive.subscribe(),
        }
    }

    /// Ends the grant and every connection of it. Returns whether it was still live.
    pub fn revoke(&self, grant_id: &str) -> bool {
        self.live().0.remove(grant_id).is_some()
    }

    /// Ends every grant `viewer` redeemed.
    pub fn revoke_viewer(&self, viewer: &str) {
        self.live()
            .0
            .retain(|_, grant| grant.viewer.as_deref() != Some(viewer));
    }

    /// The live grants, oldest first; `active` means a viewer has redeemed the ticket.
    pub fn list(&self) -> Vec<ShareGrantSummary> {
        let mut summaries: Vec<_> = self
            .live()
            .0
            .iter()
            .map(|(grant_id, grant)| ShareGrantSummary {
                grant_id: grant_id.clone(),
                scope: grant.scope,
                label: grant.label.clone(),
                issued_at_unix: grant.issued_at,
                expires_at_unix: grant.expires_at,
                active: grant.viewer.is_some(),
            })
            .collect();
        summaries.sort_by_key(|summary| summary.issued_at_unix);
        summaries
    }

    pub fn is_live(&self, grant_id: &str) -> bool {
        self.live().0.contains_key(grant_id)
    }
}

/// A redeemed grant as one connection holds it.
#[derive(Clone)]
pub struct ShareConnection {
    grant_id: String,
    scope: ShareScope,
    expires_at: u64,
    clock: ShareClock,
    alive: watch::Receiver<()>,
}

impl fmt::Debug for ShareConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShareConnection")
            .field("grant_id", &self.grant_id)
            .field("scope", &self.scope)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

impl ShareConnection {
    pub fn grant_id(&self) -> &str {
        &self.grant_id
    }

    pub fn scope(&self) -> ShareScope {
        self.scope
    }

    pub fn expires_at_unix(&self) -> u64 {
        self.expires_at
    }

    /// Checked before every request of this connection.
    pub fn authorize_view(&self) -> Result<(), ShareGrantError> {
        if self.alive.has_changed().is_err() || (self.clock)() >= self.expires_at {
            return Err(ShareGrantError::Ended);
        }
        Ok(())
    }

    /// Checked before every input event and every attempt to take control.
    pub fn authorize_control(&self) -> Result<(), ShareGrantError> {
        self.authorize_view()?;
        match self.scope {
            ShareScope::Control => Ok(()),
            ShareScope::Watch => Err(ShareGrantError::ViewOnly),
        }
    }

    /// Resolves once the grant is revoked or expires.
    pub async fn ended(&self) {
        let mut alive = self.alive.clone();
        while self.authorize_view().is_ok() {
            let left = self.expires_at.saturating_sub((self.clock)());
            tokio::select! {
                _ = alive.changed() => {}
                () = tokio::time::sleep(Duration::from_secs(left.min(EXPIRY_RECHECK_SECS))) => {}
            }
        }
    }
}

fn hash(ticket: &str) -> [u8; 32] {
    Sha256::digest(ticket.as_bytes()).into()
}

fn random_hex<const N: usize>() -> String {
    let mut bytes = [0_u8; N];
    OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    const START: u64 = 1_800_000_000;
    const VIEWER: &str = "device-a";

    fn store() -> (ShareGrantStore, Arc<AtomicU64>) {
        let now = Arc::new(AtomicU64::new(START));
        let clock = Arc::clone(&now);
        let store = ShareGrantStore::with_clock(Arc::new(move || clock.load(Ordering::SeqCst)));
        (store, now)
    }

    #[test]
    fn a_control_share_is_issued_redeemed_connected_and_listed() {
        let (store, _) = store();
        let issued = store.issue("Alice", ShareScope::Control, 3600).unwrap();
        assert_eq!(issued.expires_at_unix, START + 3600);
        assert!(!store.list()[0].active);

        let redeemed = store
            .redeem(&issued.grant_id, &issued.ticket, VIEWER)
            .unwrap();
        assert_eq!(redeemed.scope(), ShareScope::Control);
        assert_eq!(redeemed.expires_at_unix(), START + 3600);

        let connection = store.connect(&issued.grant_id, VIEWER).unwrap();
        assert_eq!(connection.authorize_control(), Ok(()));
        assert_eq!(
            store.list(),
            [ShareGrantSummary {
                grant_id: issued.grant_id,
                scope: ShareScope::Control,
                label: "Alice".into(),
                issued_at_unix: START,
                expires_at_unix: START + 3600,
                active: true,
            }]
        );
    }

    #[test]
    fn a_watch_share_may_see_but_not_send_input_or_take_control() {
        let (store, _) = store();
        let issued = store.issue("", ShareScope::Watch, 60).unwrap();
        let connection = store
            .redeem(&issued.grant_id, &issued.ticket, VIEWER)
            .unwrap();
        assert_eq!(connection.authorize_view(), Ok(()));
        assert_eq!(
            connection.authorize_control(),
            Err(ShareGrantError::ViewOnly)
        );
    }

    #[test]
    fn a_ticket_expires_after_ten_minutes_or_with_a_shorter_grant() {
        let (store, now) = store();
        let long = store.issue("", ShareScope::Watch, 3600).unwrap();
        let other = store.issue("", ShareScope::Watch, 3600).unwrap();
        let short = store.issue("", ShareScope::Watch, 30).unwrap();

        now.store(START + 30, Ordering::SeqCst);
        assert_eq!(
            store
                .redeem(&short.grant_id, &short.ticket, VIEWER)
                .unwrap_err(),
            ShareGrantError::Ended
        );
        now.store(START + MAX_TICKET_TTL_SECS - 1, Ordering::SeqCst);
        store
            .redeem(&other.grant_id, &other.ticket, VIEWER)
            .unwrap();
        now.store(START + MAX_TICKET_TTL_SECS, Ordering::SeqCst);
        assert_eq!(
            store
                .redeem(&long.grant_id, &long.ticket, VIEWER)
                .unwrap_err(),
            ShareGrantError::TicketExpired
        );
    }

    #[test]
    fn a_ticket_works_once_and_only_for_the_viewer_that_used_it() {
        let (store, _) = store();
        let issued = store.issue("", ShareScope::Control, 60).unwrap();
        assert_eq!(
            store.connect(&issued.grant_id, VIEWER).unwrap_err(),
            ShareGrantError::OtherViewer
        );
        // A wrong guess does not spend the ticket.
        assert_eq!(
            store.redeem(&issued.grant_id, "guess", VIEWER).unwrap_err(),
            ShareGrantError::InvalidTicket
        );
        store
            .redeem(&issued.grant_id, &issued.ticket, VIEWER)
            .unwrap();
        assert_eq!(
            store
                .redeem(&issued.grant_id, &issued.ticket, VIEWER)
                .unwrap_err(),
            ShareGrantError::TicketUsed
        );
        assert_eq!(
            store.connect(&issued.grant_id, "device-b").unwrap_err(),
            ShareGrantError::OtherViewer
        );
    }

    #[test]
    fn the_store_keeps_a_hash_of_the_ticket() {
        let (store, _) = store();
        let issued = store.issue("", ShareScope::Watch, 60).unwrap();
        let grants = store.grants.lock().unwrap();
        let stored = grants[&issued.grant_id].ticket_hash;
        assert_eq!(stored, hash(&issued.ticket));
        assert_ne!(stored.as_slice(), issued.ticket.as_bytes());
    }

    #[test]
    fn issue_is_bounded_and_expired_grants_free_their_place() {
        let (store, now) = store();
        for ttl_secs in [0, MAX_SHARE_TTL_SECS + 1] {
            assert_eq!(
                store.issue("", ShareScope::Watch, ttl_secs).unwrap_err(),
                ShareGrantError::InvalidTtl
            );
        }
        let label = "a".repeat(MAX_SHARE_LABEL_BYTES + 1);
        assert_eq!(
            store.issue(&label, ShareScope::Watch, 1).unwrap_err(),
            ShareGrantError::InvalidLabel
        );
        for _ in 0..MAX_GRANTS {
            store.issue("", ShareScope::Watch, 10).unwrap();
        }
        assert_eq!(
            store.issue("", ShareScope::Watch, 10).unwrap_err(),
            ShareGrantError::TooManyGrants
        );
        now.store(START + 10, Ordering::SeqCst);
        store.issue("", ShareScope::Watch, 10).unwrap();
        assert_eq!(store.list().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn revoking_ends_every_connection() {
        let (store, _) = store();
        let issued = store.issue("", ShareScope::Control, 60).unwrap();
        let first = store
            .redeem(&issued.grant_id, &issued.ticket, VIEWER)
            .unwrap();
        let second = store.connect(&issued.grant_id, VIEWER).unwrap();
        let ended = async { tokio::join!(first.ended(), second.ended()) };
        let (_, revoked) = tokio::join!(ended, async { store.revoke(&issued.grant_id) });
        assert!(revoked);
        assert_eq!(first.authorize_control(), Err(ShareGrantError::Ended));
        assert!(!store.revoke(&issued.grant_id));
        assert_eq!(
            store.connect(&issued.grant_id, VIEWER).unwrap_err(),
            ShareGrantError::Ended
        );
        assert!(store.list().is_empty());
    }

    #[test]
    fn revoking_a_viewer_ends_only_its_shares() {
        let (store, _) = store();
        let mut shares = Vec::new();
        for viewer in [VIEWER, "device-b"] {
            let issued = store.issue("", ShareScope::Watch, 60).unwrap();
            shares.push(
                store
                    .redeem(&issued.grant_id, &issued.ticket, viewer)
                    .unwrap(),
            );
        }
        store.revoke_viewer(VIEWER);
        assert_eq!(shares[0].authorize_view(), Err(ShareGrantError::Ended));
        assert_eq!(shares[1].authorize_view(), Ok(()));
    }

    #[tokio::test(start_paused = true)]
    async fn expiry_ends_a_connection_without_a_store_call() {
        let (store, now) = store();
        let issued = store.issue("", ShareScope::Control, 60).unwrap();
        let connection = store
            .redeem(&issued.grant_id, &issued.ticket, VIEWER)
            .unwrap();
        let ((), ()) = tokio::join!(connection.ended(), async {
            now.store(START + 60, Ordering::SeqCst);
        });
        assert_eq!(connection.authorize_view(), Err(ShareGrantError::Ended));
    }
}
