//! Presence-gated owner API and its standalone socket surface.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use subtle::ConstantTimeEq as _;
use tokio::io::{AsyncWriteExt, BufReader};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::audit::{parse_stats_window, AuditStats, Event, VerifySummary};
use crate::identity::DeviceId;
use crate::import::{parse_import, ImportFormat, ImportReport};
use crate::lease::{
    is_interpreter, revoke_all, revoke_item as revoke_lease_item, revoke_lease, revoke_principal,
    Purpose,
};
use crate::policy::{PolicyDecision, PolicyEngine, PolicyRequest};
use crate::presence::{PresenceError, PresenceMethod};
use crate::store::{
    Item, ItemId, ItemKind, ItemVersionSummary, ResolveMode, ResolveOutcome, Rev, SecretString,
    Version,
};

use super::agent::resolve_approval;
use super::broker::{confirmation_method, Broker, BrokerError, LeaseContext};
use super::grants::GrantLimits;
use super::protocol::{
    ApprovalInfo, ApprovalKind, ApprovalOutcome, Envelope, ErrorBody, ItemSummary, LeaseGrant,
    RemoteAttestation, Reply,
};

/// Target accepted by the emergency revoke operation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RevokeTarget {
    Lease(Uuid),
    Principal(String),
    Item(ItemId),
    All,
}

/// Inputs required to create or update one item.
#[derive(Clone, Debug)]
pub struct ItemInput {
    pub id: Option<ItemId>,
    pub kind: ItemKind,
    pub title: String,
    pub username: Option<String>,
    pub secret: String,
    pub origin: Option<String>,
    pub tags: Vec<String>,
}

/// How the owner answers a needed secret.
#[derive(Clone, Debug)]
pub enum ProvidedItem {
    /// Registers a new item.
    New(Box<(ItemInput, super::provider_admin::ItemPatch)>),
    /// Names an item the vault already holds.
    Existing(ItemId),
}

impl Broker {
    /// Lists pending approval metadata without requiring presence.
    ///
    /// # Errors
    /// Returns an error when the approval map is poisoned.
    pub fn owner_approvals_list(&self) -> Result<Vec<ApprovalInfo>, BrokerError> {
        let approvals = self
            .approvals
            .lock()
            .map_err(|_| BrokerError::Transport("approval mutex poisoned".to_owned()))?;
        Ok(approvals.values().map(|entry| entry.info.clone()).collect())
    }

    /// Approves or rejects a pending approval. Approval requires OS presence.
    ///
    /// # Errors
    /// Returns presence, policy or persistence failures.
    pub async fn owner_decide(
        &self,
        approval_id: Uuid,
        approve: bool,
        ttl_override: Option<i64>,
        interpreter_approved: bool,
    ) -> Result<(), BrokerError> {
        self.decide(
            approval_id,
            approve,
            ttl_override,
            interpreter_approved,
            None,
        )
    }

    /// Approves one request and lets the same agent repeat it within `limits`.
    ///
    /// # Errors
    /// Returns presence, policy or persistence failures.
    pub async fn owner_approve_for_task(
        &self,
        approval_id: Uuid,
        limits: GrantLimits,
        interpreter_approved: bool,
    ) -> Result<(), BrokerError> {
        self.decide(approval_id, true, None, interpreter_approved, Some(limits))
    }

    fn decide(
        &self,
        approval_id: Uuid,
        approve: bool,
        ttl_override: Option<i64>,
        interpreter_approved: bool,
        limits: Option<GrantLimits>,
    ) -> Result<(), BrokerError> {
        let (info, context) = {
            let approvals = self
                .approvals
                .lock()
                .map_err(|_| BrokerError::Transport("approval mutex poisoned".to_owned()))?;
            let entry = approvals
                .get(&approval_id)
                .ok_or_else(|| BrokerError::BadRequest("unknown approval".to_owned()))?;
            (entry.info.clone(), entry.context.clone())
        };
        if approve && matches!(info.kind, ApprovalKind::Need(_)) {
            return Err(BrokerError::BadRequest(
                "a needed secret is registered with need.fulfill".to_owned(),
            ));
        }
        let method = if approve {
            match self.presence.confirm(
                &format!("approve {}", describe_approval(&info)),
                self.config.presence_timeout,
            ) {
                Ok(method) => Some(method),
                Err(error) => {
                    if context.is_some() {
                        self.record_denied(
                            Event::Rejected,
                            &info.principal,
                            info.item_id.clone(),
                            None,
                            super::broker::presence_denial_reason(&error),
                        )?;
                    }
                    return Err(BrokerError::Presence(error));
                }
            }
        } else {
            None
        };
        let outcome = if approve {
            if let (Some(limits), Some(context)) = (limits, &context) {
                self.add_grant(
                    &context.principal,
                    &context.item_id,
                    context.purpose.clone(),
                    limits,
                )?;
            }
            match self.resolve_approved(context, &info, ttl_override, interpreter_approved, method)
            {
                Ok(outcome) => outcome,
                Err(error) => {
                    resolve_approval(self, approval_id, Err(BrokerError::InterpreterRefused))?;
                    return Err(error);
                }
            }
        } else {
            self.record_denied(
                Event::Rejected,
                &info.principal,
                info.item_id.clone(),
                None,
                "owner_rejected",
            )?;
            ApprovalOutcome::Rejected { timeout: false }
        };
        resolve_approval(self, approval_id, Ok(outcome))
    }

