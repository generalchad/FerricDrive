//! Full local sync: follow renames and moves made on OneDrive.
//!
//! A delta reports the item at its new path; without this the old local copy
//! would stay behind as an untracked file. Rules, in order of safety:
//! the filesystem moves first and the database second, nothing is ever
//! replaced (moves are no-replace), and every step leaves a state the next
//! replay of the same delta recognises and finishes.

use super::{
    local_content::{
        exists, kept_from_observed, observe, rename_noreplace, rename_noreplace_blocking, Observed,
    },
    SyncEngine,
};
use crate::{
    db::{DbItem, KeptLocal},
    state::SyncState,
};
use graph_client::DriveItem;
use std::{
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::atomic::Ordering,
};
use tracing::warn;

/// A copy left at the old path because the new path was already occupied.
/// It is removed after the new path is settled, and only if it is still the
/// version OneDrive had.
pub(super) struct OldCopy {
    path: PathBuf,
    base: Option<String>,
}

pub(super) enum FileMove {
    /// Nothing to carry over: the old path is gone, not a regular file, or the
    /// same file as the new one.
    Nothing,
    /// The file now lives at the new path and its row says so.
    Moved,
    OldCopyRemains(OldCopy),
}

async fn same_file(a: &Path, b: &Path) -> bool {
    match (
        tokio::fs::symlink_metadata(a).await,
        tokio::fs::symlink_metadata(b).await,
    ) {
        (Ok(a), Ok(b)) => (a.dev(), a.ino()) == (b.dev(), b.ino()),
        _ => false,
    }
}

/// Move every entry of `old` into `new` without replacing anything. What
/// cannot move stays where it is. Directories present on both sides are merged
/// and `old` is removed only if that leaves it empty. `moved` collects the
/// source path of everything this call renamed.
fn merge_dirs_blocking(old: &Path, new: &Path, moved: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(old)? {
        let entry = entry?;
        let (src, dst) = (entry.path(), new.join(entry.file_name()));
        match rename_noreplace_blocking(&src, &dst) {
            Ok(()) => moved.push(src),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let src_dir = entry.file_type().is_ok_and(|t| t.is_dir());
                let dst_dir = std::fs::symlink_metadata(&dst).is_ok_and(|m| m.is_dir());
                if src_dir && dst_dir {
                    merge_dirs_blocking(&src, &dst, moved)?;
                }
            }
            // Cannot be moved; it stays and its row is dropped by the caller.
            Err(_) => {}
        }
    }
    // Fails, harmlessly, unless the directory is empty.
    let _ = std::fs::remove_dir(old);
    Ok(())
}

