//! Full local sync: what may happen to bytes in the sync directory.
//!
//! The sync directory holds the user's real files, so a remote change must
//! never replace or remove bytes OneDrive has not seen. The invariant: local
//! bytes are replaced or removed only when they are known to be recoverable,
//! meaning their QuickXorHash equals the last synced version of the item or
//! the incoming one. Anything unknown (unreadable, a symlink, a directory
//! where a file is expected, a file that changed while being read) counts as
//! unsent and is kept.
//!
//! Hashes, not timestamps, decide. Timestamps only serve as a cheap guard
//! while hashing: if size or mtime move, the hash is not trusted.

use super::{
    local_moves::{FileMove, OldCopy},
    PathExt, SyncEngine,
};
use crate::{
    db::{DbItem, KeptLocal, LocalFile},
    quickxor::QuickXorHash,
    state::{SyncEvent, SyncState},
};
use chrono::Utc;
use graph_client::DriveItem;
use sha2::{Digest, Sha256};
use std::{
    ffi::CString,
    io::Read,
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};
use tracing::{debug, error, info, warn};

/// What is at a path, as far as a destructive decision may rely on it.
pub(super) enum Observed {
    Missing,
    /// Not a stable regular file we could read in full: treat as unsent.
    Unknown,
    File(LocalFile),
}

type Stamp = (u64, i64, u64, u64);

pub(super) fn kept_from_observed(path: &Path, observed: &Observed) -> KeptLocal {
    match observed {
        Observed::File(file) => KeptLocal::file(path, file),
        Observed::Missing | Observed::Unknown => KeptLocal::unknown(path),
    }
}

fn stamp(meta: &std::fs::Metadata) -> Stamp {
    (meta.len(), mtime_ns(meta), meta.dev(), meta.ino())
}

pub(super) fn mtime_ns(meta: &std::fs::Metadata) -> i64 {
    meta.mtime()
        .saturating_mul(1_000_000_000)
        .saturating_add(meta.mtime_nsec())
}

fn observe_blocking(path: &Path) -> Observed {
    let before = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Observed::Missing,
        Err(_) => return Observed::Unknown,
    };
    if !before.is_file() {
        return Observed::Unknown;
    }
    // O_NOFOLLOW: a symlink swapped in after the check above must not be read
    // through. O_NONBLOCK: a FIFO swapped in must not hang the blocking pool.
    let Ok(mut file) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    else {
        return Observed::Unknown;
    };
    let Ok(opened) = file.metadata() else {
        return Observed::Unknown;
    };
    if !opened.is_file() || (opened.dev(), opened.ino()) != (before.dev(), before.ino()) {
        return Observed::Unknown;
    }
    let mut hash = QuickXorHash::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hash.update(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return Observed::Unknown,
        }
    }
    // The hash only describes the file if nothing moved while it was read and
    // the path still names the same file.
    let (Ok(after), Ok(now)) = (file.metadata(), std::fs::symlink_metadata(path)) else {
        return Observed::Unknown;
    };
    if stamp(&opened) != stamp(&after) || stamp(&after) != stamp(&now) || !now.is_file() {
        return Observed::Unknown;
    }
    Observed::File(LocalFile {
        size: after.len(),
        mtime_ns: mtime_ns(&after),
        hash: hash.finalize(),
        // Callers that know Graph's hash decide; a bare observation is not
        // evidence about OneDrive.
        verified: false,
    })
}

pub(super) async fn observe(path: &Path) -> Observed {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || observe_blocking(&path))
        .await
        .unwrap_or(Observed::Unknown)
}

/// Size and mtime of what is at `path` now, without reading it.
pub(super) async fn current_size_and_mtime(path: &Path) -> Option<(u64, i64)> {
    let meta = tokio::fs::symlink_metadata(path).await.ok()?;
    meta.is_file().then(|| (meta.len(), mtime_ns(&meta)))
}