    /// Approves a pending approval using a signed remote device attestation.
    ///
    /// Strictly approval-only and never calls [`crate::presence::Presence::confirm`]. Verifies
    /// that `approval_id` is currently pending, that both `request_digest` and the attestation
    /// match [`approval_request_digest`] for that pending request, that the signer is an active
    /// enrolled remote device (never this broker itself), and that the Ed25519 signature covers
    /// `approval_id`, `request_digest`, `interpreter_approved`, `ttl`, and `signer_device_id`.
    ///
    /// # Errors
    /// Returns [`BrokerError::BadRequest`] when `approval_id` is not pending,
    /// [`BrokerError::Denied`] on digest mismatch, [`BrokerError::Unauthorized`] when the
    /// signer or signature is invalid, [`BrokerError::Lease`] on invalid signed `ttl`, and
    /// [`BrokerError::InterpreterRefused`] when an interpreter exec was not signed as approved.
    pub async fn owner_decide_attested(
        &self,
        approval_id: Uuid,
        request_digest: [u8; 32],
        attestation: &RemoteAttestation,
    ) -> Result<(), BrokerError> {
        let info = {
            let approvals = self
                .approvals
                .lock()
                .map_err(|_| BrokerError::Transport("approval mutex poisoned".to_owned()))?;
            let entry = approvals
                .get(&approval_id)
                .ok_or_else(|| BrokerError::BadRequest("unknown approval".to_owned()))?;
            entry.info.clone()
        };
        if matches!(info.kind, ApprovalKind::Need(_)) {
            return Err(BrokerError::BadRequest(
                "a needed secret is registered with need.fulfill".to_owned(),
            ));
        }
        if !bool::from(
            request_digest
                .as_slice()
                .ct_eq(attestation.request_digest.as_slice()),
        ) {
            self.record_denied(
                Event::Rejected,
                &info.principal,
                info.item_id.clone(),
                None,
                "attestation_digest_mismatch",
            )?;
            return Err(BrokerError::Denied);
        }
        self.verify_attestation(&info, attestation)?;

        if let Some(ttl_secs) = attestation.ttl {
            crate::lease::Lease::validate_ttl(ttl_secs)?;
        }
        if let Some(limits) = attestation.grant {
            super::grants::validate(&info.principal, limits)?;
        }

        let pending = self
            .take_pending(approval_id)?
            .ok_or_else(|| BrokerError::BadRequest("unknown approval".to_owned()))?;
        if let (Some(limits), Some(context)) = (attestation.grant, &pending.context) {
            if let Err(error) = self.add_grant(
                &context.principal,
                &context.item_id,
                context.purpose.clone(),
                limits,
            ) {
                let _ = pending.reply.send(Err(BrokerError::Denied));
                return Err(error);
            }
        }
        let outcome = match self.resolve_approved(
            pending.context,
            &pending.info,
            attestation.ttl,
            attestation.interpreter_approved,
            Some(PresenceMethod::RemoteAttested),
        ) {
            Ok(outcome) => outcome,
            Err(error) => {
                let reply_error = if matches!(error, BrokerError::InterpreterRefused) {
                    BrokerError::InterpreterRefused
                } else {
                    BrokerError::Denied
                };
                let _ = pending.reply.send(Err(reply_error));
                return Err(error);
            }
        };
        pending
            .reply
            .send(Ok(outcome))
            .map_err(|_| BrokerError::Transport("approval receiver dropped".to_owned()))?;
        Ok(())
    }

    fn resolve_approved(
        &self,
        context: Option<LeaseContext>,
        info: &ApprovalInfo,
        ttl_override: Option<i64>,
        interpreter_approved: bool,
        method: Option<PresenceMethod>,
    ) -> Result<ApprovalOutcome, BrokerError> {
        let approver = method.map(confirmation_method);
        match context {
            Some(mut context) => {
                if let Purpose::Exec {
                    program_path,
                    interpreter_approved: flag,
                    ..
                } = &mut context.purpose
                {
                    if is_interpreter(program_path) {
                        if !interpreter_approved {
                            return Err(BrokerError::InterpreterRefused);
                        }
                        *flag = true;
                    }
                }
                let ttl = ttl_override
                    .map(|seconds| Duration::from_secs(u64::try_from(seconds).unwrap_or(0)))
                    .unwrap_or(context.ttl);
                self.record(
                    Event::Approved,
                    &context.principal,
                    Some(context.item_id.clone()),
                    None,
                    None,
                    approver.map(str::to_owned),
                )?;
                Ok(ApprovalOutcome::Lease(self.issue_lease(
                    &context,
                    ttl,
                    context.max_uses,
                    approver,
                )?))
            }
            None => {
                let name = match &info.kind {
                    ApprovalKind::RegisterAgent { name } => name.clone(),
                    ApprovalKind::ListItems => {
                        self.record(
                            Event::Approved,
                            &info.principal,
                            None,
                            None,
                            Some("list_items".to_owned()),
                            approver.map(str::to_owned),
                        )?;
                        return Ok(ApprovalOutcome::Listed);
                    }
                    ApprovalKind::Lease { .. } | ApprovalKind::Need(_) => {
                        return Err(BrokerError::BadRequest("missing lease context".into()))
                    }
                };
                let mut bytes = [0_u8; 32];
                getrandom::fill(&mut bytes)
                    .map_err(|error| BrokerError::Transport(error.to_string()))?;
                let capability = BASE64.encode(bytes);
                let principal = format!("agent:{name}:{}", &capability[..8]);
                let digest = hex::encode(Sha256::digest(capability.as_bytes()));
                let mut capabilities = self.capabilities()?;
                capabilities.entries.insert(digest, principal.clone());
                self.save_capabilities(&capabilities)?;
                self.record(
                    Event::Approved,
                    "owner",
                    None,
                    None,
                    None,
                    approver.map(str::to_owned),
                )?;
                Ok(ApprovalOutcome::Register {
                    principal,
                    capability,
                })
            }
        }
    }

    /// Lists live item metadata only; secrets are never decrypted for the reply.
    ///
    /// # Errors
    /// Returns store or integrity failures.
    pub fn owner_items_list(&self) -> Result<Vec<ItemSummary>, BrokerError> {
        Ok(self
            .store()?
            .list()?
            .into_iter()
            .map(|summary| ItemSummary {
                id: summary.id,
                kind: summary.kind,
                title: summary.title,
                tags: summary.tags,
                origin: summary.origin,
                version: summary.version.value(),
            })
            .collect())
    }

    /// Adds one encrypted item after a broker-side presence confirmation.
    ///
    /// # Errors
    /// Returns presence, store or audit failures.
    pub fn owner_item_add(&self, input: &ItemInput) -> Result<ItemId, BrokerError> {
        self.owner_item_add_with(input, super::provider_admin::ItemPatch::default())
    }

    /// Adds one item together with its link and delivery settings, under one presence check.
    ///
    /// # Errors
    /// Returns validation, presence, store or audit failures.
    pub fn owner_item_add_with(
        &self,
        input: &ItemInput,
        settings: super::provider_admin::ItemPatch,
    ) -> Result<ItemId, BrokerError> {
        let mut item = build_item(input.id.clone().unwrap_or_default(), input);
        settings.apply(&mut item)?;
        let method = self.confirm_owner("add vault item")?;
        self.store_new_item(input, &item, method)
    }

    /// Adds one item whose owner decision has already been verified.
    pub(super) fn add_confirmed(
        &self,
        input: &ItemInput,
        settings: super::provider_admin::ItemPatch,
        method: PresenceMethod,
    ) -> Result<ItemId, BrokerError> {
        let mut item = build_item(input.id.clone().unwrap_or_default(), input);
        settings.apply(&mut item)?;
        self.store_new_item(input, &item, method)
    }

    fn store_new_item(
        &self,
        input: &ItemInput,
        item: &Item,
        method: PresenceMethod,
    ) -> Result<ItemId, BrokerError> {
        let id = item.id.clone();
        let mut store = self.store()?;
        if input.id.is_some() && store.get(&id).is_ok() {
            return Err(BrokerError::Store(crate::store::StoreError::AlreadyExists));
        }
        store.add(item)?;
        self.record(
            Event::ItemAdded,
            "owner",
            Some(id.clone()),
            None,
            None,
            Some(confirmation_method(method).to_owned()),
        )?;
        Ok(id)
    }

