//! Local filesystem watching and uploads (non-on-demand mode).

use super::local_content::{current_size_and_mtime, observe, Observed};
use super::*;
use crate::db::LocalFile;

impl SyncEngine {
    pub(super) async fn local_watcher_loop(self: Arc<Self>) -> anyhow::Result<()> {
        let sync_dir = self.config.sync_dir.clone();
        tokio::fs::create_dir_all(&sync_dir).await?;

        let mut watcher = LocalWatcher::new(&sync_dir)?;
        let mut debouncer = EventDebouncer::new();

        loop {
            // Wait up to 100ms for an event, then check debounce.
            match tokio::time::timeout(std::time::Duration::from_millis(100), watcher.events.recv())
                .await
            {
                Ok(Some(event)) => {
                    if self.is_paused().await {
                        continue;
                    }
                    let ready = debouncer.feed(event);
                    for ev in ready {
                        self.handle_local_event(ev).await;
                    }
                }
                Ok(None) => {
                    warn!("Local watcher channel closed (notify backend died?) — exiting loop");
                    break;
                }
                Err(_) => {
                    // Timeout — drain debouncer
                    let now = Instant::now();
                    let ready = debouncer.drain_ready(now);
                    for ev in ready {
                        self.handle_local_event(ev).await;
                    }
                }
            }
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
        anyhow::ensure!(self.is_selected(path), "file outside selected folders");
        // Acquire per-item lock if this file is already tracked.
        let existing_item = self.db.get_item_by_path(path).await?;
        let existing_id = existing_item.as_ref().map(|i| i.id.clone());
        let e_tag = existing_item.as_ref().and_then(|i| i.etag.clone());

        let _guard = if let Some(ref id) = existing_id {
            let lock = self.item_lock(id);
            Some(lock.lock_owned().await)
        } else {
            None
        };

        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| anyhow::anyhow!("invalid file name: {path:?}"))?;

        // Determine parent item ID
        let parent_path = path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("no parent for {path:?}"))?;

        let parent_id = if let Some(db_item) = self.db.get_item_by_path(parent_path).await? {
            db_item.id
        } else {
            anyhow::ensure!(
                self.config.sync_folders.is_empty() || parent_path == self.config.sync_dir,
                "selected parent folder unavailable"
            );
            // Fall back to drive root
            let root = self.graph.get_drive_root().await?;
            root.id
        };

        if let Err(e) = self.event_tx.send(SyncEvent::ItemStateChanged {
            path: path.to_path_buf(),
            state: SyncState::Syncing,
        }) {
            warn!("Failed to send ItemStateChanged event: {e}");
        }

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
        let result_item = self
            .graph
            .upload_file_if_match(&parent_id, name, path, e_tag.as_deref())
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

    /// Handle a local filesystem event (create/modify/delete/rename).
    pub async fn handle_local_event(&self, event: notify::Event) {
        if self.is_paused().await {
            return;
        }

        for path in &event.paths {
            // A rename event carries both names, so the watcher's own filter
            // lets through a temporary or staging name paired with a real one.
            let transient = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(crate::watcher::is_transient_name);
            if transient || self.is_excluded(path) || !self.is_selected(path) {
                continue;
            }

            if EventDebouncer::is_create_or_modify(&event.kind) {
                if path.is_file() {
                    info!("Local change detected: {:?}", path);
                    if let Err(e) = self.upload_item(path).await {
                        error!("Upload failed for {:?}: {e}", path);
                        if let Err(e) = self
                            .event_tx
                            .send(SyncEvent::Error(format!("Upload failed for {path:?}: {e}")))
                        {
                            warn!("Failed to send Error event: {e}");
                        }
                    }
                } else if path.is_dir() {
                    if let Err(e) = self.upload_directory(path).await {
                        error!("Folder create failed for {:?}: {e}", path);
                    }
                }
            } else if EventDebouncer::is_remove(&event.kind) {
                debug!("Local delete: {:?}", path);
                if let Ok(Some(db_item)) = self.db.get_item_by_path(path).await {
                    match self.graph.delete_item(&db_item.id).await {
                        Ok(_) => {
                            if let Err(e) = self.db.delete_item(&db_item.id).await {
                                warn!("Failed to delete DB item {}: {e}", db_item.id);
                            }
                        }
                        Err(e) => {
                            error!("Remote delete failed for {}: {e}", db_item.id);
                        }
                    }
                }
            }
        }
    }

    async fn upload_directory(&self, path: &Path) -> anyhow::Result<()> {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| anyhow::anyhow!("invalid dir name"))?;
        let parent_path = path.parent().ok_or_else(|| anyhow::anyhow!("no parent"))?;

        let parent_id = if let Some(db_item) = self.db.get_item_by_path(parent_path).await? {
            db_item.id
        } else {
            anyhow::ensure!(
                self.config.sync_folders.is_empty() || parent_path == self.config.sync_dir,
                "selected parent folder unavailable"
            );
            self.graph.get_drive_root().await?.id
        };

        let folder_item = self.graph.create_folder(&parent_id, name).await?;
        let db_item = self.drive_item_to_db(&folder_item, path, false);
        self.db.upsert_item(&db_item).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::test_support::engine;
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
        for kind in [
            notify::EventKind::Create(notify::event::CreateKind::File),
            notify::EventKind::Remove(notify::event::RemoveKind::File),
        ] {
            engine
                .handle_local_event(notify::Event::new(kind).add_path(path.clone()))
                .await;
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