/// Where an item's download is staged: beside the destination, so the final
/// rename stays on one filesystem, under a name no user file is likely to
/// have. The `.part` suffix keeps the local watcher from uploading it, and the
/// name depends only on the item so an interrupted download can resume.
pub(super) fn staging_path(dest: &Path, item_id: &str) -> PathBuf {
    let digest = Sha256::digest(item_id.as_bytes());
    let id: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    dest.with_file_name(format!(".ferricdrive-{id}.part"))
}

/// Remove an item's staging file and the partial download behind it.
async fn discard_staging(dest: &Path, item_id: &str) {
    let staging = staging_path(dest, item_id);
    let partial = staging.with_extension("part.tmp");
    for path in [staging, partial] {
        if let Err(e) = tokio::fs::remove_file(&path).await {
            if e.kind() != std::io::ErrorKind::NotFound {
                warn!("Could not remove a staging file: {}", e.kind());
            }
        }
    }
}

fn conflict_name(path: &Path, timestamp: &str, attempt: u32) -> String {
    let stem = path
        .file_stem()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or("conflict");
    let ext = path.file_extension_str().unwrap_or_default();
    let counter = if attempt == 0 {
        String::new()
    } else {
        format!("_{attempt}")
    };
    if ext.is_empty() {
        format!("{stem}_conflict_{timestamp}{counter}")
    } else {
        format!("{stem}_conflict_{timestamp}{counter}.{ext}")
    }
}

/// Move `from` to `to`, failing with `AlreadyExists` rather than replacing it.
pub(super) fn rename_noreplace_blocking(from: &Path, to: &Path) -> std::io::Result<()> {
    let to_c_string = |path: &Path| {
        CString::new(path.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))
    };
    let (from_c, to_c) = (to_c_string(from)?, to_c_string(to)?);
    // SAFETY: both arguments are valid NUL-terminated strings for the call.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            from_c.as_ptr(),
            libc::AT_FDCWD,
            to_c.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if rc == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        // The filesystem cannot do an atomic no-replace rename. Check first;
        // a file created in the gap is the one case this cannot catch.
        Some(libc::EINVAL | libc::ENOSYS | libc::ENOTSUP) => {
            if std::fs::symlink_metadata(to).is_ok() {
                return Err(std::io::ErrorKind::AlreadyExists.into());
            }
            std::fs::rename(from, to)
        }
        _ => Err(error),
    }
}

pub(super) async fn rename_noreplace(from: &Path, to: &Path) -> std::io::Result<()> {
    let (from, to) = (from.to_owned(), to.to_owned());
    tokio::task::spawn_blocking(move || rename_noreplace_blocking(&from, &to))
        .await
        .map_err(std::io::Error::other)?
}

/// Move whatever is at `path` to a fresh `_conflict_` name beside it.
/// An existing file is never overwritten: a clash picks the next counter.
pub(super) async fn set_aside(path: &Path, timestamp: &str) -> std::io::Result<PathBuf> {
    let dir = path.parent().unwrap_or(Path::new("."));
    for attempt in 0..1000 {
        let candidate = dir.join(conflict_name(path, timestamp, attempt));
        match rename_noreplace(path, &candidate).await {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "no free conflict name",
    ))
}

/// Same content on both sides, judged without reading the file.
pub(super) fn remote_content_unchanged(row: &DbItem, incoming: &DriveItem) -> bool {
    match (row.quick_xor_hash.as_deref(), incoming.quick_xor_hash()) {
        (Some(known), Some(new)) => known == new,
        _ => matches!(
            (row.ctag.as_deref(), incoming.c_tag.as_deref()),
            (Some(known), Some(new)) if known == new
        ),
    }
}

pub(super) async fn exists(path: &Path) -> bool {
    // Anything but a clean "not found" counts as present.
    !matches!(
        tokio::fs::symlink_metadata(path).await,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    )
}