    /// Answers a [`NeedRequest`](super::protocol::NeedRequest) with an item the owner just
    /// registered or already had.
    ///
    /// # Errors
    /// Returns a bad request when no such need is pending, plus presence and store failures.
    pub fn owner_need_fulfill(
        &self,
        approval_id: Uuid,
        provided: ProvidedItem,
    ) -> Result<ItemId, BrokerError> {
        let pending = self
            .owner_approvals_list()?
            .into_iter()
            .any(|info| info.id == approval_id && matches!(info.kind, ApprovalKind::Need(_)));
        if !pending {
            return Err(BrokerError::BadRequest("unknown need".to_owned()));
        }
        let id = match provided {
            ProvidedItem::Existing(id) => {
                let title = self.store()?.get(&id)?.item.title;
                self.confirm_owner(&format!("let the agent know about \"{title}\""))?;
                id
            }
            ProvidedItem::New(new) => self.owner_item_add_with(&new.0, new.1)?,
        };
        resolve_approval(self, approval_id, Ok(ApprovalOutcome::Provided(id.clone())))?;
        Ok(id)
    }

    /// Updates one encrypted item after a broker-side presence confirmation.
    ///
    /// # Errors
    /// Returns presence, store or audit failures.
    pub fn owner_item_update(&self, input: &ItemInput) -> Result<(), BrokerError> {
        self.confirm_owner("update vault item")?;
        let id = input
            .id
            .clone()
            .ok_or_else(|| BrokerError::BadRequest("item id is required".to_owned()))?;
        let mut item = build_item(id.clone(), input);
        let mut store = self.store()?;
        // This input cannot express link or delivery settings, so it must not erase them.
        for (name, value) in store.get(&id)?.item.fields {
            if name.starts_with("kfx.") {
                item.fields.insert(name, value);
            }
        }
        store.update(&item)?;
        self.record(Event::ItemUpdated, "owner", Some(id), None, None, None)?;
        Ok(())
    }

    /// Tombstones one item after a broker-side presence confirmation.
    ///
    /// # Errors
    /// Returns presence, store or audit failures.
    pub fn owner_item_delete(&self, id: &ItemId) -> Result<(), BrokerError> {
        self.confirm_owner("delete vault item")?;
        let mut store = self.store()?;
        store.delete(id)?;
        self.record(
            Event::ItemDeleted,
            "owner",
            Some(id.clone()),
            None,
            None,
            None,
        )?;
        Ok(())
    }

    /// Lists metadata-only version heads (or restorable deleted heads) for one item.
    ///
    /// # Errors
    /// Returns store or integrity failures.
    pub fn owner_item_versions(&self, id: &ItemId) -> Result<Vec<ItemVersionSummary>, BrokerError> {
        Ok(self.store()?.item_versions(id)?)
    }

    /// Resolves concurrent versions of a live item after broker-side presence confirmation.
    ///
    /// # Errors
    /// Returns presence, store, or audit failures.
    pub fn owner_item_resolve(
        &self,
        id: &ItemId,
        rev: Rev,
        mode: ResolveMode,
    ) -> Result<ResolveOutcome, BrokerError> {
        let method = self.confirm_owner("resolve vault item versions")?;
        let mut store = self.store()?;
        let outcome = store.resolve_item(id, rev, mode)?;
        let approver = Some(confirmation_method(method).to_owned());
        let mode_label = match mode {
            ResolveMode::One => "one",
            ResolveMode::Both => "both",
        };
        self.record(
            Event::ItemResolved,
            "owner",
            Some(id.clone()),
            None,
            Some(mode_label.to_owned()),
            approver.clone(),
        )?;
        for created_id in &outcome.created_ids {
            self.record(
                Event::ItemAdded,
                "owner",
                Some(created_id.clone()),
                None,
                Some("resolve_both".to_owned()),
                approver.clone(),
            )?;
        }
        Ok(outcome)
    }

    /// Restores a deleted item from one of its locally restorable heads as a fresh owner edit
    /// after broker-side presence confirmation.
    ///
    /// # Errors
    /// Returns presence, store, or audit failures.
    pub fn owner_item_restore(&self, id: &ItemId, rev: Rev) -> Result<Version, BrokerError> {
        let method = self.confirm_owner("restore deleted vault item")?;
        let mut store = self.store()?;
        let version = store.restore_item(id, rev)?;
        self.record(
            Event::ItemRestored,
            "owner",
            Some(id.clone()),
            None,
            None,
            Some(confirmation_method(method).to_owned()),
        )?;
        Ok(version)
    }

    /// Reveals one secret strictly to the owner, after presence, and audits it.
    ///
    /// # Errors
    /// Returns presence, store or audit failures.
    pub fn owner_reveal(&self, id: &ItemId) -> Result<Zeroizing<String>, BrokerError> {
        Ok(crate::provider::built_in_secret(
            self.owner_reveal_item(id)?,
        )?)
    }

    /// [`Self::owner_reveal`] before the value is resolved, for linked items.
    fn owner_reveal_item(&self, id: &ItemId) -> Result<Item, BrokerError> {
        let method = self.confirm_owner("reveal vault item")?;
        let store = self.store()?;
        let item = store.get(id)?;
        self.record(
            Event::LeaseUsed,
            "owner",
            Some(id.clone()),
            None,
            Some("reveal".to_owned()),
            Some(confirmation_method(method).to_owned()),
        )?;
        Ok(item.item)
    }

    /// Imports external vault records after broker-side presence confirmation.
    ///
    /// # Errors
    /// Returns presence, parse, store or audit failures.
    pub fn owner_import(
        &self,
        format: ImportFormat,
        data: &[u8],
        password: &str,
        keyfile: Option<&[u8]>,
    ) -> Result<ImportReport, BrokerError> {
        let method = self.confirm_owner("import vault records")?;
        let records = parse_import(format, data, password, keyfile)?;
        let mut store = self.store()?;
        let mut ids = Vec::with_capacity(records.len());
        let mut skipped_duplicates = 0;
        let mut seen: Vec<(String, Option<String>, Option<String>)> = store
            .list()?
            .into_iter()
            .map(|summary| {
                let id = summary.id;
                let item = store.get(&id)?.item;
                Ok((
                    item.title.clone(),
                    item.login_name().map(str::to_owned),
                    item.origin,
                ))
            })
            .collect::<Result<_, BrokerError>>()?;
        for record in records {
            let identity = (
                record.item.title.clone(),
                record.item.login_name().map(str::to_owned),
                record.item.origin.clone(),
            );
            if seen.contains(&identity) {
                skipped_duplicates += 1;
                continue;
            }
            store.add(&record.item)?;
            self.record(
                Event::ItemAdded,
                "owner",
                Some(record.id.clone()),
                None,
                Some("import".to_owned()),
                Some(confirmation_method(method).to_owned()),
            )?;
            seen.push(identity);
            ids.push(record.id);
        }
        Ok(ImportReport {
            imported: ids.len(),
            skipped_duplicates,
            ids,
            warnings: vec![ImportReport::delete_export_warning()],
        })
    }

    /// Applies a signed policy TOML after presence.
    ///
    /// # Errors
    /// Returns presence, policy or audit failures.
    pub fn owner_policy_apply(&self, toml_text: &str) -> Result<(), BrokerError> {
        let method = self.confirm_owner("apply vault policy")?;
        let mut store = self.store()?;
        let policy = crate::policy::apply_policy_toml(&mut store, &self.identity, toml_text)?;
        *self
            .policy
            .lock()
            .map_err(|_| BrokerError::Transport("policy mutex poisoned".to_owned()))? = policy;
        self.record(
            Event::PolicyApplied,
            "owner",
            None,
            None,
            None,
            Some(confirmation_method(method).to_owned()),
        )?;
        Ok(())
    }