impl SyncEngine {
    /// A tracked file's row is at an old path but OneDrive now has it at `new`.
    /// Called under the item lock.
    pub(super) async fn follow_file_move(
        &self,
        row: &DbItem,
        item: &DriveItem,
        new: &Path,
    ) -> anyhow::Result<FileMove> {
        let old = row.local_path.as_path();
        if !tokio::fs::symlink_metadata(old)
            .await
            .is_ok_and(|m| m.is_file())
        {
            return Ok(FileMove::Nothing);
        }
        // A queued upload owns its path; leave both alone.
        if let Some(owner) = self.db.get_item_by_path(new).await? {
            if owner.id != row.id && self.db.queued_upload_ids().await?.contains(&owner.id) {
                return Ok(FileMove::Nothing);
            }
        }
        if !exists(new).await {
            if let Some(parent) = new.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            match rename_noreplace(old, new).await {
                Ok(()) => {
                    // A crash here replays as "old path absent": the file is
                    // already at the new path and the content rules handle it.
                    self.db.move_item_path(&row.id, new, &item.name).await?;
                    return Ok(FileMove::Moved);
                }
                // Something appeared at `new` after the check: not ours to replace.
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        if same_file(old, new).await {
            // A case-insensitive filesystem, or a hard link: removing the
            // "old" name later would remove the new one too. Only fix the case.
            if old.to_string_lossy().to_lowercase() == new.to_string_lossy().to_lowercase() {
                let _ = tokio::fs::rename(old, new).await;
            }
            return Ok(FileMove::Nothing);
        }
        Ok(FileMove::OldCopyRemains(OldCopy {
            path: old.to_path_buf(),
            base: self.base_hash(row).await?,
        }))
    }

    /// Remove the leftover old copy if it is still what OneDrive had; keep
    /// anything else as an untracked file and say so.
    pub(super) async fn retire_old_copy(&self, old: Option<&OldCopy>) {
        let Some(old) = old else { return };
        let observed = observe(&old.path).await;
        let clean = match &observed {
            Observed::Missing => return,
            Observed::File(local) => old.base.as_deref() == Some(local.hash.as_str()),
            Observed::Unknown => false,
        };
        if clean {
            match tokio::fs::remove_file(&old.path).await {
                Ok(()) => return,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
                Err(e) => warn!("Could not remove a moved file's old copy: {}", e.kind()),
            }
        }
        if let Err(e) = self
            .db
            .record_kept_local(&kept_from_observed(&old.path, &observed))
            .await
        {
            warn!("Could not record a kept file: {e}");
        }
        self.announce(&old.path, SyncState::LocalOnly);
    }

    /// Run `follow_folder_move` for every tracked folder in this delta whose
    /// path changed, before anything else is applied. Uses each id's last
    /// entry and the same filters as the main loop.
    pub(super) async fn follow_folder_moves_first(
        &self,
        changes: &[DriveItem],
        protected: &std::collections::HashSet<String>,
    ) -> anyhow::Result<()> {
        let mut last = std::collections::HashMap::new();
        for (index, item) in changes.iter().enumerate() {
            last.insert(item.id.as_str(), index);
        }
        for (index, item) in changes.iter().enumerate() {
            if last.get(item.id.as_str()) != Some(&index)
                || protected.contains(&item.id)
                || item.is_deleted()
                || item.is_root()
                || item.is_remote_item()
                || !item.is_folder()
                || crate::filters::is_excluded_name(&item.name, &self.config.excluded_patterns)
            {
                continue;
            }
            let Ok(path) = self.item_local_path(item) else {
                continue;
            };
            if self.is_selected(&path) {
                self.follow_folder_move(item, &path).await?;
            }
        }
        Ok(())
    }

    /// A folder is about to take `path`. If another tracked folder with
    /// content owns it, that folder's row is evicted and its children are left
    /// stranded: only a full listing can say where they belong.
    pub(super) async fn note_folder_eviction(&self, id: &str, path: &Path) -> anyhow::Result<()> {
        if let Some(owner) = self.db.get_item_by_path(path).await? {
            if owner.id != id && owner.is_folder && !self.db.items_below(path).await?.is_empty() {
                self.relist.store(true, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    /// Whether a tracked row under a moved folder must not follow it: it did
    /// not move, or its destination holds something this run did not put there
    /// and that is not the row's own last synced content.
    async fn stays_behind(
        &self,
        below: &DbItem,
        old: &Path,
        new: &Path,
        moved: &[PathBuf],
    ) -> anyhow::Result<bool> {
        if exists(&below.local_path).await {
            return Ok(true);
        }
        if below.is_folder {
            return Ok(false);
        }
        let Ok(rest) = below.local_path.strip_prefix(old) else {
            return Ok(true);
        };
        let destination = new.join(rest);
        if !exists(&destination).await || moved.iter().any(|m| below.local_path.starts_with(m)) {
            return Ok(false);
        }
        // Either an earlier, interrupted run moved it, or something unrelated
        // sits there. Only its own bytes prove the first.
        let base = self.base_hash(below).await?;
        Ok(match observe(&destination).await {
            Observed::File(local) => base.as_deref() != Some(local.hash.as_str()),
            _ => true,
        })
    }

    /// Record local entries left under `old` after a partial or merged folder
    /// move, and return the descendant IDs whose rows must be dropped.
    async fn record_left_behind(
        &self,
        old: &Path,
        new: &Path,
        moved: &[PathBuf],
    ) -> anyhow::Result<Vec<String>> {
        let mut forget = Vec::new();
        for below in self.db.items_below(old).await? {
            if !self.stays_behind(&below, old, new, moved).await? {
                continue;
            }
            if exists(&below.local_path).await {
                let kept = if below.is_folder {
                    KeptLocal::folder(&below.local_path)
                } else {
                    let observed = observe(&below.local_path).await;
                    kept_from_observed(&below.local_path, &observed)
                };
                self.db.record_kept_local(&kept).await?;
            }
            forget.push(below.id);
        }
        if exists(old).await {
            self.db.record_kept_local(&KeptLocal::folder(old)).await?;
        }
        Ok(forget)
    }

    /// A tracked folder's row is at an old path but OneDrive now has it at
    /// `new`. Graph reports only the folder, not its children, so the
    /// directory and the rows of everything below it follow here.
    pub(super) async fn follow_folder_move(
        &self,
        item: &DriveItem,
        new: &Path,
    ) -> anyhow::Result<()> {
        let _layout = self.local_layout.lock().await;
        let lock = self.item_lock(&item.id);
        let _guard = lock.lock().await;
        let Some(row) = self
            .db
            .get_item_by_id(&item.id)
            .await?
            .filter(|row| row.is_folder)
        else {
            return Ok(());
        };
        let old = row.local_path.clone();
        if old == new || !self.is_selected(&old) {
            return Ok(());
        }
        if let Some(owner) = self.db.get_item_by_path(new).await? {
            if owner.id != row.id && owner.is_folder {
                // A name swap, or a folder that took this one's name. The
                // merge below never replaces anything; the layout is settled
                // by a full listing afterwards.
                self.relist.store(true, Ordering::Relaxed);
            }
        }

        let old_is_dir = tokio::fs::symlink_metadata(&old)
            .await
            .is_ok_and(|m| m.is_dir());
        let mut renamed_whole = false;
        let mut merge = false;
        let mut same_dir = false;
        if old_is_dir && !exists(new).await {
            if let Some(parent) = new.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            match rename_noreplace(&old, new).await {
                Ok(()) => renamed_whole = true,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => merge = true,
                Err(e) => return Err(e.into()),
            }
        } else if old_is_dir {
            same_dir = same_file(&old, new).await;
            merge = !same_dir;
        }

        let mut moved = Vec::new();
        if merge {
            let (from, to) = (old.clone(), new.to_path_buf());
            moved = tokio::task::spawn_blocking(move || {
                let mut moved = Vec::new();
                merge_dirs_blocking(&from, &to, &mut moved).map(|()| moved)
            })
            .await
            .map_err(std::io::Error::other)??;
        }
        // Everything moved with the directory in the plain rename, and a case
        // fix on one directory moves nothing. Otherwise each row is checked
        // against what is on disk now, so a row never points at a file that
        // is not its own.
        let forget = if !renamed_whole && !same_dir {
            self.record_left_behind(&old, new, &moved).await?
        } else {
            Vec::new()
        };
        // Rows last. A crash before this replays as "old absent, new present".
        self.db
            .move_folder_rows(&row.id, &old, new, &item.name, &forget)
            .await?;
        Ok(())
    }
}
