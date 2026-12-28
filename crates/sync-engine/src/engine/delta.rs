//! Remote delta sync: polling, item download, reconciliation, cache cleanup.

use super::*;

/// How long a partial download is kept before it is assumed abandoned. Long
/// enough to survive a laptop being closed overnight.
const PARTIAL_DOWNLOAD_TTL: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

// Keep transactions short enough for the mount and upload workers to share SQLite.
pub(super) const PLACEHOLDER_BATCH: usize = 512;

impl SyncEngine {
    /// One delta fetch, reporting page progress on the event channel.
    async fn fetch_delta(
        &self,
        folder_id: &str,
        delta_link: Option<&str>,
    ) -> Result<DeltaResponse, GraphError> {
        let tx = self.event_tx.clone();
        self.graph
            .get_delta_with_progress(folder_id, delta_link, move |_page, items| {
                let _ = tx.send(SyncEvent::SyncProgress(format!(
                    "Fetching file list… {items} items"
                )));
            })
            .await
    }

    pub(super) async fn run_delta_sync(&self) -> anyhow::Result<()> {
        self.delta_polls.fetch_add(1, Ordering::Relaxed);
        self.relist.store(false, Ordering::Relaxed);
        info!("Delta sync: fetching drive root");
        let root = self.graph.get_drive_root().await?;
        let folder_id = root.id.clone();
        info!("Delta sync: root id = {folder_id}");

        let delta_link = self.db.get_delta_link(&folder_id).await?;
        let mut was_full_sync = delta_link.is_none();

        if was_full_sync {
            info!("Delta sync: first run — fetching the full file list, this can take a while");
        }
        // Announce before the fetch: on a large drive the initial delta takes
        // minutes, and the tray must not claim "up to date" meanwhile.
        if let Err(e) = self.event_tx.send(SyncEvent::SyncStarted) {
            warn!("Failed to send SyncStarted event: {e}");
        }

        let mut response = self.fetch_delta(&folder_id, delta_link.as_deref()).await;

        // Graph expires delta tokens (a mailbox move, a long gap, a service-side
        // change) and answers 410 resyncRequired. The stored token is dead, so
        // retrying it would fail identically forever — drop it and start over.
        if matches!(response, Err(GraphError::ResyncRequired)) {
            warn!("Delta token rejected by Graph (resyncRequired) — starting a full resync");
            let _ = self.event_tx.send(SyncEvent::SyncProgress(
                "Rebuilding the file list…".to_string(),
            ));
            if let Err(e) = self.db.clear_delta_link(&folder_id).await {
                warn!("Failed to clear the stale delta link: {e}");
            }
            was_full_sync = true;
            response = self.fetch_delta(&folder_id, None).await;
        }
        let response = response?;

        info!(
            "Delta sync: got {} items, delta_link={}",
            response.items.len(),
            response.delta_link.is_some()
        );

        let had_items = !response.items.is_empty();
        let seen_ids = if had_items {
            let _ = self.event_tx.send(SyncEvent::SyncProgress(format!(
                "Processing {} changes…",
                response.items.len()
            )));
            self.handle_delta(response.items).await?
        } else {
            std::collections::HashSet::new()
        };

        // After a full sync, items in sync_folders that didn't appear in the
        // delta response were deleted from OneDrive — remove them locally too.
        if was_full_sync && !self.config.sync_folders.is_empty() {
            self.reconcile_deleted_items(&seen_ids).await?;
        }

        // A pass that could not apply a folder move cleanly asks for a full
        // listing instead of trusting its own cursor. A full pass never asks
        // again, so this cannot loop.
        let relist = self.relist.swap(false, Ordering::Relaxed);
        if relist && !was_full_sync {
            info!("Delta sync: folder layout needs a full listing — dropping the cursor");
            self.db.clear_delta_link(&folder_id).await?;
        } else if let Some(link) = response.delta_link {
            self.db.set_delta_link(&folder_id, &link).await?;
        }

        if let Err(e) = self.event_tx.send(SyncEvent::SyncCompleted) {
            warn!("Failed to send SyncCompleted event: {e}");
        }

        // Periodic cleanup: remove stale cache files and tmp leftovers.
        self.cleanup_cache().await;

        Ok(())
    }

    // ── Local watcher loop ─────────────────────────────────────────────────────