impl SyncEngine {
    /// The local bytes last known to match OneDrive for this row: the recorded
    /// fingerprint when Graph is known to hold those bytes, else the hash
    /// Graph reported. An unverified record (sent, but Graph reported other
    /// content) says nothing about what is recoverable.
    pub(super) async fn base_hash(&self, row: &DbItem) -> anyhow::Result<Option<String>> {
        Ok(match self.db.local_file(&row.id).await? {
            Some(known) if known.verified => Some(known.hash),
            _ => row.quick_xor_hash.clone(),
        })
    }

    /// Bring one remote file to the sync directory without touching local
    /// bytes OneDrive has not seen. Holds the item lock throughout.
    pub(super) async fn sync_local_file(
        &self,
        item: &DriveItem,
        local_path: &Path,
    ) -> anyhow::Result<()> {
        let lock = self.item_lock(&item.id);
        let _guard = lock.lock().await;

        let mut row = self
            .db
            .get_item_by_id(&item.id)
            .await?
            .filter(|row| !row.is_placeholder && !row.is_folder);
        // OneDrive moved or renamed the file: carry the local copy along
        // before the content rules look at the new path.
        let mut old_copy = None;
        if let Some(tracked) = &row {
            if tracked.local_path != local_path && self.is_selected(&tracked.local_path) {
                match self.follow_file_move(tracked, item, local_path).await? {
                    FileMove::Moved => {
                        row = self
                            .db
                            .get_item_by_id(&item.id)
                            .await?
                            .filter(|row| !row.is_placeholder && !row.is_folder);
                    }
                    FileMove::OldCopyRemains(old) => old_copy = Some(old),
                    FileMove::Nothing => {}
                }
            }
        }
        let incoming = item.quick_xor_hash();
        let local_exists = exists(local_path).await;
        let db_item = self.drive_item_to_db(item, local_path, false);

        // The unchanged-row shortcuts below only hold where the row's own file
        // lives. After a remote rename the file at the new path is somebody
        // else's until its bytes prove otherwise, so it takes the full path.
        let row_here = row.as_ref().filter(|row| row.local_path == local_path);

        // A full resync lists every item; most are unchanged and must not be
        // read from disk to find that out.
        let etag_unchanged = row_here.is_some_and(|row| {
            matches!((row.etag.as_deref(), item.e_tag.as_deref()), (Some(a), Some(b)) if a == b)
        });
        if etag_unchanged && local_exists {
            self.db.upsert_item(&db_item).await?;
            return Ok(());
        }

        if let (Some(incoming), true) = (incoming, local_exists) {
            if let Observed::File(mut local) = observe(local_path).await {
                if local.hash == incoming {
                    local.verified = true;
                    self.retire_old_copy(old_copy.as_ref()).await;
                    self.db
                        .upsert_item_with_local_file(&db_item, Some(&local))
                        .await?;
                    self.announce(local_path, SyncState::Synced);
                    return Ok(());
                }
            }
        }

        // OneDrive's content did not change, only its metadata. A local edit
        // is still unsent and stays exactly where it is.
        if local_exists && row_here.is_some_and(|r| remote_content_unchanged(r, item)) {
            self.db.upsert_item(&db_item).await?;
            return Ok(());
        }

        let mut accepted = Vec::new();
        // The tracked row's base counts wherever the row used to live.
        if let Some(row) = &row {
            accepted.extend(self.base_hash(row).await?);
        }
        // The same path can be tracked under another id (a file recreated on
        // OneDrive); its last synced bytes are just as recoverable.
        if let Some(owner) = self.db.get_item_by_path(local_path).await? {
            if owner.id != item.id && !owner.is_placeholder && !owner.is_folder {
                accepted.extend(self.base_hash(&owner).await?);
            }
        }
        accepted.extend(incoming.map(str::to_owned));
        self.download_and_place(item, local_path, &accepted, old_copy.as_ref())
            .await
    }

    pub(super) fn announce(&self, path: &Path, state: SyncState) {
        if let Err(e) = self.event_tx.send(SyncEvent::ItemStateChanged {
            path: path.to_path_buf(),
            state,
        }) {
            warn!("Failed to send ItemStateChanged event: {e}");
        }
    }