    /// Applies a policy TOML synced from an active enrolled peer device.
    ///
    /// Takes no local presence prompt and is deliberately unreachable through
    /// [`dispatch_owner`]. Validates that `signer` is an active enrolled device, validates and
    /// locally re-signs `toml_text`, updates the live in-memory policy, and writes a signed
    /// [`Event::PolicyApplied`] audit entry.
    ///
    /// # Errors
    /// Returns [`BrokerError::Store`] (`SyncUnauthenticated`) when `signer` is not an active
    /// enrolled device, [`BrokerError::Policy`] for invalid TOML or envelope errors, and
    /// audit/lock failures.
    pub fn apply_synced_policy(
        &self,
        toml_text: &str,
        signer: DeviceId,
    ) -> Result<(), BrokerError> {
        let mut store = self.store()?;
        let active = store
            .get_device(signer)?
            .is_some_and(|device| device.revoked_at.is_none());
        if !active {
            return Err(BrokerError::Store(
                crate::store::StoreError::SyncUnauthenticated,
            ));
        }
        let policy = crate::policy::apply_policy_toml(&mut store, &self.identity, toml_text)?;
        *self
            .policy
            .lock()
            .map_err(|_| BrokerError::Transport("policy mutex poisoned".to_owned()))? = policy;
        self.record(
            Event::PolicyApplied,
            "sync",
            None,
            None,
            Some("synced_policy".to_owned()),
            Some(format!("synced_from:{signer}")),
        )?;
        Ok(())
    }

    /// Returns the stored policy text and any integrity event, read-only.
    ///
    /// # Errors
    /// Returns store failures.
    pub fn owner_policy_show(&self) -> Result<Value, BrokerError> {
        let store = self.store()?;
        let toml_text = store
            .get_meta("policy")?
            .map(|bytes| String::from_utf8(bytes).unwrap_or_default())
            .unwrap_or_default();
        Ok(json!({
            "toml": toml_text,
            "integrity": self.policy_integrity.map(|event| event.to_string()),
        }))
    }

    /// Evaluates a request against the policy this broker verified when it loaded (signature,
    /// version and rollback floor), the same policy every local lease decision uses.
    ///
    /// A host that decides on behalf of another machine (a remote sealed lease) calls this
    /// instead of re-parsing `owner_policy_show`, whose `toml` field is the stored signed
    /// envelope rather than policy text.
    ///
    /// # Errors
    /// Returns a poisoned-lock transport error.
    pub fn evaluate_policy(&self, request: &PolicyRequest) -> Result<PolicyDecision, BrokerError> {
        let policy = self.policy_snapshot()?;
        Ok(PolicyEngine::new(&policy).evaluate(request))
    }

    /// Revokes a target after broker-side presence confirmation.
    ///
    /// # Errors
    /// Returns presence, lease state or audit failures.
    pub fn owner_revoke(&self, target: RevokeTarget) -> Result<(), BrokerError> {
        let method = self.confirm_owner("revoke access")?;
        let mut store = self.store()?;
        let mut leases = self.lease_state(&store)?;
        match target {
            RevokeTarget::Lease(id) => revoke_lease(&mut leases, id)?,
            RevokeTarget::Principal(principal) => {
                revoke_principal(&mut leases, &principal)?;
                self.drop_grants(|_, scope, _| scope == principal)?;
            }
            RevokeTarget::Item(id) => {
                self.drop_grants(|_, _, item| *item == id)?;
                let uuid = Uuid::parse_str(&String::from(id))
                    .map_err(|_| BrokerError::BadRequest("invalid item id".into()))?;
                revoke_lease_item(&mut leases, uuid)?;
            }
            RevokeTarget::All => {
                revoke_all(&mut leases)?;
                self.drop_grants(|_, _, _| true)?;
            }
        }
        let epoch = leases.state_epoch();
        crate::lease::sync_epoch_anchor(&mut store, epoch)?;
        self.record(
            Event::Revoked,
            "owner",
            None,
            None,
            None,
            Some(confirmation_method(method).to_owned()),
        )?;
        Ok(())
    }

