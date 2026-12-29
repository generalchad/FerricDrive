use graph_client::GraphClient;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::Arc;
use sync_engine::SyncEngine;
use tracing::info;
use zbus::{fdo::RequestNameFlags, interface, Connection};

/// Rolling buffer of recent item activity: (path, state, unix timestamp).
pub type RecentBuffer = Arc<Mutex<VecDeque<(String, String, i64)>>>;

/// Latest human-readable progress line from the engine, empty when idle.
pub type ProgressText = Arc<Mutex<String>>;

pub struct OneDriveInterface {
    pub engine: Arc<SyncEngine>,
    pub inodes: Option<vfs::filesystem::InodeCounts>,
    pub recent: RecentBuffer,
    pub needs_auth: Arc<std::sync::atomic::AtomicBool>,
    pub progress: ProgressText,
    pub quota: crate::quota::QuotaCache,
}

#[interface(name = "com.onedrive.linux1")]
impl OneDriveInterface {
    async fn pause(&self) -> zbus::fdo::Result<()> {
        self.engine.pause().await;
        info!("D-Bus: Pause");
        Ok(())
    }

    async fn resume(&self) -> zbus::fdo::Result<()> {
        self.engine.resume().await;
        info!("D-Bus: Resume");
        Ok(())
    }

    /// Fixed-width and account-free. Do not include row data or raw I/O errors.
    async fn get_metrics(&self) -> zbus::fdo::Result<(u64, u64, u64, u64, u64, u64)> {
        let (items, queued) = self
            .engine
            .item_and_queue_counts()
            .await
            .map_err(|_| zbus::fdo::Error::Failed("Cannot count sync records".into()))?;
        let (files, bytes) = self
            .engine
            .cache_counts()
            .await
            .map_err(|_| zbus::fdo::Error::Failed("Cannot inspect cache".into()))?;
        let inodes = match &self.inodes {
            Some(tables) => tables.total().await,
            None => 0,
        };
        Ok((
            items,
            inodes,
            files,
            bytes,
            queued,
            self.engine.delta_polls(),
        ))
    }

    async fn get_status(&self) -> zbus::fdo::Result<Vec<(String, String)>> {
        let status = self.engine.get_status().await;
        Ok(status
            .into_iter()
            .map(|(path, state)| (path.to_string_lossy().to_string(), state.to_string()))
            .collect())
    }

    /// Item counts keyed by the stored state name (`synced`, `cloud_only`,
    /// `syncing`, `error`, …). Status displays should use this rather than
    /// GetStatus: a large drive has hundreds of thousands of items, and
    /// shipping them all over the bus every couple of seconds to compute three
    /// numbers is not something the bus, or the database, should be asked to do.
    async fn get_state_counts(&self) -> zbus::fdo::Result<Vec<(String, u32)>> {
        Ok(self
            .engine
            .get_state_counts()
            .await
            .into_iter()
            .map(|(state, count)| (state, count.min(u32::MAX as u64) as u32))
            .collect())
    }

    /// Up to `limit` items that are syncing, failed, or in conflict — the ones
    /// worth naming in a status display.
    async fn get_attention_items(&self, limit: u32) -> zbus::fdo::Result<Vec<(String, String)>> {
        Ok(self
            .engine
            .get_attention_items(limit as usize)
            .await
            .into_iter()
            .map(|(path, state)| (path.to_string_lossy().to_string(), state.to_string()))
            .collect())
    }

    async fn failed_uploads(&self, after: i64) -> zbus::fdo::Result<Vec<(i64, String, String)>> {
        self.engine
            .failed_uploads(after)
            .await
            .map_err(|_| zbus::fdo::Error::Failed("Cannot read failed uploads".into()))
    }

    async fn recover_upload(&self, id: i64, destination: String) -> zbus::fdo::Result<()> {
        self.engine
            .recover_upload(id, destination.into())
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
    }