    async fn record_error(&self, item_id: &str, message: String) {
        if let Err(e) = self
            .db
            .set_sync_state(item_id, &SyncState::Error(message))
            .await
        {
            warn!("Failed to set Error state for {item_id}: {e}");
        }
    }

    /// Download to a staging file, verify it, and only then replace the local
    /// file. `accepted` holds the hashes of local bytes that may be replaced.
    async fn download_and_place(
        &self,
        item: &DriveItem,
        local_path: &Path,
        accepted: &[String],
        old_copy: Option<&OldCopy>,
    ) -> anyhow::Result<()> {
        Self::check_disk_space(local_path)?;

        if let Err(e) = self.db.set_sync_state(&item.id, &SyncState::Syncing).await {
            warn!("Failed to set Syncing state for {}: {e}", item.id);
        }
        self.announce(local_path, SyncState::Syncing);

        let staging = staging_path(local_path, &item.id);
        if let Err(e) = self
            .graph
            .download_file_resumable(&item.id, &staging, item.e_tag.as_deref())
            .await
        {
            // The partial file stays so the next attempt can resume it.
            self.record_error(&item.id, e.to_string()).await;
            return Err(e.into());
        }

        // Verify before anything local is touched.
        let staged = match observe(&staging).await {
            // Verified below against Graph's hash when it gave one. Without
            // one, these are the bytes Graph served, which is all we can say.
            Observed::File(staged) => LocalFile {
                verified: true,
                ..staged
            },
            _ => {
                discard_staging(local_path, &item.id).await;
                let msg = format!("Could not read back the download of {}", item.name);
                self.record_error(&item.id, msg.clone()).await;
                anyhow::bail!(msg);
            }
        };
        if let Some(expected) = item.quick_xor_hash() {
            if staged.hash != expected {
                discard_staging(local_path, &item.id).await;
                let msg = format!(
                    "QuickXorHash mismatch for {}: server={expected} local={}",
                    item.name, staged.hash
                );
                error!("{msg}");
                self.record_error(&item.id, msg.clone()).await;
                anyhow::bail!(msg);
            }
        }

        if let Err(e) = self.commit_staged(&staging, local_path, accepted).await {
            // Local bytes were not replaced; the next sync downloads again.
            let _ = tokio::fs::remove_file(&staging).await;
            self.record_error(&item.id, e.to_string()).await;
            return Err(e.into());
        }

        // The fingerprint comes from the staging file, read before the rename
        // moved it. A later edit therefore can never be recorded as clean.
        let db_item = self.drive_item_to_db(item, local_path, false);
        // Before the row moves: a crash in between replays into the plain
        // "old path absent" case instead of losing track of the old copy.
        self.retire_old_copy(old_copy).await;
        self.db
            .upsert_item_with_local_file(&db_item, Some(&staged))
            .await?;
        self.announce(local_path, SyncState::Synced);
        info!("Downloaded {}", item.name);
        Ok(())
    }

    /// Put the verified staging file at `dest`. The current local file is
    /// hashed now, not trusted from earlier: it is replaced only if its hash is
    /// in `accepted`, otherwise it is kept under a conflict name first.
    pub(super) async fn commit_staged(
        &self,
        staging: &Path,
        dest: &Path,
        accepted: &[String],
    ) -> std::io::Result<()> {
        // A file appearing at `dest` between looking and placing is retried
        // once more, so a lone race cannot fail the sync.
        for _ in 0..3 {
            match observe(dest).await {
                Observed::File(local) if accepted.contains(&local.hash) => {
                    // Bytes OneDrive has: replacing them loses nothing.
                    return tokio::fs::rename(staging, dest).await;
                }
                Observed::Missing => match rename_noreplace(staging, dest).await {
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    result => return result,
                },
                Observed::File(_) | Observed::Unknown => {
                    let timestamp = Utc::now().format("%Y%m%d_%H%M%S").to_string();
                    let aside = set_aside(dest, &timestamp).await?;
                    warn!(
                        "Local changes kept as a conflict copy: {:?}",
                        aside.file_name()
                    );
                    // Announce first: silently setting aside a user's work
                    // under another name is something they need to be told.
                    self.announce(&aside, SyncState::Conflict);
                    return rename_noreplace(staging, dest).await;
                }
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "destination kept changing",
        ))
    }