    /// Returns the last `count` audit lines, without secrets.
    ///
    /// # Errors
    /// Returns the first chain integrity failure, so a tampered log is never
    /// presented as if it were a verified history, plus filesystem errors.
    pub fn owner_audit_tail(&self, count: usize) -> Result<Vec<String>, BrokerError> {
        self.audit()?.verify()?;
        let path = self.home().join("audit.jsonl");
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(BrokerError::Transport(error.to_string())),
        };
        Ok(text
            .lines()
            .rev()
            .take(count)
            .map(str::to_owned)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect())
    }

    /// Verifies the signed audit chain.
    ///
    /// # Errors
    /// Returns the first integrity failure.
    pub fn owner_audit_verify(&self) -> Result<VerifySummary, BrokerError> {
        Ok(self.audit()?.verify()?)
    }

    /// Aggregates audit events after verifying the signed chain.
    ///
    /// # Errors
    /// Returns an invalid-window error or the first integrity failure.
    pub fn owner_audit_stats(&self, since: Option<&str>) -> Result<AuditStats, BrokerError> {
        let seconds = parse_stats_window(since.unwrap_or("24h"))
            .map_err(|error| BrokerError::BadRequest(error.to_string()))?;
        Ok(self.audit()?.stats(seconds)?)
    }

    /// Mints an in-process session capability bound to `principal`.
    ///
    /// # Errors
    /// Returns persistence failures.
    pub fn owner_mint_session_capability(&self, principal: &str) -> Result<String, BrokerError> {
        if principal.trim().is_empty() {
            return Err(BrokerError::BadRequest("principal is required".into()));
        }
        let mut bytes = [0_u8; 32];
        getrandom::fill(&mut bytes).map_err(|error| BrokerError::Transport(error.to_string()))?;
        let capability = BASE64.encode(bytes);
        let digest = hex::encode(Sha256::digest(capability.as_bytes()));
        let mut capabilities = self.capabilities_for_repair()?;
        capabilities.entries.insert(digest, principal.to_owned());
        self.save_capabilities(&capabilities)?;
        Ok(capability)
    }

    /// Revokes a session capability previously minted for `principal`.
    ///
    /// # Errors
    /// Returns persistence failures.
    pub fn owner_revoke_session_capability(&self, principal: &str) -> Result<(), BrokerError> {
        let mut capabilities = self.capabilities_for_repair()?;
        capabilities.entries.retain(|_, value| value != principal);
        self.save_capabilities(&capabilities)?;
        self.drop_grants(|_, scope, _| scope == principal)?;
        self.record(Event::Revoked, "owner", None, None, None, None)?;
        Ok(())
    }

    /// Device id of the broker identity, for owner clients.
    #[must_use]
    pub fn owner_device_id(&self) -> DeviceId {
        self.device_id()
    }

    /// Issues a lease from an already-validated [`Purpose`] and records exactly one event.
    ///
    /// This is the only path that can carry a pinned `Exec` (program, digest, argv,
    /// env name) from outside the crate; the agent surface rebuilds a purpose from
    /// its own wire shape and must wait for approval, so an agent cannot mint one.
    ///
    /// Policy is re-evaluated here on the signed policy in force, so a caller holding
    /// a stale decision cannot issue. `Deny` and `Ask` are both refusals: this method
    /// never prompts and never blocks, because the caller owns the prompt and needs
    /// the audit trail to match its own decision. On success the caller-supplied
    /// `ttl` and `max_uses` are used, so a remote surface can express its own window.
    ///
    /// # Errors
    /// Returns [`BrokerError::Denied`] for a policy `Deny` or `Ask`,
    /// [`BrokerError::BadRequest`] for an empty principal or an invalid window, plus
    /// store, lease and audit failures. Every refusal that policy caused is audited
    /// as [`Event::LeaseDenied`] with the principal, item, purpose kind and reason.
    pub fn issue_audited_lease(
        &self,
        principal: &str,
        item_id: &ItemId,
        purpose: Purpose,
        ttl: Duration,
        max_uses: u32,
        approver: Option<&str>,
    ) -> Result<LeaseGrant, BrokerError> {
        if principal.trim().is_empty() {
            return Err(BrokerError::BadRequest(
                "principal must not be empty".to_owned(),
            ));
        }
        let decision = self.evaluate(principal, item_id, &purpose)?;
        let denial = match decision {
            PolicyDecision::Deny { reason } => Some(reason),
            PolicyDecision::Ask { .. } => Some("policy_ask_requires_owner_prompt".to_owned()),
            PolicyDecision::Allow { .. } => None,
        };
        if let Some(reason) = denial {
            self.record_denied_with_purpose(
                Event::LeaseDenied,
                principal,
                item_id,
                &purpose,
                &reason,
            )?;
            return Err(BrokerError::Denied);
        }
        let context = LeaseContext {
            item_id: item_id.clone(),
            principal: principal.to_owned(),
            purpose,
            max_uses,
            ttl,
        };
        self.issue_lease(&context, ttl, max_uses, approver)
    }

    /// Issues a lease after owner presence, using the policy window on `Allow`
    /// or the policy's default ask window when the owner is explicitly present.
    ///
    /// Unlike [`Self::issue_audited_lease`], this is an owner-authorized path: it
    /// confirms presence itself, records the presence method as approver, and may
    /// proceed through `Ask` because the owner is at the keyboard. `Deny` still
    /// fails closed. Interpreters require an explicit acknowledgement.
    ///
    /// # Errors
    /// Returns presence failures, [`BrokerError::InterpreterRefused`] when an
    /// interpreter exec is not acknowledged, [`BrokerError::Denied`] on policy
    /// deny, and store/lease/audit failures.
    pub fn owner_issue_lease(
        &self,
        item_id: &ItemId,
        principal: &str,
        purpose: &Purpose,
        interpreter_acknowledged: bool,
    ) -> Result<LeaseGrant, BrokerError> {
        self.owner_issue_lease_bounded(item_id, principal, purpose, interpreter_acknowledged, None)
    }

    /// [`Self::owner_issue_lease`] for a remote owner client that names a window.
    ///
    /// The requested `ttl` and `max_uses` only narrow what the policy grants, so a
    /// caller can never widen a lease beyond its rule. Interpreter execs are refused
    /// here because the socket has no acknowledgement channel.
    ///
    /// # Errors
    /// As [`Self::owner_issue_lease`].
    pub fn owner_issue_lease_within(
        &self,
        item_id: &ItemId,
        principal: &str,
        purpose: &Purpose,
        ttl: Duration,
        max_uses: u32,
    ) -> Result<LeaseGrant, BrokerError> {
        self.owner_issue_lease_bounded(item_id, principal, purpose, false, Some((ttl, max_uses)))
    }

    fn owner_issue_lease_bounded(
        &self,
        item_id: &ItemId,
        principal: &str,
        purpose: &Purpose,
        interpreter_acknowledged: bool,
        requested: Option<(Duration, u32)>,
    ) -> Result<LeaseGrant, BrokerError> {
        if principal.trim().is_empty() {
            return Err(BrokerError::BadRequest(
                "principal must not be empty".to_owned(),
            ));
        }
        let method = self.confirm_owner("issue lease")?;
        if let Purpose::Exec { program_path, .. } = purpose {
            if crate::lease::is_interpreter(program_path) && !interpreter_acknowledged {
                return Err(BrokerError::InterpreterRefused);
            }
        }
        let decision = self.evaluate(principal, item_id, purpose)?;
        let (ttl, max_uses) = match decision {
            PolicyDecision::Deny { reason } => {
                self.record_denied_with_purpose(
                    Event::LeaseDenied,
                    principal,
                    item_id,
                    purpose,
                    &reason,
                )?;
                return Err(BrokerError::Denied);
            }
            PolicyDecision::Allow { ttl, max_uses } | PolicyDecision::Ask { ttl, max_uses, .. } => {
                (ttl, max_uses)
            }
        };
        let (ttl, max_uses) = match requested {
            Some((want_ttl, want_uses)) => (ttl.min(want_ttl), max_uses.min(want_uses)),
            None => (ttl, max_uses),
        };
        let context = LeaseContext {
            item_id: item_id.clone(),
            principal: principal.to_owned(),
            purpose: purpose.clone(),
            max_uses,
            ttl,
        };
        self.issue_lease(&context, ttl, max_uses, Some(confirmation_method(method)))
    }

    pub(super) fn confirm_owner(&self, reason: &str) -> Result<PresenceMethod, BrokerError> {
        match self.presence.confirm(reason, self.config.presence_timeout) {
            Ok(method) => Ok(method),
            Err(error) => {
                let event = if matches!(error, PresenceError::Denied | PresenceError::Timeout) {
                    Event::Rejected
                } else {
                    Event::LeaseDenied
                };
                self.record_denied(
                    event,
                    "owner",
                    None,
                    None,
                    super::broker::presence_denial_reason(&error),
                )?;
                Err(BrokerError::Presence(error))
            }
        }
    }
}

fn describe_approval(info: &ApprovalInfo) -> String {
    match &info.kind {
        ApprovalKind::RegisterAgent { name } => format!("register agent {name}"),
        ApprovalKind::Lease {
            item_id, reason, ..
        } => format!("lease for {item_id}: {reason}"),
        ApprovalKind::Need(need) => format!("register \"{}\"", need.title),
        ApprovalKind::ListItems => "list vault items".to_owned(),
    }
}

fn build_item(id: ItemId, input: &ItemInput) -> Item {
    let mut fields = BTreeMap::new();
    if let Some(username) = &input.username {
        fields.insert("username".to_owned(), SecretString::new(username.clone()));
    }
    Item {
        id,
        kind: input.kind,
        title: input.title.clone(),
        username: None,
        secret: SecretString::new(input.secret.clone()),
        origin: input.origin.clone(),
        fields,
        tags: input.tags.clone(),
        totp: None,
    }
}