    /// Process a batch of remote changes from the delta API.
    /// Returns the set of item IDs seen (used for full-sync reconciliation).
    pub async fn handle_delta(
        &self,
        changes: Vec<DriveItem>,
    ) -> anyhow::Result<std::collections::HashSet<String>> {
        let mut seen_ids = std::collections::HashSet::with_capacity(changes.len());
        // Write on-demand placeholders in bounded transactions. Doing
        // this one-by-one costs an fsync per item, which dominates a first sync.
        let mut db_batch: Vec<DbItem> = Vec::new();

        // In on-demand mode almost every item is a placeholder; the only reason
        // to touch the DB per item is to check whether it's pinned. Pinned items
        // are rare, so load their IDs once and batch everything else.
        let pinned = if self.config.on_demand {
            match self.db.pinned_ids().await {
                Ok(ids) => Some(ids),
                Err(e) => {
                    warn!("Failed to load pinned IDs, falling back to per-item sync: {e}");
                    None
                }
            }
        } else {
            None
        };

        let protected = self.db.queued_upload_ids().await?;
        if !self.config.on_demand {
            // Graph reports a renamed folder, never its children. Move the
            // folders that changed first, so a new folder that takes an old
            // name cannot evict the row of the one that just left it.
            self.follow_folder_moves_first(&changes, &protected).await?;
        }
        let mut outside = std::collections::HashSet::new();
        for item in changes {
            seen_ids.insert(item.id.clone());
            if protected.contains(&item.id) {
                continue;
            }

            if item.is_deleted() {
                self.db
                    .upsert_items_batch(std::mem::take(&mut db_batch))
                    .await?;
                if let Some(db_item) = self.db.get_item_by_id(&item.id).await? {
                    if self.is_selected(&db_item.local_path) {
                        self.remove_local(&db_item).await?;
                        self.db.delete_item(&item.id).await?;
                    }
                }
                continue;
            }

            if item.is_root() || item.is_remote_item() {
                continue;
            }

            if !self.config.sync_folders.is_empty() {
                let Ok(path) = self.item_local_path(&item) else {
                    continue;
                };
                if !self.is_selected(&path) {
                    outside.insert(item.id);
                    continue;
                }
                // A later occurrence in this delta can move the item back.
                outside.remove(&item.id);
            }

            // Exclusions apply to what comes down as well as what goes up.
            // Without this, patterns like "*.tmp" and ".~lock.*" filter the
            // upload direction only, and every editor artefact anyone else's
            // machine has ever synced still shows up in the mount.
            if crate::filters::is_excluded_name(&item.name, &self.config.excluded_patterns) {
                continue;
            }

            // On-demand, unpinned items are pure metadata: a folder row or a
            // cloud-only placeholder. Neither touches the filesystem, so they
            // can go straight into the batch.
            if let Some(pinned) = &pinned {
                if !pinned.contains(&item.id) {
                    if let Ok(local_path) = self.item_local_path(&item) {
                        let is_folder = item.is_folder();
                        db_batch.push(self.drive_item_to_db(&item, &local_path, !is_folder));
                        if db_batch.len() == PLACEHOLDER_BATCH {
                            self.db
                                .upsert_items_batch(std::mem::take(&mut db_batch))
                                .await?;
                        }
                        let state = if is_folder {
                            SyncState::Synced
                        } else {
                            SyncState::CloudOnly
                        };
                        let _ = self.event_tx.send(SyncEvent::ItemStateChanged {
                            path: local_path,
                            state,
                        });
                        continue;
                    }
                }
            }

            self.db
                .upsert_items_batch(std::mem::take(&mut db_batch))
                .await?;
            if let Err(e) = self.sync_item(&item).await {
                self.db
                    .set_sync_state(&item.id, &SyncState::Error(e.to_string()))
                    .await?;
                return Err(e);
            }
        }

        self.db.upsert_items_batch(db_batch).await?;
        // Only now: a later entry in this delta can move an item back in. What
        // moved out follows the remote-delete rule, so clean local copies do
        // not linger as untracked files that would be uploaded again.
        // These items still exist on OneDrive, so the watcher must not see their
        // local copies gone while the rows are still here.
        let _layout = self.local_layout.lock().await;
        if !self.config.on_demand {
            for id in &outside {
                if protected.contains(id) {
                    continue;
                }
                if let Some(row) = self.db.get_item_by_id(id).await? {
                    if self.is_selected(&row.local_path) {
                        self.remove_local(&row).await?;
                    }
                }
            }
        }
        self.db.forget_unselected(outside).await?;
        Ok(seen_ids)
    }

