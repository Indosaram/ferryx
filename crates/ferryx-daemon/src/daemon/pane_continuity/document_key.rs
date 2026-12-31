//! Which stored document a worktree key names. A client of another version can name a managed worktree
//! by another key than `worktree_layout_key` gives it: installed desktops use the digest of its path
//! where they know no identity, and earlier daemons the slug of any folder. Both reach the one
//! document of that worktree here, and what was stored under such a key moves into it.

use super::placement::{join_documents, project_root, resolved};
use crate::daemon::plain_ssh_targets::plain_layout_key;
use crate::daemon::session_service::{
    bump_layout_generation, is_layout_of, layout_key, DaemonSessionService, LayoutKey,
};
use crate::daemon::workspace_service::DaemonWorkspaceService;
use crate::ssh::runtime::RemotePlatform;
use crate::ssh::worktree::{remote_worktree_path, remote_ws_segment};
use ferryx_foundation::worktree_naming::{
    slug_from_worktree_path, worktree_digest_key, worktree_layout_key,
};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

/// What the worktrees of a project say about a key.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Named {
    /// The key of a worktree, or nothing better is known.
    Itself,
    /// Another key of the worktree that has this one.
    Worktree(String),
    /// A digest of no worktree the project has: no client can open that document.
    Nothing,
}

/// Blocking.
fn look_up(workspaces: &DaemonWorkspaceService, workspace_id: &str, key: &str) -> Named {
    let slug = key.strip_prefix("wt:");
    if slug.is_none() && !key.starts_with("ext:") {
        return Named::Itself;
    }
    let catalog = workspaces.catalog().ok();
    let Some(root) = catalog.and_then(|catalog| project_root(&catalog, workspace_id)) else {
        return Named::Itself;
    };
    let Ok(manager) = workspaces.worktree_manager(workspace_id, false) else {
        return Named::Itself;
    };
    if let Some(slug) = slug {
        let own = manager.worktree_path_for(workspace_id, slug);
        if own.is_ok_and(|path| path.exists()) {
            return Named::Itself;
        }
    }
    let Ok(Some(mut recorded)) = manager.recorded_paths() else {
        return Named::Itself;
    };
    let root = resolved(&root);
    recorded.retain(|(_, path)| *path != root);
    // Of several folders an earlier daemon mixed, the same one takes the document each time.
    recorded.sort();
    let is_named = |path: &Path| {
        let path = path.to_string_lossy();
        match slug {
            Some(slug) => slug_from_worktree_path(&path).as_deref() == Some(slug),
            None => worktree_digest_key(&path) == key,
        }
    };
    let found = recorded
        .iter()
        .find(|(spelled, path)| is_named(path) || is_named(spelled));
    match found.map(|(_, path)| path.to_string_lossy()) {
        Some(path) => {
            let named = worktree_layout_key(&path, workspace_id);
            if named == key {
                Named::Itself
            } else {
                Named::Worktree(named)
            }
        }
        None if slug.is_some() => Named::Itself,
        None => Named::Nothing,
    }
}

/// Blocking. The digest of a managed worktree of an SSH project by its key, for each of `slugs`: such
/// a project is listed elsewhere.
fn ssh_digests(store: &Path, workspace_id: &str, slugs: BTreeSet<String>) -> Vec<(String, String)> {
    let Ok((project, _)) = crate::ssh::projects::resolve(store, workspace_id) else {
        return Vec::new();
    };
    let Ok(folder) = remote_ws_segment(workspace_id) else {
        return Vec::new();
    };
    let platform = project.platform.unwrap_or(RemotePlatform::Posix);
    let paths = slugs
        .iter()
        .map(|slug| remote_worktree_path(platform, &project.repo_root, &folder, slug));
    paths
        .map(|path| {
            (
                worktree_digest_key(&path),
                worktree_layout_key(&path, workspace_id),
            )
        })
        .filter(|(digest, key)| digest != key)
        .collect()
}

impl DaemonSessionService {
    /// The slugs of the worktrees of an SSH project that a pane or a document here names.
    fn known_slugs(&self, workspace_id: &str) -> BTreeSet<String> {
        let layouts = self.pane_continuity.layouts();
        let documents = layouts
            .layouts
            .iter()
            .filter(|layout| layout.workspace_id == workspace_id)
            .filter_map(|layout| layout.worktree_key.as_deref()?.strip_prefix("wt:"));
        let records = self.pane_continuity.records();
        let panes = records
            .records
            .values()
            .filter(|record| record.workspace_id == workspace_id)
            .filter_map(|record| Some(record.worktree.as_ref()?.slug.as_str()));
        documents.chain(panes).map(str::to_owned).collect()
    }

