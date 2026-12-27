//! Local filesystem watching and uploads (non-on-demand mode).

use super::local_changes::PASS_RETRY;
use super::local_content::{current_size_and_mtime, observe, Observed};
use super::local_scan::ScanOutcome;
use super::*;
use crate::db::LocalFile;

impl SyncEngine {
    pub(super) async fn local_watcher_loop(self: Arc<Self>) -> anyhow::Result<()> {
        let sync_dir = self.config.sync_dir.clone();
        // Do not recreate an unmounted sync directory that already has a
        // recorded root marker: that would hide the outage as an empty folder.
        if self.db.local_sync_root().await?.is_none() {
            tokio::fs::create_dir_all(&sync_dir).await?;
        }

        let mut watcher = LocalWatcher::new(&sync_dir)?;
        let mut changes = LocalChanges::default();
        let mut root_unavailable = false;
        // Changes made while nothing was watching. The watch is already up, so
        // there is no gap between the two.
        let mut scan_at = Some(Instant::now());

        loop {
            // Wait up to 100ms for an event, then check what has settled.
            match tokio::time::timeout(std::time::Duration::from_millis(100), watcher.events.recv())
                .await
            {
                Ok(Some(event)) => {
                    let now = Instant::now();
                    // Take everything that arrived while changes were being
                    // sent. Half a rename would look like a file moved out.
                    let waiting = watcher.events.len();
                    let rest = std::iter::from_fn(|| watcher.events.try_recv().ok());
                    for event in std::iter::once(event).chain(rest.take(waiting)) {
                        // Also while paused: resuming must find these changes.
                        changes.feed(&event, now);
                        if event.need_rescan() {
                            warn!("Local change notifications were lost — checking sync directory");
                            scan_at = Some(now);
                            changes.forget_moved_out();
                        }
                    }
                }
                Ok(None) => {
                    warn!("Local watcher channel closed (notify backend died?) — exiting loop");
                    break;
                }
                Err(_) => {}
            }
            if self.is_paused().await {
                continue;
            }
            let now = Instant::now();
            if scan_at.is_some_and(|at| at <= now) {
                scan_at = match self.scan_local_changes(&mut changes, now).await {
                    Ok(ScanOutcome::Done) => {
                        if root_unavailable {
                            info!("Sync directory is available again");
                            root_unavailable = false;
                            watcher = LocalWatcher::new(&sync_dir)?;
                        }
                        None
                    }
                    Ok(ScanOutcome::RootUnavailable) => {
                        if !root_unavailable {
                            warn!("Sync directory marker is missing — pausing offline sync");
                            let _ = self.event_tx.send(SyncEvent::Error(
                                "Sync directory marker is missing — offline uploads and deletions are paused until the sync directory is mounted".into(),
                            ));
                            root_unavailable = true;
                        }
                        Some(now + PASS_RETRY)
                    }
                    Err(e) => {
                        warn!("Could not check the sync directory: {e}");
                        Some(now + PASS_RETRY)
                    }
                };
            }
            self.send_local_changes(&mut changes, now).await;
        }
        Ok(())
    }

    // ── Core sync operations ───────────────────────────────────────────────────

    /// ForceSync acknowledges dispatch. Report later errors through the same
    /// activity stream as successful uploads, without exposing Graph details.
    pub async fn upload_requested_file(&self, path: &Path) {
        if self.upload_item(path).await.is_err() {
            error!("Requested file upload failed");
            let _ = self.event_tx.send(SyncEvent::ItemStateChanged {
                path: path.to_owned(),
                state: SyncState::Error("Requested upload failed".into()),
            });
        }
    }

    /// Upload a local path to OneDrive.
    /// Holds a per-item lock (if item exists in DB) to prevent concurrent operations.
    pub async fn upload_item(&self, path: &Path) -> anyhow::Result<()> {
        self.upload(path, false).await
    }

    /// Upload a file the watcher noticed, unless OneDrive already has its
    /// bytes: every download is a local change too.
    pub(super) async fn upload_if_unsent(&self, path: &Path) -> anyhow::Result<()> {
        self.upload(path, true).await
    }