/// Dispatches owner operations over the standalone owner socket.
///
/// # Errors
/// Returns broker errors with stable wire codes.
pub async fn dispatch_owner(
    broker: &Arc<Broker>,
    request: &Envelope,
) -> Result<Value, BrokerError> {
    let params = &request.params;
    match request.method.as_str() {
        "approvals.list" => Ok(serde_json::to_value(broker.owner_approvals_list()?)?),
        "items.list" | "owner_items_list" => Ok(serde_json::to_value(broker.owner_items_list()?)?),
        "decide" | "approvals.decide" => {
            let id = parse_uuid(params, "approval_id")?;
            let approve = params
                .get("approve")
                .and_then(Value::as_bool)
                .ok_or_else(|| BrokerError::BadRequest("approve is required".into()))?;
            let ttl_override = params.get("ttl_override").and_then(Value::as_i64);
            let interpreter = params
                .get("interpreter_approved")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            match params.get("grant") {
                Some(limits) if approve => {
                    let limits = serde_json::from_value(limits.clone())?;
                    broker
                        .owner_approve_for_task(id, limits, interpreter)
                        .await?;
                }
                _ => {
                    broker
                        .owner_decide(id, approve, ttl_override, interpreter)
                        .await?;
                }
            }
            Ok(json!({ "ok": true }))
        }
        "item.add" => {
            let (input, settings) = parse_new_item(params)?;
            Ok(json!({ "id": broker.owner_item_add_with(&input, settings)? }))
        }
        "need.fulfill" => {
            let approval_id = parse_uuid(params, "approval_id")?;
            let provided = parse_provided(params)?;
            Ok(json!({ "id": broker.owner_need_fulfill(approval_id, provided)? }))
        }
        "approver.list" => Ok(serde_json::to_value(broker.owner_approvers_list()?)?),
        "approver.add" => {
            let new: NewApprover = serde_json::from_value(params.clone())?;
            broker.owner_approver_add(&new.id, &new.label, new.ed25519_pub)?;
            Ok(json!({ "ok": true }))
        }
        "approver.remove" => {
            let id = params
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| BrokerError::BadRequest("id is required".into()))?;
            Ok(json!({ "removed": broker.owner_approver_remove(id)? }))
        }
        "item.patch" => {
            let id = parse_item_id_value(params)?;
            let patch = params
                .get("patch")
                .ok_or_else(|| BrokerError::BadRequest("patch is required".into()))?;
            broker.owner_item_patch(&id, serde_json::from_value(patch.clone())?)?;
            Ok(json!({ "ok": true }))
        }
        "item.settings" => broker.owner_item_settings(&parse_item_id_value(params)?),
        "grant.list" => Ok(serde_json::to_value(broker.owner_grants_list()?)?),
        "grant.revoke" => {
            let id = parse_uuid(params, "grant_id")?;
            Ok(json!({ "revoked": broker.drop_grants(|grant, _, _| *grant == id)? }))
        }
        "grant.create" => {
            let item = super::broker::parse_item_id(
                params
                    .get("item")
                    .ok_or_else(|| BrokerError::BadRequest("item is required".into()))?,
            )?;
            let principal = params
                .get("principal")
                .and_then(Value::as_str)
                .ok_or_else(|| BrokerError::BadRequest("principal is required".into()))?;
            let purpose = super::use_layer::grant_purpose(broker, &item, params)?;
            let limits = params
                .get("limits")
                .ok_or_else(|| BrokerError::BadRequest("limits is required".into()))?;
            let id = broker.owner_grant_create(
                principal,
                &item,
                purpose,
                serde_json::from_value(limits.clone())?,
            )?;
            Ok(json!({ "id": id }))
        }
        "provider.list" => broker.owner_provider_list(),
        "provider.connect" => {
            let path = params.get("path").and_then(Value::as_str);
            broker
                .owner_provider_connect(parse_provider(params)?, path.map(std::path::Path::new))?;
            Ok(json!({ "ok": true }))
        }
        "provider.disconnect" => {
            broker.owner_provider_disconnect(parse_provider(params)?)?;
            Ok(json!({ "ok": true }))
        }
        "provider.unlock" => {
            let password = params
                .get("password")
                .and_then(Value::as_str)
                .ok_or_else(|| BrokerError::BadRequest("password is required".into()))?;
            broker
                .owner_provider_unlock(Zeroizing::new(password.to_owned()))
                .await?;
            Ok(json!({ "ok": true }))
        }
        "provider.lock" => {
            broker.owner_provider_lock()?;
            Ok(json!({ "ok": true }))
        }
        "item.update" => {
            let input = parse_item(params)?;
            broker.owner_item_update(&input)?;
            Ok(json!({ "ok": true }))
        }
        "item.delete" => {
            let id = parse_item_id_value(params)?;
            broker.owner_item_delete(&id)?;
            Ok(json!({ "ok": true }))
        }
        "item.versions" => {
            let id = parse_item_id_value(params)?;
            Ok(serde_json::to_value(broker.owner_item_versions(&id)?)?)
        }
        "item.resolve" => {
            let id = parse_item_id_value(params)?;
            let rev = parse_rev_value(params)?;
            let mode = match params.get("mode").and_then(Value::as_str) {
                Some("one") => ResolveMode::One,
                Some("both") => ResolveMode::Both,
                _ => {
                    return Err(BrokerError::BadRequest(
                        "mode must be 'one' or 'both'".into(),
                    ))
                }
            };
            Ok(serde_json::to_value(
                broker.owner_item_resolve(&id, rev, mode)?,
            )?)
        }
        "item.restore" => {
            let id = parse_item_id_value(params)?;
            let rev = parse_rev_value(params)?;
            let version = broker.owner_item_restore(&id, rev)?;
            Ok(json!({ "ok": true, "version": version.value() }))
        }
        "reveal" => {
            let id = parse_item_id_value(params)?;
            let secret = broker
                .resolve_secret(broker.owner_reveal_item(&id)?)
                .await?;
            Ok(json!({ "secret": secret.as_str() }))
        }
        "lease.redeem_browser_fill" => {
            let parsed = (|| {
                let lease_id = parse_uuid(params, "lease_id")?;
                let item_id = match params.get("item_id") {
                    Some(value) => super::broker::parse_item_id(value)?,
                    None => return Err(BrokerError::BadRequest("item_id is required".into())),
                };
                let origin = params
                    .get("origin")
                    .and_then(Value::as_str)
                    .ok_or_else(|| BrokerError::BadRequest("origin is required".into()))?;
                Ok::<_, BrokerError>((lease_id, item_id, origin))
            })();
            let (lease_id, item_id, origin) = parsed.map_err(|_| {
                if let Err(error) = broker.record_denied(
                    Event::LeaseDenied,
                    "owner",
                    None,
                    None,
                    "redeem_invalid_request",
                ) {
                    eprintln!("could not audit browser lease refusal: {error}");
                }
                BrokerError::Denied
            })?;
            let item = broker.redeem_browser_fill_item(lease_id, &item_id, origin)?;
            let secret = broker.resolve_secret(item).await?;
            Ok(json!({ "secret": secret.as_str() }))
        }
        "import" => {
            let format = params
                .get("format")
                .and_then(Value::as_str)
                .ok_or_else(|| BrokerError::BadRequest("format is required".into()))?;
            let format = ImportFormat::parse(format)
                .map_err(|error| BrokerError::BadRequest(error.to_string()))?;
            let encoded = params
                .get("data")
                .and_then(Value::as_str)
                .ok_or_else(|| BrokerError::BadRequest("data is required".into()))?;
            let data = BASE64
                .decode(encoded)
                .map_err(|error| BrokerError::BadRequest(error.to_string()))?;
            let password = params
                .get("password")
                .and_then(Value::as_str)
                .ok_or_else(|| BrokerError::BadRequest("password is required".into()))?;
            let keyfile = params
                .get("keyfile_b64")
                .map(|value| {
                    value
                        .as_str()
                        .ok_or_else(|| {
                            BrokerError::BadRequest("keyfile_b64 must be a string".into())
                        })
                        .and_then(|encoded| {
                            BASE64
                                .decode(encoded)
                                .map_err(|error| BrokerError::BadRequest(error.to_string()))
                        })
                })
                .transpose()?;
            let report = broker.owner_import(format, &data, password, keyfile.as_deref())?;
            Ok(json!({
                "imported": report.imported,
                "skipped_duplicates": report.skipped_duplicates,
                "ids": report.ids,
                "warnings": report.warnings,
            }))
        }
        "policy.apply" => {
            let text = params
                .get("toml")
                .and_then(Value::as_str)
                .ok_or_else(|| BrokerError::BadRequest("toml is required".into()))?;
            broker.owner_policy_apply(text)?;
            Ok(json!({ "ok": true }))
        }
        "policy.show" => broker.owner_policy_show(),
        "lease.issue" => {
            let item_id = super::broker::parse_item_id(
                params
                    .get("item")
                    .ok_or_else(|| BrokerError::BadRequest("item is required".into()))?,
            )?;
            let principal = params
                .get("principal")
                .and_then(Value::as_str)
                .ok_or_else(|| BrokerError::BadRequest("principal is required".into()))?
                .to_owned();
            let purpose = params
                .get("purpose")
                .ok_or_else(|| BrokerError::BadRequest("purpose is required".into()))?;
            let (_, purpose, _) = super::broker::parse_purpose(purpose)?;
            let ttl = params
                .get("ttl_seconds")
                .and_then(Value::as_u64)
                .ok_or_else(|| BrokerError::BadRequest("ttl_seconds is required".into()))?;
            let max_uses = params
                .get("max_uses")
                .and_then(Value::as_u64)
                .and_then(|uses| u32::try_from(uses).ok())
                .ok_or_else(|| BrokerError::BadRequest("max_uses is required".into()))?;
            // The socket never trusts a caller-supplied approver: the owner path
            // collects the method from its own presence check, so the audit row
            // cannot be forged. Owner presence is what answers an `Ask` rule; a
            // `Deny` still fails closed. The caller's window can only narrow the
            // policy's.
            let grant = broker.owner_issue_lease_within(
                &item_id,
                &principal,
                &purpose,
                Duration::from_secs(ttl),
                max_uses,
            )?;
            Ok(serde_json::to_value(grant)?)
        }
        "revoke" => {
            let target = parse_revoke_target(params)?;
            broker.owner_revoke(target)?;
            Ok(json!({ "ok": true }))
        }
        "audit.tail" => {
            let count = params
                .get("n")
                .and_then(Value::as_u64)
                .unwrap_or(50)
                .min(1000) as usize;
            Ok(serde_json::to_value(broker.owner_audit_tail(count)?)?)
        }
        "audit.verify" => {
            let summary = broker.owner_audit_verify()?;
            Ok(json!({ "entries": summary.entries, "files": summary.files }))
        }
        "audit.stats" => {
            let since = match params.get("since") {
                None | Some(Value::Null) => None,
                Some(Value::String(text)) => Some(text.clone()),
                Some(Value::Number(number)) => Some(number.to_string()),
                Some(_) => return Err(BrokerError::BadRequest("invalid since window".into())),
            };
            let stats = broker.owner_audit_stats(since.as_deref())?;
            Ok(serde_json::to_value(stats)?)
        }
        _ => Err(BrokerError::MethodNotAvailable),
    }
}

