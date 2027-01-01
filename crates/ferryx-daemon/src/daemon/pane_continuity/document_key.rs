//! Which stored document a worktree key names. A client of another version can name a managed worktree
//! by the digest of its path, where it knows no identity; that reaches the one document of the
//! worktree here, and what was stored under it moves there. A digest names one folder, so this can
//! never mix two worktrees.
//!
//! An earlier daemon kept the document of any folder with a slug under `wt:<slug>`. Those are looked
//! at once, when their file is first read by a version that knows (`PaneLayouts::unsettled_slugs`).
//! After that the key is only that of the project's own folder. When this worktree is removed, its
//! document stays under the key, counts for no pane, and is there again for a worktree in the same
//! folder.
//!
//! Tabs that do not fit into the document they move to wait beside it, under a key no client can name,
//! and follow when a write makes room (`take_rest`).

use super::placement::{join_documents, keep_each_in_one_place, project_root, resolved};
use super::store::{is_rest, rest_of, PaneLayouts};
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
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// What the worktrees of a project say about a key.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Named {
    /// The key of this worktree.
    Itself(PathBuf),
    /// Another key of the worktree that has this one.
    Worktree(String),
    /// No worktree the project has: no client can open that document.
    Nothing,
    /// Git or the folder of the project could not be read.
    Unknown,
}

/// The worktrees Git records for a project, as it spells their paths and resolved, without the main
/// checkout.
type Recorded = Arc<Vec<(PathBuf, PathBuf)>>;

/// What is known of the key an older client gives a worktree.
#[derive(Debug, Clone)]
pub(crate) enum KnownDigest {
    /// It is a key of the worktree with this one. That holds for good.
    Alias(String),
    /// It is the key of the worktree here, as long as there is one.
    Checkout(PathBuf),
}