    async fn upload(&self, path: &Path, only_unsent: bool) -> anyhow::Result<()> {
        anyhow::ensure!(self.is_selected(path), "file outside selected folders");
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| anyhow::anyhow!("invalid file name: {path:?}"))?;
        let parent_path = path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("no parent for {path:?}"))?;

        // Lock the item if this file is already tracked, and read its row
        // again under the lock: a sync may just have stored a new revision.
        let (existing, _guard) = loop {
            let Some(found) = self.db.get_item_by_path(path).await? else {
                break (None, None);
            };
            let guard = self.item_lock(&found.id).lock_owned().await;
            match self.db.get_item_by_path(path).await? {
                Some(row) if row.id == found.id => break (Some(row), Some(guard)),
                _ => {}
            }
        };

        // Only full local sync keeps fingerprints. In on-demand mode `path` is
        // inside our own FUSE mount, where reading it again would be a second
        // full read through the mount.
        let track = !self.config.on_demand;
        // Taken before the upload reads the file: bytes written after this
        // point must never be recorded as the version OneDrive has.
        let before = match track.then(|| observe(path)) {
            Some(observing) => match observing.await {
                Observed::File(file) => Some(file),
                _ => None,
            },
            None => None,
        };
        if let (true, Some(row), Some(local)) = (only_unsent, &existing, &before) {
            if self.already_sent(row, local).await? {
                return Ok(());
            }
        }

        anyhow::ensure!(
            existing.as_ref().is_none_or(|row| !row.is_folder),
            "a folder on OneDrive has this name"
        );
        let parent_id = self.parent_id(parent_path).await?;

        if let Err(e) = self.event_tx.send(SyncEvent::ItemStateChanged {
            path: path.to_path_buf(),
            state: SyncState::Syncing,
        }) {
            warn!("Failed to send ItemStateChanged event: {e}");
        }

        let result_item = self
            .graph
            // Without a known revision this creates the file and is refused if
            // OneDrive has one of that name: it is content not seen here yet.
            .upload_edit(
                &parent_id,
                name,
                path,
                existing.as_ref().and_then(|row| row.etag.as_deref()),
            )
            .await?;
        let db_item = self.drive_item_to_db(&result_item, path, false);
        if track {
            // A file that moved during the upload may not be what was sent, so
            // nothing is recorded. If it held still but Graph reports other
            // content (some accounts rewrite Office files), the bytes were
            // sent but are not recoverable: record them as unverified.
            let fingerprint = match before {
                Some(file)
                    if current_size_and_mtime(path).await == Some((file.size, file.mtime_ns)) =>
                {
                    let verified = result_item
                        .quick_xor_hash()
                        .is_none_or(|hash| hash == file.hash);
                    Some(LocalFile { verified, ..file })
                }
                _ => None,
            };
            self.db
                .upsert_item_with_local_file(&db_item, fingerprint.as_ref())
                .await?;
        } else {
            self.db.upsert_item(&db_item).await?;
        }

        if let Err(e) = self.event_tx.send(SyncEvent::ItemStateChanged {
            path: path.to_path_buf(),
            state: SyncState::Synced,
        }) {
            warn!("Failed to send ItemStateChanged event: {e}");
        }
        info!("File uploaded");
        Ok(())
    }

    /// Whether OneDrive was already sent these bytes. If so, remember the
    /// file's current size and mtime with them.
    async fn already_sent(&self, row: &DbItem, local: &LocalFile) -> anyhow::Result<bool> {
        let known = self.db.local_file(&row.id).await?;
        let on_onedrive = row.quick_xor_hash.as_deref() == Some(local.hash.as_str());
        let verified = match &known {
            Some(known) if known.hash == local.hash => known.verified || on_onedrive,
            _ if on_onedrive => true,
            _ => return Ok(false),
        };
        let current = LocalFile {
            verified,
            ..local.clone()
        };
        if known.as_ref() != Some(&current) {
            self.db.record_local_file(&row.id, &current).await?;
        }
        if matches!(row.sync_state, SyncState::Error(_)) {
            self.db.set_sync_state(&row.id, &SyncState::Synced).await?;
        }
        Ok(true)
    }

    /// The OneDrive ID of a local folder. Only the sync directory itself may
    /// be missing from the database; a file in any other unknown folder would
    /// otherwise end up in the wrong place.
    pub(super) async fn parent_id(&self, folder: &Path) -> anyhow::Result<String> {
        if let Some(row) = self.db.get_item_by_path(folder).await? {
            anyhow::ensure!(row.is_folder, "parent is not a folder on OneDrive");
            return Ok(row.id);
        }
        anyhow::ensure!(
            folder == self.config.sync_dir,
            "parent folder is not on OneDrive"
        );
        Ok(self.graph.get_drive_root().await?.id)
    }

    /// Make sure `folder` and everything above it exists on OneDrive. `created`
    /// collects the folders that were not tracked before, even if a later one
    /// fails.
    pub(super) async fn ensure_folders(
        &self,
        folder: &Path,
        created: &mut Vec<PathBuf>,
    ) -> anyhow::Result<()> {
        let mut missing: Vec<&Path> = Vec::new();
        for dir in folder.ancestors() {
            if dir == self.config.sync_dir || self.db.get_item_by_path(dir).await?.is_some() {
                break;
            }
            missing.push(dir);
        }
        if missing.is_empty() {
            return Ok(());
        }
        // While a folder move is under way its new path has no row yet.
        let _layout = self.local_layout.lock().await;
        for dir in missing.into_iter().rev() {
            if self.db.get_item_by_path(dir).await?.is_some() {
                continue;
            }
            // Never follow a symlink out of the sync directory.
            anyhow::ensure!(
                tokio::fs::symlink_metadata(dir).await?.is_dir(),
                "not a folder"
            );
            let name = dir
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| anyhow::anyhow!("invalid folder name"))?;
            let parent_id = self.parent_id(dir.parent().unwrap_or(dir)).await?;
            let item = self.graph.create_folder_if_absent(&parent_id, name).await?;
            // Tracked under another path: a move this device has yet to follow.
            if let Some(row) = self.db.get_item_by_id(&item.id).await? {
                anyhow::ensure!(row.local_path == dir, "folder is being moved");
            }
            self.db
                .upsert_item(&self.drive_item_to_db(&item, dir, false))
                .await?;
            created.push(dir.to_path_buf());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::test_support::engine;
    use crate::watcher::LocalChange;
    use std::fs;
    use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn unselected_watcher_events_and_explicit_uploads_leave_graph_untouched() {
        let temp = tempfile::tempdir().unwrap();
        let server = MockServer::start().await;
        let mut engine = engine(temp.path(), &server.uri());
        let config = Arc::make_mut(&mut engine.config);
        config.on_demand = false;
        config.sync_folders = vec!["Work".into()];
        let path = config.sync_dir.join("Work-old/document");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"local").unwrap();
        for removed in [false, true] {
            let change = LocalChange {
                path: path.clone(),
                removed,
                ..Default::default()
            };
            let mut changes = LocalChanges::default();
            let now = Instant::now();
            changes.defer(change, now);
            engine.send_local_changes(&mut changes, now).await;
            assert!(changes.waiting().is_empty());
        }
        assert!(engine.upload_item(&path).await.is_err());
        assert!(server.received_requests().await.unwrap().is_empty());
        assert_eq!(fs::read(path).unwrap(), b"local");
    }

    #[tokio::test]
    async fn requested_upload_reports_background_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(403))
            .expect(1)
            .mount(&server)
            .await;
        let engine = engine(tmp.path(), &server.uri());
        let mut events = engine.subscribe();
        let file = engine.config.sync_dir.join("doc");
        fs::write(&file, b"edit").unwrap();
        engine.upload_requested_file(&file).await;
        assert!(
            matches!(events.try_recv(), Ok(SyncEvent::ItemStateChanged { path, state: SyncState::Error(_) }) if path == file)
        );
    }
}
