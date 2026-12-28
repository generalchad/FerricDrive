//! Full local sync: notice edits, creations, renames and deletions made while
//! nothing was watching, without mistaking an unmounted disk for deletions or
//! re-uploading files kept after a remote deletion.

use super::{
    local_changes::is_sendable_path,
    local_content::{mtime_ns, observe, Observed},
    SyncEngine,
};
use crate::{
    db::{KeptLocal, TrackedItem},
    watcher::{LocalChanges, SYNC_DIR_MARKER},
};
use std::{
    collections::{HashMap, HashSet},
    io::{ErrorKind, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::Instant,
};

const MARKER_TMP: &str = ".ferricdrive-sync.tmp";
const TOKEN_BYTES: usize = 16;
const MAX_MARKER_READ: u64 = 128;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ScanOutcome {
    Done,
    /// The sync directory or its paired marker file is missing or mismatched.
    /// No offline changes are queued and deletes are withheld until it returns.
    RootUnavailable,
}

enum RootAccess {
    AllowDeletes,
    /// First run after upgrading from a version without a marker: stamp the
    /// marker while real files are present, but skip offline deletes once.
    UpgradeOnly,
    Unavailable,
}

#[derive(Default)]
struct DiskScan {
    edited_files: Vec<PathBuf>,
    missing_files: Vec<PathBuf>,
    missing_folders: Vec<PathBuf>,
    new_paths: Vec<PathBuf>,
    recheck_kept: Vec<(PathBuf, KeptLocal)>,
    vanished_kept: Vec<PathBuf>,
}

fn generate_token() -> std::io::Result<String> {
    let mut bytes = [0u8; TOKEN_BYTES];
    let mut filled = 0;
    while filled < bytes.len() {
        let rest = &mut bytes[filled..];
        // SAFETY: `rest` is a valid mutable byte slice of length `rest.len()`.
        let rc = unsafe { libc::getrandom(rest.as_mut_ptr().cast(), rest.len(), 0) };
        if rc >= 0 {
            filled += rc as usize;
            continue;
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == ErrorKind::Interrupted {
            continue;
        }
        if err.raw_os_error() == Some(libc::ENOSYS) {
            std::fs::File::open("/dev/urandom")?.read_exact(rest)?;
            break;
        }
        return Err(err);
    }
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn read_marker_blocking(sync_dir: &Path) -> std::io::Result<Option<String>> {
    let path = sync_dir.join(SYNC_DIR_MARKER);
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Ok(None),
        Err(e) => return Err(e),
    };
    if !file.metadata()?.is_file() {
        return Ok(None);
    }
    let mut buf = Vec::new();
    file.take(MAX_MARKER_READ).read_to_end(&mut buf)?;
    let Ok(text) = std::str::from_utf8(&buf) else {
        return Ok(None);
    };
    let trimmed = text.trim();
    Ok((!trimmed.is_empty()).then(|| trimmed.to_owned()))
}

fn write_marker_blocking(sync_dir: &Path, token: &str) -> std::io::Result<()> {
    let tmp = sync_dir.join(MARKER_TMP);
    let target = sync_dir.join(SYNC_DIR_MARKER);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)?;
    let write_res = (|| {
        file.write_all(token.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    drop(file);
    std::fs::rename(&tmp, &target)
}

fn any_tracked_exists_blocking(tracked: Vec<PathBuf>) -> bool {
    tracked
        .into_iter()
        .any(|path| std::fs::symlink_metadata(path).is_ok())
}

fn classify_tracked_item(item: &TrackedItem, allow_deletes: bool, scan: &mut DiskScan) {
    match std::fs::symlink_metadata(&item.path) {
        Err(e) if e.kind() == ErrorKind::NotFound => {
            if !allow_deletes {
                return;
            }
            if item.is_folder {
                scan.missing_folders.push(item.path.clone());
            } else {
                scan.missing_files.push(item.path.clone());
            }
        }
        Ok(meta) if !item.is_folder && meta.is_file() => {
            if item.recorded.is_none() && !item.has_remote_hash {
                return;
            }
            let current = (meta.len(), mtime_ns(&meta));
            if Some(current) != item.recorded {
                scan.edited_files.push(item.path.clone());
            }
        }
        _ => {}
    }
}

fn classify_disk_file(
    path: PathBuf,
    entry: &std::fs::DirEntry,
    tracked_paths: &HashSet<PathBuf>,
    kept: &HashMap<PathBuf, KeptLocal>,
    scan: &mut DiskScan,
) {
    if tracked_paths.contains(&path) {
        return;
    }
    let Some(entry_kept) = kept.get(&path).filter(|k| !k.is_folder) else {
        scan.new_paths.push(path);
        return;
    };
    let Ok(meta) = entry.metadata() else {
        return;
    };
    let current = (meta.len(), mtime_ns(&meta));
    if entry_kept.size == Some(current.0) && entry_kept.mtime_ns == Some(current.1) {
        return;
    }
    if entry_kept.hash.is_some() {
        scan.recheck_kept.push((path, entry_kept.clone()));
    }
}

struct ScanConfig {
    sync_dir: PathBuf,
    sync_folders: Vec<String>,
    excluded_patterns: Vec<String>,
    tracked: Vec<TrackedItem>,
    kept: HashMap<PathBuf, KeptLocal>,
    allow_deletes: bool,
}

fn inspect_sync_dir_blocking(cfg: ScanConfig) -> std::io::Result<DiskScan> {
    let mut scan = DiskScan::default();
    let tracked_paths: HashSet<PathBuf> = cfg.tracked.iter().map(|i| i.path.clone()).collect();
    for item in &cfg.tracked {
        classify_tracked_item(item, cfg.allow_deletes, &mut scan);
    }

    let mut stack = vec![cfg.sync_dir.clone()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !is_sendable_path(
                &cfg.sync_dir,
                &cfg.sync_folders,
                &cfg.excluded_patterns,
                &path,
            ) {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                let is_kept_dir = cfg.kept.get(&path).is_some_and(|k| k.is_folder);
                if !tracked_paths.contains(&path) && !is_kept_dir {
                    scan.new_paths.push(path.clone());
                }
                // Always descend, including kept folders, so new or edited
                // files inside them are still discovered.
                stack.push(path);
            } else if kind.is_file() {
                classify_disk_file(path, &entry, &tracked_paths, &cfg.kept, &mut scan);
            }
        }
    }

    for entry in cfg.kept.values() {
        if matches!(
            std::fs::symlink_metadata(&entry.path),
            Err(e) if e.kind() == ErrorKind::NotFound
        ) {
            scan.vanished_kept.push(entry.path.clone());
        }
    }

    Ok(scan)
}

impl SyncEngine {
    /// Whether the sync directory is mounted and (when a marker has been
    /// recorded) matches the paired database token.
    pub(super) async fn sync_root_present(&self) -> anyhow::Result<bool> {
        if !self.config.sync_dir.is_dir() {
            return Ok(false);
        }
        let Some((stored_dir, expected)) = self.db.local_sync_root().await? else {
            return Ok(true);
        };
        if stored_dir != self.config.sync_dir {
            return Ok(false);
        }
        let sync_dir = self.config.sync_dir.clone();
        let actual = tokio::task::spawn_blocking(move || read_marker_blocking(&sync_dir)).await??;
        Ok(actual.as_deref() == Some(expected.as_str()))
    }

    async fn stamp_sync_root(&self) -> anyhow::Result<()> {
        let token = generate_token()?;
        let sync_dir = self.config.sync_dir.clone();
        let token_copy = token.clone();
        tokio::task::spawn_blocking(move || write_marker_blocking(&sync_dir, &token_copy))
            .await??;
        self.db
            .set_local_sync_root(&self.config.sync_dir, &token)
            .await
    }

    async fn prepare_sync_root(&self, tracked: &[TrackedItem]) -> anyhow::Result<RootAccess> {
        if !self.config.sync_dir.is_dir() {
            return Ok(RootAccess::Unavailable);
        }
        if let Some((stored_dir, expected)) = self.db.local_sync_root().await? {
            if stored_dir != self.config.sync_dir {
                return Ok(RootAccess::Unavailable);
            }
            let sync_dir = self.config.sync_dir.clone();
            let actual =
                tokio::task::spawn_blocking(move || read_marker_blocking(&sync_dir)).await??;
            return Ok(if actual.as_deref() == Some(expected.as_str()) {
                RootAccess::AllowDeletes
            } else {
                RootAccess::Unavailable
            });
        }
        if tracked.is_empty() {
            self.stamp_sync_root().await?;
            return Ok(RootAccess::AllowDeletes);
        }
        let paths: Vec<PathBuf> = tracked.iter().map(|item| item.path.clone()).collect();
        let populated =
            tokio::task::spawn_blocking(move || any_tracked_exists_blocking(paths)).await?;
        if !populated {
            return Ok(RootAccess::Unavailable);
        }
        self.stamp_sync_root().await?;
        Ok(RootAccess::UpgradeOnly)
    }

    /// Scan `sync_dir` for edits, creations, renames and deletions made while
    /// nothing was watching.
    pub(super) async fn scan_local_changes(
        &self,
        changes: &mut LocalChanges,
        now: Instant,
    ) -> anyhow::Result<ScanOutcome> {
        let tracked: Vec<TrackedItem> = self
            .db
            .tracked_items()
            .await?
            .into_iter()
            .filter(|item| self.is_sendable(&item.path))
            .collect();
        let allow_deletes = match self.prepare_sync_root(&tracked).await? {
            RootAccess::AllowDeletes => true,
            RootAccess::UpgradeOnly => false,
            RootAccess::Unavailable => return Ok(ScanOutcome::RootUnavailable),
        };
        let kept: HashMap<PathBuf, KeptLocal> = self
            .db
            .all_kept_local()
            .await?
            .into_iter()
            .map(|entry| (entry.path.clone(), entry))
            .collect();

        let cfg = ScanConfig {
            sync_dir: self.config.sync_dir.clone(),
            sync_folders: self.config.sync_folders.clone(),
            excluded_patterns: self.config.excluded_patterns.clone(),
            tracked,
            kept,
            allow_deletes,
        };
        let scan = tokio::task::spawn_blocking(move || inspect_sync_dir_blocking(cfg)).await??;

        for (path, kept_entry) in scan.recheck_kept {
            match observe(&path).await {
                Observed::File(local)
                    if Some(local.hash.as_str()) == kept_entry.hash.as_deref() =>
                {
                    self.db
                        .record_kept_local(&KeptLocal::file(&path, &local))
                        .await?;
                }
                Observed::File(_) => changes.queue(path, now),
                Observed::Missing | Observed::Unknown => {}
            }
        }
        if !scan.vanished_kept.is_empty() {
            self.db.delete_kept_local(&scan.vanished_kept).await?;
        }

        for path in scan.edited_files.into_iter().chain(scan.new_paths) {
            changes.queue(path, now);
        }
        for path in scan.missing_files {
            changes.queue_missing_file(path, now);
        }
        for path in scan.missing_folders {
            changes.queue_deleted(path, now);
        }
        Ok(ScanOutcome::Done)
    }
}