    /// Sync a remote DriveItem to local disk (or create a placeholder).
    pub async fn sync_item(&self, item: &DriveItem) -> anyhow::Result<()> {
        // The root drive item maps to sync_dir itself — skip it.
        if item.is_root() {
            return Ok(());
        }

        // Remote items live in a different drive (e.g. Teams Chat Files shortcuts
        // to SharePoint/Teams). They can't be downloaded via the personal OneDrive
        // API, so skip them entirely.
        if item.is_remote_item() {
            debug!("Skipping remote item: {} ({})", item.name, item.id);
            return Ok(());
        }

        let local_path = self.item_local_path(item)?;
        if !self.is_selected(&local_path) {
            return Ok(());
        }

        if item.is_folder() {
            // In on_demand mode the FUSE fs is mounted at sync_dir — don't write
            // through it. Just record the folder in the DB; FUSE will serve it.
            if !self.config.on_demand {
                self.follow_folder_move(item, &local_path).await?;
                self.note_folder_eviction(&item.id, &local_path).await?;
            }
            let db_item = self.drive_item_to_db(item, &local_path, false);
            // The row comes first: the local watcher must never see the
            // directory without it, or it would send the folder back.
            self.db.upsert_item(&db_item).await?;
            if !self.config.on_demand {
                info!("Creating directory: {:?}", local_path);
                tokio::fs::create_dir_all(&local_path).await?;
            }
            if let Err(e) = self.event_tx.send(SyncEvent::ItemStateChanged {
                path: local_path,
                state: SyncState::Synced,
            }) {
                warn!("Failed to send ItemStateChanged event: {e}");
            }
            return Ok(());
        }

        if self.config.on_demand {
            // Check if this item is already pinned in the DB — if so, keep it local.
            let existing = self.db.get_item_by_id(&item.id).await.ok().flatten();
            if let Some(existing) = existing.filter(|i| i.pinned) {
                // Ensure it's downloaded to cache.
                if let Some(cache_dir) = &self.cache_dir {
                    let cache_path = cache_dir.join(&item.id);
                    if existing.is_placeholder || !cache_path.exists() {
                        if let Err(e) = self
                            .graph
                            .download_file_resumable(&item.id, &cache_path, item.e_tag.as_deref())
                            .await
                        {
                            return Err(e.into());
                        }
                    }
                }
                let db_item = self.drive_item_to_db(item, &local_path, false);
                self.db.upsert_item(&db_item).await?;
                if let Err(e) = self.event_tx.send(SyncEvent::ItemStateChanged {
                    path: local_path,
                    state: SyncState::Pinned,
                }) {
                    warn!("Failed to send ItemStateChanged event: {e}");
                }
            } else {
                // Not pinned: create a placeholder — the VFS layer will fetch on access.
                let db_item = self.drive_item_to_db(item, &local_path, true);
                self.db.upsert_item(&db_item).await?;
                if let Err(e) = self.event_tx.send(SyncEvent::ItemStateChanged {
                    path: local_path,
                    state: SyncState::CloudOnly,
                }) {
                    warn!("Failed to send ItemStateChanged event: {e}");
                }
            }
        } else {
            self.sync_local_file(item, &local_path).await?;
        }

        Ok(())
    }

    /// After a full delta sync, find items in our DB that were absent from the
    /// delta response — they were deleted from OneDrive.
    pub(super) async fn reconcile_deleted_items(
        &self,
        seen_ids: &std::collections::HashSet<String>,
    ) -> anyhow::Result<()> {
        let all_db_items = self.db.all_items().await?;
        let protected = self.db.queued_upload_ids().await?;
        for db_item in all_db_items {
            if !self.is_selected(&db_item.local_path)
                || seen_ids.contains(&db_item.id)
                || protected.contains(&db_item.id)
            {
                continue;
            }
            // Local-only items (created via FUSE, upload still pending) have
            // never been on OneDrive, so they can never appear in a delta
            // response — deleting them here would destroy unsynced user data.
            if db_item.id.starts_with("_local_") {
                continue;
            }
            // A folder removed earlier in this pass already dropped its rows.
            if self.db.get_item_by_id(&db_item.id).await?.is_none() {
                continue;
            }
            self.remove_local(&db_item).await?;
            self.db.delete_item(&db_item.id).await?;
        }
        Ok(())
    }