    /// Apply a remote deletion to the sync directory. Only bytes recoverable
    /// from OneDrive are removed; callers drop the row afterwards.
    pub(super) async fn remove_local(&self, row: &DbItem) -> anyhow::Result<()> {
        // In on_demand mode the path is inside the FUSE mount — accessing it from
        // within the daemon causes a recursive FUSE deadlock. The FUSE filesystem
        // reflects DB state, so removing from the DB is sufficient; the entry will
        // vanish from the mount automatically. Only touch the real FS in normal mode.
        if self.config.on_demand {
            return Ok(());
        }
        if row.is_folder {
            return self.remove_local_folder(row).await;
        }
        if self.remove_file_if_clean(row).await? {
            self.announce(&row.local_path, SyncState::LocalOnly);
        }
        Ok(())
    }

    /// Remove the file if it is the version OneDrive had. Returns true when
    /// something was kept in place.
    async fn remove_file_if_clean(&self, row: &DbItem) -> anyhow::Result<bool> {
        let lock = self.item_lock(&row.id);
        let _guard = lock.lock().await;
        let (kept, observed) = if row.is_placeholder {
            // No local bytes are expected for a placeholder, so any file here
            // is not ours to remove.
            let observed = observe(&row.local_path).await;
            (!matches!(observed, Observed::Missing), observed)
        } else {
            let base = self.base_hash(row).await?;
            let observed = observe(&row.local_path).await;
            let kept = match &observed {
                Observed::Missing => false,
                Observed::File(local) if base.as_deref() == Some(local.hash.as_str()) => {
                    match tokio::fs::remove_file(&row.local_path).await {
                        Ok(()) => false,
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                        Err(e) => {
                            warn!("Could not remove a deleted file: {}", e.kind());
                            true
                        }
                    }
                }
                _ => true,
            };
            (kept, observed)
        };
        if kept {
            self.db
                .record_kept_local(&kept_from_observed(&row.local_path, &observed))
                .await?;
        }
        discard_staging(&row.local_path, &row.id).await;
        Ok(kept)
    }

    /// Remove what a deleted OneDrive folder held that OneDrive still has,
    /// then the directories that end up empty. Untracked, modified and
    /// otherwise unknown files keep their folders alive.
    async fn remove_local_folder(&self, folder: &DbItem) -> anyhow::Result<()> {
        let below = self.db.items_below(&folder.local_path).await?;
        let queued = self.db.queued_upload_ids().await?;
        let mut kept = Vec::new();
        for row in below.iter().filter(|row| !row.is_folder) {
            if queued.contains(&row.id) {
                continue;
            }
            if self.remove_file_if_clean(row).await? {
                kept.push(row.local_path.clone());
            }
        }

        // Deepest first, and never recursive: a directory that still holds
        // anything is simply not empty.
        let mut dirs: Vec<&Path> = below
            .iter()
            .filter(|row| row.is_folder)
            .map(|row| row.local_path.as_path())
            .collect();
        dirs.push(&folder.local_path);
        dirs.sort_by_key(|dir| std::cmp::Reverse(dir.components().count()));
        for dir in dirs {
            match tokio::fs::remove_dir(dir).await {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    debug!("Kept a folder: {}", e.kind());
                    self.db.record_kept_local(&KeptLocal::folder(dir)).await?;
                }
            }
        }

        self.db.delete_items_below(&folder.local_path).await?;
        for path in kept {
            self.announce(&path, SyncState::LocalOnly);
        }
        Ok(())
    }
}
