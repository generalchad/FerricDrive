//! Full local sync: send local renames and moves as moves, so the OneDrive item
//! keeps its ID, sharing links and version history.
//!
//! The watcher only suggests that a path used to be another one. The move is
//! sent if the disk and the tracked row agree, and only against the place this
//! device last knew the item in. Whatever cannot be moved is sent as new
//! content instead, which leaves the original on OneDrive and loses nothing.

use super::{
    local_content::{current_size_and_mtime, exists, remote_content_unchanged},
    SyncEngine,
};
use crate::{db::DbItem, state::SyncState};
use graph_client::{DriveItem, GraphError};
use std::path::{Path, PathBuf};
use tracing::info;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Rename {
    Sent,
    /// OneDrive has nothing at the old path that this device knows of.
    NotTracked,
    /// The old path is tracked, but its item must stay where it is.
    Refused,
    /// The file or folder took the place of another tracked one. That item gets
    /// the content, and the one from the old path is no longer needed.
    Replaced,
}

/// A moved item, and whether its content is still the revision in our row.
struct Moved {
    item: DriveItem,
    content_known: bool,
}

/// `dir` and every folder below it, without following symlinks.
pub(super) async fn folders_from(dir: &Path) -> Vec<PathBuf> {
    let dir = dir.to_owned();
    tokio::task::spawn_blocking(move || folders_from_blocking(dir))
        .await
        .unwrap_or_default()
}

fn folders_from_blocking(dir: PathBuf) -> Vec<PathBuf> {
    let mut found = vec![dir];
    let mut next = 0;
    while let Some(dir) = found.get(next) {
        next += 1;
        // The caller lists each folder again and reports what it cannot read.
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        found.extend(
            entries
                .flatten()
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                .map(|entry| entry.path()),
        );
    }
    found
}

impl SyncEngine {
    /// Where an untracked file was before, if nothing reported its rename: the
    /// watch on a folder created a moment earlier may not have been up yet.
    ///
    /// `gone` holds the paths something was moved away from. A rename keeps the
    /// size and the nanosecond mtime, so exactly one missing file with both is
    /// taken for the same one. The move itself is checked like any other.
    pub(super) async fn moved_out_origin(
        &self,
        path: &Path,
        gone: &[PathBuf],
    ) -> anyhow::Result<Option<PathBuf>> {
        let Some(current) = current_size_and_mtime(path).await else {
            return Ok(None);
        };
        if self.db.get_item_by_path(path).await?.is_some() {
            return Ok(None);
        }
        let mut origin = None;
        for file in self.db.tracked_files().await? {
            if file.recorded == Some(current)
                && gone.iter().any(|gone| file.path.starts_with(gone))
                && !exists(&file.path).await
                && origin.replace(file.path).is_some()
            {
                return Ok(None);
            }
        }
        Ok(origin)
    }

    /// What was at `from` is now at `to`, whose parent folder is on OneDrive.
    pub(super) async fn send_local_rename(&self, from: &Path, to: &Path) -> anyhow::Result<Rename> {
        let _layout = self.local_layout.lock().await;
        let Some(found) = self.db.get_item_by_path(from).await? else {
            return Ok(Rename::NotTracked);
        };
        let _guard = self.item_lock(&found.id).lock_owned().await;
        // A sync that held the lock may have moved the item itself.
        let Some(row) = self
            .db
            .get_item_by_id(&found.id)
            .await?
            .filter(|row| row.local_path == from)
        else {
            return Ok(Rename::NotTracked);
        };
        let same_kind = tokio::fs::symlink_metadata(to).await.is_ok_and(|now| {
            if row.is_folder {
                now.is_dir()
            } else {
                now.is_file()
            }
        });
        if !same_kind
            || row.is_placeholder
            // An app that saves by renaming the original to a backup has put a
            // new file in its place. The item belongs to that one.
            || exists(from).await
            || self.db.queued_upload_ids().await?.contains(&row.id)
        {
            return Ok(Rename::Refused);
        }
        if self.db.get_item_by_path(to).await?.is_some() {
            return Ok(Rename::Replaced);
        }
        let name = to
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .ok_or_else(|| anyhow::anyhow!("invalid file name"))?;
        let parent_id = self.parent_id(to.parent().unwrap_or(to)).await?;
        let Some(moved) = self.move_on_onedrive(&row, &parent_id, name).await? else {
            info!("A local rename could not be sent as a move");
            return Ok(Rename::Refused);
        };

        if row.is_folder {
            self.db
                .move_folder_rows(&row.id, from, to, name, &[])
                .await?;
        } else {
            self.db.move_item_path(&row.id, to, name).await?;
        }
        // A move changes nothing but the name, the parent and the revision.
        let mut updated = DbItem {
            local_path: to.to_owned(),
            name: name.to_owned(),
            parent_id: Some(parent_id),
            sync_state: SyncState::Synced,
            ..row
        };
        // The new ETag may cover content this device has not seen. Storing it
        // then would make the next delta look unchanged, and the next upload
        // overwrite that content.
        if moved.content_known {
            updated.etag = moved.item.e_tag.or(updated.etag);
            updated.ctag = moved.item.c_tag.or(updated.ctag);
        }
        self.db.upsert_item(&updated).await?;
        self.announce(to, SyncState::Synced);
        Ok(Rename::Sent)
    }

    /// `None` if OneDrive has the item somewhere else by now, has deleted it,
    /// or has something else at the destination.
    async fn move_on_onedrive(
        &self,
        row: &DbItem,
        parent_id: &str,
        name: &str,
    ) -> anyhow::Result<Option<Moved>> {
        let known = match &row.etag {
            Some(etag) => {
                self.graph
                    .move_item_if_match(&row.id, parent_id, name, etag)
                    .await
            }
            None => Err(GraphError::Conflict),
        };
        let moved = match known {
            Ok(item) => {
                return Ok(Some(Moved {
                    item,
                    content_known: true,
                }))
            }
            Err(GraphError::Conflict) => self.move_newer_revision(row, parent_id, name).await,
            Err(e) => Err(e),
        };
        match moved {
            Ok(item) => Ok(item.map(|item| Moved {
                content_known: row.is_folder || remote_content_unchanged(row, &item),
                item,
            })),
            Err(GraphError::NotFound(_) | GraphError::Api { status: 409, .. }) => Ok(None),
            // Not a conflict to leave to the next delta: trying again is right.
            Err(GraphError::Conflict) => anyhow::bail!("it is being changed on OneDrive"),
            Err(e) => Err(e.into()),
        }
    }

    /// The item changed since this device last saw it. New content does not
    /// stand in the way of a new name, but a move made elsewhere does.
    async fn move_newer_revision(
        &self,
        row: &DbItem,
        parent_id: &str,
        name: &str,
    ) -> Result<Option<DriveItem>, GraphError> {
        let current = self.graph.get_item(&row.id).await?;
        let current_parent = current
            .parent_reference
            .as_ref()
            .and_then(|parent| parent.id.as_deref());
        let is_at = |parent: Option<&str>, name: &str| {
            parent.is_some() && current_parent == parent && current.name == name
        };
        if is_at(Some(parent_id), name) {
            // Sent before, but the answer was lost.
            return Ok(Some(current));
        }
        match current.e_tag.as_deref() {
            Some(etag) if is_at(row.parent_id.as_deref(), &row.name) => self
                .graph
                .move_item_if_match(&row.id, parent_id, name, etag)
                .await
                .map(Some),
            _ => Ok(None),
        }
    }
}