    /// Remove stale cache files that no longer have a corresponding DB entry,
    /// and clean up leftover .tmp files from interrupted downloads.
    /// Also prunes the item_locks DashMap to prevent unbounded growth.
    pub async fn cleanup_cache(&self) {
        // Full local sync also creates locks, even though it has no cache.
        self.item_locks.retain(|_, v| Arc::strong_count(v) > 1);
        let cache_dir = match &self.cache_dir {
            Some(d) => d,
            None => return,
        };

        let dir = match std::fs::read_dir(cache_dir) {
            Ok(d) => d,
            Err(_) => return,
        };

        let Ok(protected) = self.db.queued_upload_ids().await else {
            warn!("Skipping cache cleanup because upload sources could not be identified");
            return;
        };
        let mut removed = 0u64;
        let mut removed_bytes = 0u64;

        for entry in dir.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }

            let name = match path.file_name().and_then(|n| n.to_str()) {
                Some(n) => n.to_string(),
                None => continue,
            };

            if protected.contains(&name)
                || name.starts_with("_local_")
                || name.starts_with("conflict-")
            {
                continue;
            }
            // Leftover .tmp files are partial downloads, kept so an interrupted
            // transfer can resume. Only remove ones old enough that no attempt
            // is coming back for them.
            if name.ends_with(".tmp") {
                let stale = std::fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .map(|t| {
                        t.elapsed()
                            .map(|age| age > PARTIAL_DOWNLOAD_TTL)
                            .unwrap_or(true)
                    })
                    .unwrap_or(true);
                if !stale {
                    continue;
                }
                let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                if let Err(e) = std::fs::remove_file(&path) {
                    warn!("Cache cleanup: failed to remove tmp file {name}: {e}");
                } else {
                    removed += 1;
                    removed_bytes += size;
                }
                continue;
            }

            // Check if this cache file has a matching DB item.
            // The file name is the OneDrive item ID.
            match self.db.get_item_by_id(&name).await {
                Ok(Some(_)) => {} // Still valid
                Ok(None) => {
                    // No DB entry — stale cache file.
                    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                    if let Err(e) = std::fs::remove_file(&path) {
                        warn!("Cache cleanup: failed to remove stale {name}: {e}");
                    } else {
                        removed += 1;
                        removed_bytes += size;
                    }
                }
                Err(_) => {} // DB error — skip, don't delete
            }
        }

        // Removing orphans only reclaims space for files that left OneDrive.
        // Everything still in the drive stays cached forever without this.
        self.enforce_cache_limit().await;

        if removed > 0 {
            let mb = removed_bytes as f64 / (1024.0 * 1024.0);
            info!("Cache cleanup: removed {removed} stale files ({mb:.1} MB)");
        }
    }

    // ── Status ─────────────────────────────────────────────────────────────────
}

/// Integration tests for delta handling. These exercise the paths that never
/// touch the network in on-demand mode: placeholder upserts, deletions, root
/// and remote-item skipping, and reconciliation.
#[cfg(test)]
mod delta_tests {
    use super::*;
    use crate::config::Config;