    /// The key of a document of an SSH project, after what another version stored under the digest of
    /// that worktree joined it.
    async fn ssh_document_of(&self, asked: LayoutKey, key: &str) -> LayoutKey {
        let is_digest = key.starts_with("ext:");
        let digests_stored: BTreeSet<String> = self
            .pane_continuity
            .layouts()
            .layouts
            .iter()
            .filter(|layout| layout.workspace_id == asked.0)
            .filter_map(|layout| layout.worktree_key.clone())
            .filter(|stored| stored.starts_with("ext:"))
            .collect();
        if !is_digest && digests_stored.is_empty() {
            return asked;
        }
        let slugs = match key.strip_prefix("wt:") {
            Some(slug) => BTreeSet::from([slug.to_owned()]),
            None => self.known_slugs(&asked.0),
        };
        let (store, workspace) = (self.ssh_store_path.clone(), asked.0.clone());
        let known =
            ferryx_foundation::task::spawn_blocking(move || ssh_digests(&store, &workspace, slugs))
                .await
                .unwrap_or_else(|error| {
                    tracing::error!(%error, "Looking for the worktrees of an SSH project failed");
                    Vec::new()
                });
        let same = known
            .into_iter()
            .find(|(digest, own)| digest == key || own == key);
        let Some((digest, own)) = same else {
            return asked;
        };
        let own: LayoutKey = (asked.0.clone(), Some(own));
        if digests_stored.contains(&digest) {
            let old = (asked.0.clone(), Some(digest));
            if !self.join_stored(old, own.clone()).await {
                return asked;
            }
        }
        own
    }

    /// The key of the stored document that `worktree_key` names.
    pub(crate) async fn document_of(
        &self,
        workspace_id: &str,
        worktree_key: Option<&str>,
    ) -> LayoutKey {
        let asked = layout_key(workspace_id, worktree_key);
        let Some(key) = asked.1.clone() else {
            return asked;
        };
        if key == "main" {
            return asked;
        }
        if crate::ssh::projects::is_remote(workspace_id) {
            return self.ssh_document_of(asked, &key).await;
        }
        // A digest names the same folder for good; a slug may get a folder of its own.
        if let Some(known) = self.digest_aliases.lock().get(&asked) {
            return (asked.0, Some(known.clone()));
        }
        let (workspaces, workspace) = (Arc::clone(&self.workspace_service), asked.0.clone());
        let looked_up = key.clone();
        let named = ferryx_foundation::task::spawn_blocking(move || {
            look_up(&workspaces, &workspace, &looked_up)
        })
        .await
        .unwrap_or_else(|error| {
            tracing::error!(%error, "Looking for the worktree of a document failed");
            Named::Itself
        });
        let stored = self.pane_continuity.layouts();
        let is_marked = stored.unlisted.contains(&asked);
        match named {
            Named::Worktree(own) => {
                let own: LayoutKey = (asked.0.clone(), Some(own));
                let is_stored = stored.layouts.iter().any(|it| is_layout_of(it, &asked));
                if is_stored && !self.join_stored(asked.clone(), own.clone()).await {
                    return asked;
                }
                if key.starts_with("ext:") {
                    let known = own.1.clone().unwrap_or_default();
                    self.digest_aliases.lock().insert(asked, known);
                }
                own
            }
            found => {
                let is_unlisted = found == Named::Nothing;
                if is_unlisted != is_marked {
                    self.mark_unlisted(asked.clone(), is_unlisted).await;
                }
                asked
            }
        }
    }

    /// `false` when the write failed; the next request tries again.
    async fn join_stored(&self, from: LayoutKey, to: LayoutKey) -> bool {
        // A target that gets Ferryx later takes over what is noted as kept here.
        let noted = plain_layout_key(&from.0, from.1.as_deref());
        match self.plain_recorded(noted.clone()).await {
            Ok(false) => {}
            Ok(true) if self.note_local_layout(&to.0, to.1.as_deref()).await => {
                self.drop_plain(noted).await;
            }
            Ok(true) | Err(_) => return false,
        }
        let (store, generation) = (
            Arc::clone(&self.pane_continuity),
            self.layout_generation.clone(),
        );
        let written = ferryx_foundation::task::spawn_blocking(move || {
            let records = store.records();
            let written = store.update_layouts_evicting(|file| {
                let joined = join_documents(file, &from, &to, &records.records);
                file.unlisted.remove(&from);
                if file.layouts.iter().any(|it| is_layout_of(it, &from)) {
                    tracing::warn!(
                        workspace_id = from.0,
                        "Two layouts of a worktree do not fit into one"
                    );
                    file.unlisted.insert(from.clone());
                }
                // Nobody closed the document that went, so it is not announced.
                Ok::<_, std::convert::Infallible>((joined, Some(from)))
            });
            bump_layout_generation(&generation);
            written
        })
        .await;
        match written {
            Ok(Ok(Ok(joined))) => {
                if let Some(joined) = joined {
                    self.pane_records.mark_named(&joined).await;
                }
                true
            }
            Ok(Err(error)) => {
                tracing::warn!(%error, "Could not join two layouts of a worktree");
                false
            }
            Err(error) => {
                tracing::error!(%error, "Joining two layouts of a worktree failed");
                false
            }
        }
    }

    async fn mark_unlisted(&self, document: LayoutKey, is_unlisted: bool) {
        let marked = self
            .pane_continuity
            .update_layouts(move |file| {
                if is_unlisted {
                    file.unlisted.insert(document);
                } else {
                    file.unlisted.remove(&document);
                }
                Ok::<_, std::convert::Infallible>(())
            })
            .await;
        if let Err(error) = marked {
            tracing::warn!(%error, "Could not note a layout of no worktree");
        }
    }

    /// Brings every stored document under the key of its worktree.
    pub(super) async fn settle_document_keys(&self) {
        for layout in &self.pane_continuity.layouts().layouts {
            self.document_of(&layout.workspace_id, layout.worktree_key.as_deref())
                .await;
        }
    }
}