/// Blocking. Whether a worktree, or the project itself, is at `path`. One that cannot be read is.
pub(super) fn is_checkout(path: &Path) -> bool {
    match std::fs::symlink_metadata(path.join(".git")) {
        Ok(_) => true,
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Blocking.
fn recorded(workspaces: &DaemonWorkspaceService, workspace_id: &str) -> Option<Recorded> {
    let root = resolved(&project_root(&workspaces.catalog().ok()?, workspace_id)?);
    let manager = workspaces.worktree_manager(workspace_id, false).ok()?;
    let mut recorded = manager.recorded_paths().ok()??;
    recorded.retain(|(_, path)| *path != root);
    // Of several folders an earlier daemon mixed, the same one takes the document each time.
    recorded.sort();
    Some(Arc::new(recorded))
}

/// What the first of these worktrees that `is_named` says about `key`.
fn named_in(
    recorded: &Recorded,
    workspace_id: &str,
    key: &str,
    is_named: impl Fn(&str) -> bool,
) -> Named {
    let has_name = |path: &Path| is_named(&path.to_string_lossy());
    let mut paths = recorded.iter();
    let Some((_, path)) = paths.find(|(spelled, path)| has_name(path) || has_name(spelled)) else {
        return Named::Nothing;
    };
    let named = worktree_layout_key(&path.to_string_lossy(), workspace_id);
    if named == key {
        Named::Itself(path.clone())
    } else {
        Named::Worktree(named)
    }
}

/// Blocking. Whether the project's own folder has a worktree with this slug; `None` when the project
/// cannot be read.
fn has_own_worktree(
    workspaces: &DaemonWorkspaceService,
    workspace_id: &str,
    slug: &str,
) -> Option<bool> {
    let root = project_root(&workspaces.catalog().ok()?, workspace_id)?;
    if !root.join(".git").exists() {
        return None;
    }
    let manager = workspaces.worktree_manager(workspace_id, false).ok()?;
    let own = manager.worktree_path_for(workspace_id, slug).ok()?;
    Some(is_checkout(&own))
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

    /// The worktrees of a project, listed by Git.
    async fn recorded_worktrees(&self, workspace_id: &str) -> Option<Recorded> {
        #[cfg(feature = "test-support")]
        self.worktree_listings
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let workspaces = Arc::clone(&self.workspace_service);
        let workspace = workspace_id.to_owned();
        ferryx_foundation::task::spawn_blocking(move || recorded(&workspaces, &workspace))
            .await
            .unwrap_or_else(|error| {
                tracing::error!(%error, "Looking for the worktree of a document failed");
                None
            })
    }

    /// The key of the stored document that `worktree_key` names.
    pub(crate) async fn document_of(
        &self,
        workspace_id: &str,
        worktree_key: Option<&str>,
    ) -> LayoutKey {
        let asked = layout_key(workspace_id, worktree_key);
        let Some(key) = asked.1.clone().filter(|key| key != "main") else {
            return asked;
        };
        if crate::ssh::projects::is_remote(workspace_id) {
            return self.ssh_document_of(asked, &key).await;
        }
        if let Some(slug) = key.strip_prefix("wt:") {
            let layouts = self.pane_continuity.layouts();
            let is_unsettled = layouts
                .unsettled_slugs
                .as_ref()
                .is_some_and(|slugs| slugs.contains(&asked));
            if is_unsettled || layouts.unlisted.contains(&asked) {
                self.settle_slug(&asked, slug, None).await;
            }
            return asked;
        }
        self.digest_document_of(asked, &key, None).await
    }

    /// Finds out whether people can open the document of a slug, and moves one that an earlier
    /// version kept there for another folder, once. `listed` is what Git answered, where it was asked.
    async fn settle_slug(
        &self,
        document: &LayoutKey,
        slug: &str,
        listed: Option<Option<Recorded>>,
    ) {
        let (workspaces, workspace) = (Arc::clone(&self.workspace_service), document.0.clone());
        let own_slug = slug.to_owned();
        let has_own = ferryx_foundation::task::spawn_blocking(move || {
            has_own_worktree(&workspaces, &workspace, &own_slug)
        })
        .await
        .unwrap_or_else(|error| {
            tracing::error!(%error, "Looking for the worktree of a slug failed");
            None
        });
        let is_unsettled = |file: &PaneLayouts| {
            let slugs = file.unsettled_slugs.as_ref();
            slugs.is_some_and(|slugs| slugs.contains(document))
        };
        let is_listed = match has_own {
            None => return,
            Some(true) => true,
            Some(false) if !is_unsettled(&self.pane_continuity.layouts()) => false,
            Some(false) => {
                let listed = match listed {
                    Some(listed) => listed,
                    None => self.recorded_worktrees(&document.0).await,
                };
                let Some(listed) = listed else {
                    return;
                };
                let key = format!("wt:{slug}");
                let found = named_in(&listed, &document.0, &key, |path| {
                    slug_from_worktree_path(path).as_deref() == Some(slug)
                });
                if let Named::Worktree(other) = &found {
                    let other = (document.0.clone(), Some(other.clone()));
                    if !self.join_stored(document.clone(), other).await {
                        return;
                    }
                }
                matches!(found, Named::Itself(_))
            }
        };
        self.mark_listed(document.clone(), is_listed).await;
    }

    /// The document of the worktree whose path has this digest, or else of the digest itself.
    async fn digest_document_of(
        &self,
        asked: LayoutKey,
        key: &str,
        listed: Option<Recorded>,
    ) -> LayoutKey {
        let known = self.digests.lock().get(&asked).cloned();
        match known {
            Some(KnownDigest::Alias(own)) => return (asked.0, Some(own)),
            Some(KnownDigest::Checkout(path)) => {
                let is_there = ferryx_foundation::task::spawn_blocking(move || is_checkout(&path));
                if is_there.await.unwrap_or(false) {
                    return asked;
                }
                self.digests.lock().remove(&asked);
            }
            None => {}
        }
        let listed = match listed {
            Some(listed) => Some(listed),
            None => self.recorded_worktrees(&asked.0).await,
        };
        let found = listed.map_or(Named::Unknown, |listed| {
            named_in(&listed, &asked.0, key, |path| {
                worktree_digest_key(path) == key
            })
        });
        match found {
            Named::Worktree(own) => {
                let document: LayoutKey = (asked.0.clone(), Some(own.clone()));
                let stored = self.pane_continuity.layouts();
                let is_stored = stored.layouts.iter().any(|it| is_layout_of(it, &asked));
                if is_stored && !self.join_stored(asked.clone(), document.clone()).await {
                    return asked;
                }
                self.digests.lock().insert(asked, KnownDigest::Alias(own));
                return document;
            }
            Named::Itself(path) => {
                self.mark_listed(asked.clone(), true).await;
                let known = KnownDigest::Checkout(path);
                self.digests.lock().insert(asked.clone(), known);
            }
            Named::Nothing => self.mark_listed(asked.clone(), false).await,
            Named::Unknown => {}
        }
        asked
    }

    /// Takes over tabs that had no room in this document, as far as there is some now.
    pub(in crate::daemon) async fn take_rest(&self, document: &LayoutKey) {
        let rest = rest_of(document);
        let layouts = self.pane_continuity.layouts();
        if layouts.layouts.iter().any(|it| is_layout_of(it, &rest)) {
            self.join_stored(rest, document.clone()).await;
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
                if from.1.as_deref().is_some_and(|key| key.starts_with("wt:")) {
                    let slugs = file.unsettled_slugs.as_mut();
                    // Another request moved it, and the key is that of the project's own folder now.
                    if !slugs.is_some_and(|slugs| slugs.remove(&from)) {
                        return Ok((None, None));
                    }
                }
                let joined = join_documents(file, &from, &to, &records.records);
                if !file.layouts.iter().any(|it| is_layout_of(it, &from)) {
                    file.unlisted.remove(&from);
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

    /// Notes whether a document is one of a worktree that people can open.
    async fn mark_listed(&self, document: LayoutKey, is_listed: bool) {
        let layouts = self.pane_continuity.layouts();
        let unsettled = layouts.unsettled_slugs.as_ref();
        if layouts.unlisted.contains(&document) != is_listed
            && !unsettled.is_some_and(|slugs| slugs.contains(&document))
        {
            return;
        }
        let store = Arc::clone(&self.pane_continuity);
        let marked = self
            .pane_continuity
            .update_layouts(move |file| {
                if let Some(slugs) = &mut file.unsettled_slugs {
                    slugs.remove(&document);
                }
                let has_changed = if is_listed {
                    file.unlisted.remove(&document);
                    // Its panes may have got a tab of the daemon elsewhere meanwhile.
                    keep_each_in_one_place(file, &store.records().records)
                } else {
                    // A mark matters only for a document that is there, that can get its panes
                    // back, or that is about to be written.
                    let (layouts, evicted) = (&file.layouts, &file.evicted);
                    file.unlisted.retain(|key| {
                        layouts.iter().any(|layout| is_layout_of(layout, key))
                            || evicted.iter().any(|it| &it.document == key)
                    });
                    file.unlisted.insert(document);
                    false
                };
                Ok::<_, std::convert::Infallible>(has_changed)
            })
            .await;
        match marked {
            Ok(Ok(true)) => bump_layout_generation(&self.layout_generation),
            Ok(Ok(false)) => {}
            Err(error) => {
                tracing::warn!(%error, "Could not note whether a layout is of a worktree");
            }
        }
    }

    /// Brings every stored document under the key of its worktree.
    pub(super) async fn settle_document_keys(&self) {
        let mut listed: HashMap<String, Option<Recorded>> = HashMap::new();
        let layouts = self.pane_continuity.layouts();
        let stored = layouts.layouts.iter();
        let stored = stored.map(|it| (&it.workspace_id, &it.worktree_key));
        let evicted = layouts.evicted.iter();
        let evicted = evicted.map(|it| (&it.document.0, &it.document.1));
        for (workspace_id, worktree_key) in stored.chain(evicted) {
            let document = layout_key(workspace_id, worktree_key.as_deref());
            let Some(key) = document.1.clone().filter(|key| key != "main") else {
                continue;
            };
            if is_rest(&document) {
                let owner = key.split_once(':').map(|(_, owner)| owner.to_owned());
                self.take_rest(&(document.0, owner)).await;
                continue;
            }
            if crate::ssh::projects::is_remote(&document.0) {
                self.ssh_document_of(document, &key).await;
                continue;
            }
            if !listed.contains_key(&document.0) {
                let recorded = self.recorded_worktrees(&document.0).await;
                listed.insert(document.0.clone(), recorded);
            }
            // Git answers no better a moment later. An own folder is found without it.
            let recorded = listed[&document.0].clone();
            if let Some(slug) = key.strip_prefix("wt:") {
                self.settle_slug(&document, slug, Some(recorded)).await;
            } else if recorded.is_some() {
                self.digest_document_of(document, &key, recorded).await;
            }
        }
        // A worktree that an earlier daemon missed may be there again.
        let store = Arc::clone(&self.pane_continuity);
        let kept = self
            .pane_continuity
            .update_layouts(move |file| {
                let has_changed = keep_each_in_one_place(file, &store.records().records);
                Ok::<_, std::convert::Infallible>(has_changed)
            })
            .await;
        match kept {
            Ok(Ok(true)) => bump_layout_generation(&self.layout_generation),
            Ok(Ok(false)) => {}
            Err(error) => tracing::warn!(%error, "Could not look for panes in two layouts"),
        }
    }

    /// How often Git was asked for the worktrees of a project to name a document.
    #[cfg(feature = "test-support")]
    pub fn worktree_listings(&self) -> usize {
        self.worktree_listings
            .load(std::sync::atomic::Ordering::SeqCst)
    }
}