    fn test_engine(sync_dir: PathBuf) -> SyncEngine {
        let config = Arc::new(Config {
            sync_dir,
            client_id: "test-client".into(),
            tenant_id: "common".into(),
            excluded_patterns: vec![],
            sync_folders: vec![],
            on_demand: true,
            max_upload_threads: 1,
            max_download_threads: 1,
            delta_poll_interval_secs: 30,
            max_cache_size_gb: 10.0,
            upload_debounce_secs: 0,
            auth_method: "device_code".into(),
        });
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("test.db")).unwrap());
        // Leak the tempdir so the DB file outlives this constructor.
        std::mem::forget(dir);
        let auth = Arc::new(AuthManager::new("test-client".into(), "common".into()).unwrap());
        let graph = Arc::new(GraphClient::new(Arc::clone(&auth)));
        let (engine, _rx) = SyncEngine::new(config, db, graph, auth, None);
        engine
    }

    fn drive_item(json: serde_json::Value) -> DriveItem {
        serde_json::from_value(json).unwrap()
    }

    #[tokio::test]
    async fn new_remote_file_becomes_cloud_only_placeholder() {
        let sync_dir = tempfile::tempdir().unwrap();
        let engine = test_engine(sync_dir.path().to_path_buf());

        let item = drive_item(serde_json::json!({
            "id": "item1",
            "name": "doc.txt",
            "eTag": "e1",
            "size": 10,
            "file": {},
            "parentReference": {"id": "root-id", "path": "/drive/root:"}
        }));
        engine.handle_delta(vec![item]).await.unwrap();

        let db_item = engine.db.get_item_by_id("item1").await.unwrap().unwrap();
        assert!(db_item.is_placeholder);
        assert_eq!(db_item.sync_state, SyncState::CloudOnly);
        assert_eq!(db_item.local_path, sync_dir.path().join("doc.txt"));
    }

    #[tokio::test]
    async fn remote_delete_removes_db_entry() {
        let sync_dir = tempfile::tempdir().unwrap();
        let engine = test_engine(sync_dir.path().to_path_buf());

        let item = drive_item(serde_json::json!({
            "id": "item1",
            "name": "doc.txt",
            "file": {},
            "parentReference": {"id": "root-id", "path": "/drive/root:"}
        }));
        engine.handle_delta(vec![item]).await.unwrap();
        assert!(engine.db.get_item_by_id("item1").await.unwrap().is_some());

        let deleted = drive_item(serde_json::json!({
            "id": "item1",
            "deleted": {}
        }));
        engine.handle_delta(vec![deleted]).await.unwrap();
        assert!(engine.db.get_item_by_id("item1").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn root_and_remote_items_are_skipped() {
        let sync_dir = tempfile::tempdir().unwrap();
        let engine = test_engine(sync_dir.path().to_path_buf());

        let root = drive_item(serde_json::json!({
            "id": "root-id",
            "name": "root",
            "folder": {},
            "parentReference": {}
        }));
        let remote = drive_item(serde_json::json!({
            "id": "remote1",
            "name": "Teams Chat Files",
            "remoteItem": {"id": "other-drive-item"}
        }));
        let seen = engine.handle_delta(vec![root, remote]).await.unwrap();

        // Both are counted as seen (so reconciliation won't delete them)...
        assert!(seen.contains("root-id"));
        assert!(seen.contains("remote1"));
        // ...but neither gets a DB row.
        assert!(engine.db.get_item_by_id("root-id").await.unwrap().is_none());
        assert!(engine.db.get_item_by_id("remote1").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn folder_delta_is_recorded() {
        let sync_dir = tempfile::tempdir().unwrap();
        let engine = test_engine(sync_dir.path().to_path_buf());

        let folder = drive_item(serde_json::json!({
            "id": "folder1",
            "name": "Projects",
            "folder": {"childCount": 0},
            "parentReference": {"id": "root-id", "path": "/drive/root:"}
        }));
        engine.handle_delta(vec![folder]).await.unwrap();

        let db_item = engine.db.get_item_by_id("folder1").await.unwrap().unwrap();
        assert!(db_item.is_folder);
        assert_eq!(db_item.sync_state, SyncState::Synced);
    }

    #[tokio::test]
    async fn reconciliation_spares_pending_local_items() {
        let sync_dir = tempfile::tempdir().unwrap();
        let engine = test_engine(sync_dir.path().to_path_buf());

        // A synced remote item that has vanished from the delta response...
        let stale = DbItem {
            id: "stale-remote".into(),
            local_path: sync_dir.path().join("gone.txt"),
            name: "gone.txt".into(),
            parent_id: Some("root-id".into()),
            etag: None,
            ctag: None,
            size: 1,
            modified_at: None,
            created_at: None,
            sha1_hash: None,
            quick_xor_hash: None,
            is_folder: false,
            is_placeholder: false,
            sync_state: SyncState::Synced,
            pinned: false,
        };
        // ...and a locally-created item whose upload is still pending.
        let local_only = DbItem {
            id: "_local_42".into(),
            local_path: sync_dir.path().join("new.txt"),
            name: "new.txt".into(),
            sync_state: SyncState::Syncing,
            ..stale.clone()
        };
        engine.db.upsert_item(&stale).await.unwrap();
        engine.db.upsert_item(&local_only).await.unwrap();

        engine
            .reconcile_deleted_items(&std::collections::HashSet::new())
            .await
            .unwrap();

        // The stale remote item is gone; the pending local item survives.
        assert!(engine
            .db
            .get_item_by_id("stale-remote")
            .await
            .unwrap()
            .is_none());
        assert!(engine
            .db
            .get_item_by_id("_local_42")
            .await
            .unwrap()
            .is_some());
    }
}
