//! Gives a pane that waits for a tab one in the shared layout of its worktree, whether or not any
//! window shows that worktree. A desktop does the same for the worktree on its screen; the tab id
//! is derived from the session, so both write the same tab.

use super::records::{is_background, TAB_GRACE_MS};
use super::recovery::for_each_leaf;
use super::store::{PaneRecord, PaneState, PaneTab};
use crate::daemon::session_service::{validate_layout_tabs, DaemonSessionService, LayoutPutError};
use crate::remote::machine_protocol::{SharedPane, SharedProviderSession, SharedTab};
use ferryx_foundation::worktree_naming::slug_from_worktree_path;
use std::path::{Path, PathBuf};
use std::sync::Weak;
use std::time::Duration;

/// Every retry follows a write by someone else, so a few are enough.
const MAX_PLACEMENT_ATTEMPTS: usize = 8;

/// The spelling of a worktree path the clients hash; mirrors `canonicalWirePath` of `layoutSync.ts`.
fn canonical_wire_path(path: &str) -> String {
    let bytes = path.as_bytes();
    let drive = bytes.len() > 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    if !drive && !path.starts_with(r"\\?\") {
        return path.trim_end_matches('/').to_owned();
    }
    let plain = match path.strip_prefix(r"\\?\UNC\") {
        Some(share) => format!(r"\\{share}"),
        None => path.strip_prefix(r"\\?\").unwrap_or(path).to_owned(),
    };
    plain
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_lowercase()
}

/// Mirrors `worktreePathDigest` of `layoutSync.ts`: two seeded FNV-1a passes over UTF-16 units.
fn worktree_path_digest(path: &str) -> String {
    let canonical = canonical_wire_path(path);
    let hash = |seed: u32| {
        canonical.encode_utf16().fold(seed, |hash, unit| {
            (hash ^ u32::from(unit)).wrapping_mul(0x0100_0193)
        })
    };
    format!("{:08x}{:08x}", hash(0x811c_9dc5), hash(0x9e37_79b9))
}

fn resolved(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn names(tabs: &[SharedTab], session_id: &str) -> bool {
    let mut found = false;
    for tree in tabs.iter().filter_map(|tab| tab.pane_tree.as_ref()) {
        for_each_leaf(&mut tree.clone(), &mut |leaf| {
            if let SharedPane::Leaf {
                backend_session_id, ..
            } = leaf
            {
                found |= backend_session_id == session_id;
            }
        });
    }
    found
}

fn owner_tab(record: &PaneRecord) -> SharedTab {
    let mut leaf = SharedPane::leaf(
        format!("pane:owner-{}", record.session_id),
        record.session_id.clone(),
    );
    if let SharedPane::Leaf {
        agent_type,
        provider_session,
        ..
    } = &mut leaf
    {
        agent_type.clone_from(&record.agent_type);
        *provider_session = record
            .provider_session
            .as_ref()
            .map(|session| SharedProviderSession {
                key: session.key,
                id: session.id.clone(),
            });
    }
    SharedTab {
        id: format!("tab:owner-{}", record.session_id),
        kind: "terminal".into(),
        label: "Terminal".into(),
        pinned: false,
        pane_tree: Some(leaf),
        content: None,
    }
}

impl DaemonSessionService {
    /// Places a new pane that no layout names: at once when no desktop opened it, else after the
    /// time its desktop has to place it beside the panes it knows.
    pub(crate) async fn place_when_due(service: Weak<Self>, session_id: String) {
        let unclaimed = match service.upgrade() {
            Some(service) if service.pane_records.awaits_tab(&session_id) => service
                .pane_records
                .get(&session_id)
                .is_some_and(|record| record.unclaimed),
            _ => return,
        };
        // The wait must not keep a daemon that stops alive.
        if !unclaimed {
            tokio::time::sleep(Duration::from_millis(TAB_GRACE_MS)).await;
        }
        if let Some(service) = service.upgrade() {
            service.place_awaited_pane(&session_id).await;
        }
    }

    /// The pane keeps waiting when it cannot be placed: a desktop that opens its worktree still
    /// gives it a tab.
    pub async fn place_awaited_pane(&self, session_id: &str) {
        let awaited = || {
            self.pane_records.get(session_id).filter(|record| {
                record.tab == Some(PaneTab::Awaited)
                    && record.state == PaneState::Running
                    && !is_background(record)
            })
        };
        let Some(record) = awaited() else {
            return;
        };
        let Some(key) = self.placement_key(&record).await else {
            tracing::debug!(
                session_id,
                "No known worktree holds this pane; it keeps waiting"
            );
            return;
        };
        let mut layout = self.layout_for(&record.workspace_id, Some(&key));
        for _ in 0..MAX_PLACEMENT_ATTEMPTS {
            // A window may have placed or closed it meanwhile.
            let Some(record) = awaited() else {
                return;
            };
            if names(&layout.tabs, session_id) {
                return;
            }
            let mut tabs = layout.tabs;
            tabs.push(owner_tab(&record));
            if !validate_layout_tabs(&tabs) {
                tracing::warn!(session_id, "The shared layout has no room for another tab");
                return;
            }
            match self
                .put_layout_for(&record.workspace_id, Some(&key), layout.revision, tabs)
                .await
            {
                Err(LayoutPutError::Conflict(current)) => layout = current,
                Ok(_) | Err(LayoutPutError::Unavailable) => return,
            }
        }
        tracing::warn!(
            session_id,
            "The shared layout kept changing; the pane keeps waiting"
        );
    }

    /// The document of the deepest worktree that holds the pane, named as the clients name it.
    async fn placement_key(&self, record: &PaneRecord) -> Option<String> {
        if let Some(worktree) = &record.worktree {
            return Some(format!("wt:{}", worktree.slug));
        }
        let workspaces = self.workspace_service.clone();
        let workspace_id = record.workspace_id.clone();
        let cwd = PathBuf::from(&record.cwd);
        ferryx_foundation::task::spawn_blocking(move || {
            let root = workspaces
                .catalog()
                .ok()?
                .workspaces
                .get(&workspace_id)?
                .repo_root
                .clone();
            let here = resolved(&root.join(cwd));
            let main = resolved(&root);
            // A folder that is no repository has only its main checkout.
            let listed = workspaces
                .worktree_manager(&workspace_id, false)
                .ok()
                .and_then(|manager| manager.list_worktrees().ok())
                .unwrap_or_default();
            let deepest = listed
                .into_iter()
                .map(|worktree| (resolved(&worktree.path), worktree.path))
                .filter(|(path, _)| here.starts_with(path))
                .max_by_key(|(path, _)| path.components().count());
            match deepest {
                Some((path, named)) if path != main => {
                    let named = named.to_string_lossy();
                    Some(match slug_from_worktree_path(&named) {
                        Some(slug) => format!("wt:{slug}"),
                        None => format!("ext:{}", worktree_path_digest(&named)),
                    })
                }
                _ => here.starts_with(&main).then(|| "main".to_owned()),
            }
        })
        .await
        .ok()
        .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::worktree_path_digest;

    /// The values `worktreePathDigest` of `layoutSync.ts` gives.
    #[test]
    fn an_external_worktree_has_the_key_the_clients_use() {
        for (path, digest) in [
            ("/repo/side/", "268c576ca5482ab0"),
            ("/repo/\u{ac00}", "d46c87959b02b7b1"),
            (r"\\?\C:\Repo\Side", "b2114a05b67cbde9"),
        ] {
            assert_eq!(worktree_path_digest(path), digest, "{path}");
        }
    }
}