    async fn force_sync(&self, path: String) -> zbus::fdo::Result<()> {
        let path = std::path::PathBuf::from(path);
        if !path.is_absolute()
            || !tokio::fs::symlink_metadata(&path)
                .await
                .is_ok_and(|m| m.is_file())
        {
            return Err(zbus::fdo::Error::InvalidArgs(
                "ForceSync requires an absolute path to a regular file".into(),
            ));
        }
        let engine = Arc::clone(&self.engine);
        tokio::spawn(async move {
            engine.upload_requested_file(&path).await;
        });
        Ok(())
    }

    async fn is_paused(&self) -> zbus::fdo::Result<bool> {
        Ok(self.engine.is_paused().await)
    }

    /// Current progress line ("Fetching file list… 1200 items"), or an empty
    /// string when no pass is running. Lets the flyout say what is happening
    /// during a long first sync instead of looking stalled.
    async fn get_progress(&self) -> zbus::fdo::Result<String> {
        Ok(self.progress.lock().clone())
    }

    /// How many edits have not reached OneDrive yet.
    ///
    /// The durable queue includes both the live debounce and retries.
    async fn pending_uploads(&self) -> zbus::fdo::Result<u32> {
        Ok(self.engine.pending_uploads().await as u32)
    }

    /// Bytes the on-demand cache is currently using.
    async fn cache_usage(&self) -> zbus::fdo::Result<u64> {
        Ok(self.engine.cache_usage().await)
    }

    /// Drop every cached file that can be dropped, and report the bytes freed.
    /// Pinned files and files with an unsent edit are kept.
    async fn free_up_space(&self) -> zbus::fdo::Result<u64> {
        Ok(self.engine.free_up_space().await)
    }

    /// Items kept on this device: (path, size in bytes).
    async fn get_pinned(&self) -> zbus::fdo::Result<Vec<(String, u64)>> {
        Ok(self
            .engine
            .pinned(50)
            .await
            .into_iter()
            .map(|(path, size)| (path.to_string_lossy().to_string(), size))
            .collect())
    }

    /// Files changed both here and on OneDrive: (path in the mount, path of
    /// the preserved local copy — empty if it could not be kept).
    async fn get_conflicts(&self) -> zbus::fdo::Result<Vec<(String, String)>> {
        Ok(self
            .engine
            .conflicts(50)
            .await
            .into_iter()
            .map(|(path, kept)| (path.to_string_lossy().to_string(), kept))
            .collect())
    }

    /// Recovery ID, mount path, and preserved copy path (empty if unavailable).
    async fn get_conflict_details(
        &self,
        include_legacy: bool,
    ) -> zbus::fdo::Result<Vec<(i64, String, String)>> {
        self.engine
            .conflict_details(include_legacy)
            .await
            .map(|rows| {
                rows.into_iter()
                    .map(|(id, path, kept)| (id, path.to_string_lossy().into_owned(), kept))
                    .collect()
            })
            .map_err(|_| zbus::fdo::Error::Failed("Cannot read conflicts".into()))
    }

    /// Names of the folders at the top of the drive, for a selection UI.
    async fn top_level_folders(&self) -> zbus::fdo::Result<Vec<String>> {
        Ok(self.engine.top_level_folders().await)
    }