fn parse_uuid(params: &Value, field: &str) -> Result<Uuid, BrokerError> {
    let text = params
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| BrokerError::BadRequest(format!("{field} is required")))?;
    Uuid::parse_str(text).map_err(|_| BrokerError::BadRequest(format!("invalid {field}")))
}

fn parse_item_id_value(params: &Value) -> Result<ItemId, BrokerError> {
    let text = params
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| BrokerError::BadRequest("id is required".into()))?;
    ItemId::try_from(text.to_owned()).map_err(|_| BrokerError::BadRequest("invalid item id".into()))
}

fn parse_provider(params: &Value) -> Result<crate::provider::ProviderKind, BrokerError> {
    params
        .get("provider")
        .and_then(Value::as_str)
        .and_then(crate::provider::ProviderKind::parse)
        .ok_or_else(|| BrokerError::BadRequest("unknown provider".into()))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct NewApprover {
    id: String,
    label: String,
    #[serde(with = "crate::store::b64_32")]
    ed25519_pub: [u8; 32],
}

/// Reads the item that answers a needed secret: a new one or the id of an existing one.
pub(super) fn parse_provided(params: &Value) -> Result<ProvidedItem, BrokerError> {
    match (params.get("item_id"), params.get("item")) {
        (Some(id), None) => Ok(ProvidedItem::Existing(super::broker::parse_item_id(id)?)),
        (None, Some(item)) => Ok(ProvidedItem::New(Box::new(parse_new_item(item)?))),
        _ => Err(BrokerError::BadRequest(
            "exactly one of item_id and item is required".into(),
        )),
    }
}

fn parse_new_item(
    params: &Value,
) -> Result<(ItemInput, super::provider_admin::ItemPatch), BrokerError> {
    let settings = match params.get("settings") {
        Some(settings) => serde_json::from_value(json!({ "settings": settings }))?,
        None => super::provider_admin::ItemPatch::default(),
    };
    Ok((parse_item(params)?, settings))
}

fn parse_rev_value(params: &Value) -> Result<Rev, BrokerError> {
    let text = params
        .get("rev")
        .and_then(Value::as_str)
        .ok_or_else(|| BrokerError::BadRequest("rev is required".into()))?;
    text.parse::<Rev>()
        .map_err(|_| BrokerError::BadRequest("invalid rev".into()))
}

fn parse_item(params: &Value) -> Result<ItemInput, BrokerError> {
    let kind = params
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| BrokerError::BadRequest("kind is required".into()))?;
    let kind = match kind {
        "login" => ItemKind::Login,
        "api_key" => ItemKind::ApiKey,
        "note" => ItemKind::Note,
        "ssh_key" => ItemKind::SshKey,
        _ => return Err(BrokerError::BadRequest("invalid item kind".into())),
    };
    let id = match params.get("id").and_then(Value::as_str) {
        Some(text) => Some(
            ItemId::try_from(text.to_owned())
                .map_err(|_| BrokerError::BadRequest("invalid item id".into()))?,
        ),
        None => None,
    };
    Ok(ItemInput {
        id,
        kind,
        title: params
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("untitled")
            .to_owned(),
        username: params
            .get("username")
            .and_then(Value::as_str)
            .map(str::to_owned),
        secret: params
            .get("secret")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        origin: params
            .get("origin")
            .and_then(Value::as_str)
            .map(str::to_owned),
        tags: params
            .get("tags")
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
    })
}