    /// True when the daemon is waiting for the user to re-authenticate.
    async fn needs_auth(&self) -> zbus::fdo::Result<bool> {
        Ok(self.needs_auth.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Storage quota as (used, total) bytes. (0, 0) when unknown.
    /// Used and total bytes on the drive, served from a short-lived cache.
    /// Status displays poll this every couple of seconds; asking Graph each
    /// time would be thousands of requests an hour against a throttled API for
    /// a number that barely moves.
    async fn get_quota(&self) -> zbus::fdo::Result<(u64, u64)> {
        Ok(self.quota.get().await)
    }

    /// Most recent item activity, newest first: (path, state, unix seconds).
    async fn get_recent(&self) -> zbus::fdo::Result<Vec<(String, String, i64)>> {
        Ok(self.recent.lock().iter().rev().cloned().collect())
    }

    /// Mark a file or folder as always-on-device and download it immediately.
    async fn pin_item(&self, path: String) -> zbus::fdo::Result<()> {
        info!("D-Bus: PinItem {path}");
        let engine = Arc::clone(&self.engine);
        let p = std::path::PathBuf::from(path);
        tokio::spawn(async move {
            if let Err(e) = engine.pin_item(&p).await {
                tracing::error!("PinItem error: {e}");
            }
        });
        Ok(())
    }

    /// Start the OAuth2 device code re-authentication flow.
    /// Returns (message, user_code, verification_uri) to display to the user.
    /// The daemon polls for the token in background and auto-resumes sync when done.
    async fn start_auth(&self) -> zbus::fdo::Result<(String, String, String)> {
        info!("D-Bus: StartAuth");
        Arc::clone(&self.engine)
            .start_reauthenticate()
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
    }

    /// Remove pin from a file or folder, free cache space, convert to cloud-only.
    async fn unpin_item(&self, path: String) -> zbus::fdo::Result<()> {
        info!("D-Bus: UnpinItem {path}");
        let engine = Arc::clone(&self.engine);
        let p = std::path::PathBuf::from(path);
        tokio::spawn(async move {
            if let Err(e) = engine.unpin_item(&p).await {
                tracing::error!("UnpinItem error: {e}");
            }
        });
        Ok(())
    }
}

pub async fn export_dbus(
    engine: Arc<SyncEngine>,
    graph: Arc<GraphClient>,
    recent: RecentBuffer,
    needs_auth: Arc<std::sync::atomic::AtomicBool>,
    progress: ProgressText,
    inodes: Option<vfs::filesystem::InodeCounts>,
) -> anyhow::Result<Connection> {
    // The interface reaches Graph only through this cache.
    let quota = crate::quota::QuotaCache::new(graph);
    let conn = Connection::session().await?;
    conn.object_server()
        .at(
            "/com/onedrive/linux1",
            OneDriveInterface {
                engine,
                inodes,
                recent,
                needs_auth,
                progress,
                quota,
            },
        )
        .await?;

    // Request the well-known name.
    // - AllowReplacement: a future daemon instance can take over from us.
    // - ReplaceExisting:  forcibly replace any current holder that has set
    //   AllowReplacement (including zombie instances of ourselves).
    let flags = RequestNameFlags::ALLOW_REPLACEMENT | RequestNameFlags::REPLACE_EXISTING;
    let reply = conn
        .request_name_with_flags("com.onedrive.linux1", flags)
        .await?;

    use zbus::fdo::RequestNameReply;
    match reply {
        RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner => {
            info!("D-Bus interface exported at com.onedrive.linux1");
        }
        RequestNameReply::InQueue => {
            // Previous holder did NOT set AllowReplacement — wait for it to exit.
            info!("D-Bus name queued — will become active when previous holder exits");
        }
        RequestNameReply::Exists => {
            anyhow::bail!("D-Bus name com.onedrive.linux1 already taken and not replaceable");
        }
    }

    Ok(conn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sync_engine::{Config, Database, PendingUpload};

    fn interface(root: &std::path::Path) -> (OneDriveInterface, Arc<Database>) {
        let mut config: Config = toml::from_str("client_id = 'test'").unwrap();
        config.sync_dir = root.join("sync");
        std::fs::create_dir(&config.sync_dir).unwrap();
        let db = Arc::new(Database::open(&root.join("sync.db")).unwrap());
        let auth =
            Arc::new(graph_client::AuthManager::new("test".into(), "common".into()).unwrap());
        let graph = Arc::new(GraphClient::new(Arc::clone(&auth)));
        let (engine, _) = SyncEngine::new(
            Arc::new(config),
            Arc::clone(&db),
            Arc::clone(&graph),
            auth,
            Some(root.join("cache")),
        );
        (
            OneDriveInterface {
                engine: Arc::new(engine),
                inodes: None,
                recent: Default::default(),
                needs_auth: Default::default(),
                progress: Default::default(),
                quota: crate::quota::QuotaCache::new(graph),
            },
            db,
        )
    }

    #[tokio::test]
    async fn metrics_count_only_regular_files_and_report_unavailable_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let (api, _) = interface(tmp.path());
        assert!(api.get_metrics().await.is_err());
        let cache = tmp.path().join("cache");
        std::fs::create_dir_all(cache.join("subdir")).unwrap();
        std::fs::write(cache.join("private"), b"mock").unwrap();
        std::os::unix::fs::symlink("private", cache.join("link")).unwrap();
        assert_eq!(api.get_metrics().await.unwrap(), (0, 0, 1, 4, 0, 0));
    }

    #[tokio::test]
    async fn force_sync_rejects_invalid_requests_before_acknowledgement() {
        let dir = tempfile::tempdir().unwrap();
        let (api, _) = interface(dir.path());
        for path in [
            dir.path().join("sync"),
            dir.path().join("absent"),
            "relative".into(),
        ] {
            assert!(matches!(
                api.force_sync(path.to_str().unwrap().into()).await,
                Err(zbus::fdo::Error::InvalidArgs(_))
            ));
        }
    }

    #[tokio::test]
    async fn failed_upload_is_listed_and_missing_source_returns_a_bus_error() {
        let dir = tempfile::tempdir().unwrap();
        let (api, db) = interface(dir.path());
        assert!(api.get_conflict_details(false).await.unwrap().is_empty());
        assert!(api.failed_uploads(0).await.unwrap().is_empty());
        db.enqueue_upload(&PendingUpload {
            item_id: "item".into(),
            parent_id: "root".into(),
            name: "doc".into(),
            source_path: dir.path().join("missing"),
            attempts: 2,
            next_attempt: chrono::Utc::now(),
            last_error: None,
        })
        .await
        .unwrap();
        let _ = api.engine.drain_upload_queue().await;
        let rows = api.failed_uploads(0).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, "doc");
        assert!(api.failed_uploads(rows[0].0).await.unwrap().is_empty());
        assert!(matches!(
            api.recover_upload(rows[0].0, dir.path().join("copy").to_str().unwrap().into())
                .await,
            Err(zbus::fdo::Error::Failed(_))
        ));
    }

    #[tokio::test]
    async fn conflict_details_work_without_fuse() {
        use sync_engine::{DbItem, SyncState};
        let dir = tempfile::tempdir().unwrap();
        let (api, db) = interface(dir.path());
        let path = dir.path().join("sync/doc");
        db.upsert_item(&DbItem {
            id: "item".into(),
            local_path: path.clone(),
            name: "doc".into(),
            parent_id: Some("root".into()),
            etag: None,
            ctag: None,
            size: 0,
            modified_at: None,
            created_at: None,
            sha1_hash: None,
            quick_xor_hash: None,
            is_folder: false,
            is_placeholder: false,
            sync_state: SyncState::Synced,
            pinned: false,
        })
        .await
        .unwrap();
        let source = dir.path().join("source");
        std::fs::write(&source, b"local").unwrap();
        let entry = PendingUpload {
            item_id: "item".into(),
            parent_id: "root".into(),
            name: "doc".into(),
            source_path: source,
            attempts: 0,
            next_attempt: chrono::Utc::now(),
            last_error: None,
        };
        db.enqueue_upload(&entry).await.unwrap();
        assert!(db.preserve_conflict(&entry).await.unwrap());
        let details = api.get_conflict_details(false).await.unwrap();
        assert_eq!(details.len(), 1);
        assert_eq!(details[0].0, api.failed_uploads(0).await.unwrap()[0].0);
        assert_eq!(details[0].1, path.to_string_lossy());
        assert_eq!(std::fs::read(&details[0].2).unwrap(), b"local");
        assert_eq!(
            api.get_conflicts().await.unwrap(),
            vec![(details[0].1.clone(), details[0].2.clone())]
        );
        let destination = dir.path().join("export");
        api.recover_upload(details[0].0, destination.to_string_lossy().into_owned())
            .await
            .unwrap();
        assert!(api.get_conflict_details(false).await.unwrap().is_empty());
    }
}