fn parse_revoke_target(params: &Value) -> Result<RevokeTarget, BrokerError> {
    let kind = params
        .get("target")
        .and_then(Value::as_str)
        .ok_or_else(|| BrokerError::BadRequest("target is required".into()))?;
    match kind {
        "all" => Ok(RevokeTarget::All),
        "lease" => Ok(RevokeTarget::Lease(parse_uuid(params, "lease_id")?)),
        "principal" => Ok(RevokeTarget::Principal(
            params
                .get("principal")
                .and_then(Value::as_str)
                .ok_or_else(|| BrokerError::BadRequest("principal is required".into()))?
                .to_owned(),
        )),
        "item" => Ok(RevokeTarget::Item(parse_item_id_value(params)?)),
        _ => Err(BrokerError::BadRequest("invalid revoke target".into())),
    }
}

fn unauthorized_reply(id: &str) -> Reply {
    Reply {
        id: id.to_owned(),
        result: None,
        error: Some(ErrorBody {
            code: super::error_code(&BrokerError::Unauthorized).to_owned(),
            message: "transport token is missing or invalid".to_owned(),
            timeout: None,
        }),
    }
}

/// Serves one accepted Unix stream on the owner surface.
#[cfg(unix)]
pub async fn serve_unix(
    broker: Arc<Broker>,
    stream: tokio::net::UnixStream,
) -> Result<(), BrokerError> {
    let shutdown = broker.shutdown_signal();
    serve_until_shutdown(broker, stream, shutdown).await
}

/// Serves an owner Unix stream until shutdown or disconnect.
#[cfg(unix)]
pub async fn serve_until_shutdown(
    broker: Arc<Broker>,
    stream: tokio::net::UnixStream,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<(), BrokerError> {
    super::transport::verify_unix_peer(&stream, super::transport::current_uid())
        .map_err(|error| BrokerError::Transport(error.to_string()))?;
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    loop {
        if *shutdown.borrow() {
            return Ok(());
        }
        let line = tokio::select! {
            _ = shutdown.changed() => return Ok(()),
            frame = super::transport::read_frame(&mut reader, super::transport::MAX_FRAME_BYTES) => {
                match frame {
                    Ok(line) => line,
                    Err(error) if error.kind() == std::io::ErrorKind::TimedOut => continue,
                    Err(error) => return Err(BrokerError::Transport(error.to_string())),
                }
            }
        };
        let request: Envelope = match serde_json::from_str(&line) {
            Ok(request) => request,
            Err(error) => {
                let reply = Reply {
                    id: String::new(),
                    result: None,
                    error: Some(ErrorBody {
                        code: "BAD_REQUEST".into(),
                        message: error.to_string(),
                        timeout: None,
                    }),
                };
                write_reply(&mut writer, reply).await?;
                continue;
            }
        };
        let guard = broker.enter_request();
        let result = dispatch_owner(&broker, &request).await;
        drop(guard);
        let reply = match result {
            Ok(result) => Reply {
                id: request.id,
                result: Some(result),
                error: None,
            },
            Err(error) => Reply {
                id: request.id,
                result: None,
                error: Some(ErrorBody {
                    code: super::error_code(&error).to_owned(),
                    message: error.to_string(),
                    timeout: matches!(error, BrokerError::Rejected { timeout: true })
                        .then_some(true),
                }),
            },
        };
        write_reply(&mut writer, reply).await?;
    }
}

/// Serves one accepted TCP stream on any host.
///
/// # Errors
/// Returns transport or dispatch errors.
pub async fn serve_tcp(
    broker: Arc<Broker>,
    stream: tokio::net::TcpStream,
    expected_token: String,
) -> Result<(), BrokerError> {
    let shutdown = broker.shutdown_signal();
    serve_tcp_until_shutdown(broker, stream, expected_token, shutdown).await
}

/// Serves an owner TCP stream until shutdown or disconnect; the first request must be `hello` with the token.
///
/// # Errors
/// Returns transport or dispatch errors.
pub async fn serve_tcp_until_shutdown(
    broker: Arc<Broker>,
    stream: tokio::net::TcpStream,
    expected_token: String,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<(), BrokerError> {
    if expected_token.is_empty() {
        return Err(BrokerError::BadRequest("empty transport token".to_owned()));
    }
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let mut authenticated = false;
    loop {
        if *shutdown.borrow() {
            return Ok(());
        }
        let line = tokio::select! {
            _ = shutdown.changed() => return Ok(()),
            frame = super::transport::read_tcp_frame(&mut reader, super::transport::MAX_FRAME_BYTES) => {
                match frame {
                    Ok(line) => line,
                    Err(error) if error.kind() == std::io::ErrorKind::TimedOut => continue,
                    Err(error) => return Err(BrokerError::Transport(error.to_string())),
                }
            }
        };
        let request: Envelope = match serde_json::from_str(&line) {
            Ok(request) => request,
            Err(error) => {
                write_reply(
                    &mut writer,
                    Reply {
                        id: String::new(),
                        result: None,
                        error: Some(ErrorBody {
                            code: "BAD_REQUEST".into(),
                            message: error.to_string(),
                            timeout: None,
                        }),
                    },
                )
                .await?;
                continue;
            }
        };
        if !authenticated {
            let matched = request.method == "hello"
                && request.params["transport_token"]
                    .as_str()
                    .is_some_and(|presented| {
                        bool::from(presented.as_bytes().ct_eq(expected_token.as_bytes()))
                    });
            if !matched {
                write_reply(&mut writer, unauthorized_reply(&request.id)).await?;
                continue;
            }
            authenticated = true;
            write_reply(
                &mut writer,
                Reply {
                    id: request.id,
                    result: Some(json!({ "version": "v1" })),
                    error: None,
                },
            )
            .await?;
            continue;
        }
        let guard = broker.enter_request();
        let result = dispatch_owner(&broker, &request).await;
        drop(guard);
        let reply = match result {
            Ok(result) => Reply {
                id: request.id,
                result: Some(result),
                error: None,
            },
            Err(error) => Reply {
                id: request.id,
                result: None,
                error: Some(ErrorBody {
                    code: super::error_code(&error).to_owned(),
                    message: error.to_string(),
                    timeout: matches!(error, BrokerError::Rejected { timeout: true })
                        .then_some(true),
                }),
            },
        };
        write_reply(&mut writer, reply).await?;
    }
}

async fn write_reply<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    reply: Reply,
) -> Result<(), BrokerError> {
    let mut bytes = serde_json::to_vec(&reply)?;
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}
