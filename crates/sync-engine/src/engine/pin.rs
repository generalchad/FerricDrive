//! Pin / unpin: always-on-device file handling.

use super::*;
use anyhow::{ensure, Context};
use futures::{stream, StreamExt};

impl SyncEngine {
    /// Mark a file or folder for offline use and start any required downloads.
    pub async fn pin_item(self: Arc<Self>, path: &Path) -> anyhow::Result<()> {
        let (cache, mut files) = self.set_pin(path, true).await?;
        files.retain(|item| {
            item.is_placeholder
                || !matches!(item.sync_state, SyncState::Synced | SyncState::Pinned)
                || !cache.join(&item.id).is_file()
        });
        if files.is_empty() {
            return Ok(());
        }
        Self::check_disk_space(&cache)?;

        // A single worker bounds both active transfers and waiting tasks on large trees.
        let concurrency = self.config.max_download_threads.max(1);
        let _ = self.event_tx.send(SyncEvent::SyncStarted);
        tokio::spawn(async move {
            stream::iter(files)
                .for_each_concurrent(concurrency, |item| self.pin_file(item, &cache))
                .await;
            let _ = self.event_tx.send(SyncEvent::SyncCompleted);
        });
        Ok(())
    }

    async fn pin_file(&self, item: DbItem, cache: &Path) {
        let lock = self.item_lock(&item.id);
        let _guard = lock.lock().await;
        if !self.report_pin_state(&item, SyncState::Syncing).await {
            return;
        }
        match self.download_pin(&item, cache).await {
            Ok(true) => {
                let _ = self.event_tx.send(SyncEvent::ItemStateChanged {
                    path: item.local_path,
                    state: SyncState::Pinned,
                });
            }
            Ok(false) => {} // Unpinned, edited or superseded while downloading.
            Err(_) => {
                self.report_pin_state(&item, SyncState::Error("Pin download failed".into()))
                    .await;
            }
        }
    }

    async fn report_pin_state(&self, item: &DbItem, state: SyncState) -> bool {
        match self.db.pin_download_state(item, &state).await {
            Ok(true) => {
                let _ = self.event_tx.send(SyncEvent::ItemStateChanged {
                    path: item.local_path.clone(),
                    state,
                });
                true
            }
            Ok(false) => false,
            Err(_) => {
                warn!("Could not record pin download state");
                false
            }
        }
    }

    async fn download_pin(&self, item: &DbItem, cache: &Path) -> anyhow::Result<bool> {
        let target = cache.join(&item.id);
        let staged = if target.try_exists()? {
            None
        } else {
            // The Graph downloader replaces its destination. Stage separately
            // so a concurrent FUSE edit can never be replaced. Only resume
            // partial transfers for the same item and revision.
            let key = format!("{}\0{}", item.id, item.etag.as_deref().unwrap_or_default());
            let staging = local_content::staging_path(&target, &key).with_extension("pin.tmp");
            self.graph
                .download_file_resumable(&item.id, &staging, item.etag.as_deref())
                .await?;
            Some(tempfile::TempPath::try_from_path(staging)?)
        };
        self.db.finish_pin_download(item, staged, target).await
    }

    /// Release eligible copies without evicting unfinished local edits.
    pub async fn unpin_item(&self, path: &Path) -> anyhow::Result<()> {
        let (cache, files) = self.set_pin(path, false).await?;
        for item in files {
            // Eviction rechecks pin and upload protection under the database lock.
            if self
                .db
                .evict_cache_file(&item.id, &cache.join(&item.id))
                .await?
            {
                let _ = self.event_tx.send(SyncEvent::ItemStateChanged {
                    path: item.local_path,
                    state: if item.sync_state == SyncState::Conflict {
                        SyncState::Conflict
                    } else {
                        SyncState::CloudOnly
                    },
                });
            }
        }
        Ok(())
    }

    async fn set_pin(&self, path: &Path, pinned: bool) -> anyhow::Result<(PathBuf, Vec<DbItem>)> {
        use std::path::Component;
        let cache = self
            .cache_dir
            .as_ref()
            .filter(|_| self.config.on_demand)
            .context("on_demand mode not active")?;
        ensure!(
            path.is_absolute() && !path.components().any(|c| matches!(c, Component::ParentDir)),
            "invalid pin path"
        );
        let path: PathBuf = path.components().collect();
        ensure!(
            path != self.config.sync_dir && path.starts_with(&self.config.sync_dir),
            "invalid pin path"
        );
        let item = self
            .db
            .get_item_by_path(&path)
            .await?
            .context("path not found in OneDrive")?;
        ensure!(
            self.db.set_pinned_for_path(&path, pinned).await? > 0,
            "pin target disappeared"
        );
        let files = if item.is_folder {
            self.db.get_files_under(&path).await?
        } else {
            vec![item]
        };
        Ok((cache.clone(), files))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{tests::test_item, PendingUpload};
    use crate::engine::test_support::engine;
    use std::time::Duration;
    use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};

    async fn completion(rx: &mut broadcast::Receiver<SyncEvent>) -> Vec<SyncEvent> {
        let mut events = Vec::new();
        loop {
            let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap();
            let done = matches!(event, SyncEvent::SyncCompleted);
            events.push(event);
            if done {
                return events;
            }
        }
    }

    #[tokio::test]
    async fn download_failure_reports_error_and_retry_pins() {
        let server = MockServer::start().await;
        let fail = Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404))
            .mount_as_scoped(&server)
            .await;
        let temp = tempfile::tempdir().unwrap();
        let sync = Arc::new(engine(temp.path(), &server.uri()));
        let path = temp.path().join("mount/doc");
        let mut item = test_item("doc", path.to_str().unwrap());
        item.size = 5;
        item.is_placeholder = true;
        item.sync_state = SyncState::CloudOnly;
        sync.db.upsert_item(&item).await.unwrap();
        let mut rx = sync.subscribe();
        sync.clone().pin_item(&path).await.unwrap();
        let events = completion(&mut rx).await;
        let row = sync.db.get_item_by_id("doc").await.unwrap().unwrap();
        assert!(row.pinned && row.is_placeholder);
        assert!(matches!(row.sync_state, SyncState::Error(_)));
        assert!(events.iter().any(|event| matches!(event, SyncEvent::ItemStateChanged { state: SyncState::Error(message), .. } if message == "Pin download failed")));
        assert!(!events.iter().any(|event| matches!(
            event,
            SyncEvent::ItemStateChanged {
                state: SyncState::Pinned,
                ..
            }
        )));
        drop(fail);
        let short = Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"bad"))
            .mount_as_scoped(&server)
            .await;
        sync.clone().pin_item(&path).await.unwrap();
        let events = completion(&mut rx).await;
        assert!(events.iter().any(|event| matches!(
            event,
            SyncEvent::ItemStateChanged {
                state: SyncState::Error(_),
                ..
            }
        )));
        assert!(!temp.path().join("cache/doc").exists());
        drop(short);
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"hello"))
            .mount(&server)
            .await;
        sync.clone().pin_item(&path).await.unwrap();
        let events = completion(&mut rx).await;
        assert!(events.iter().any(|event| matches!(
            event,
            SyncEvent::ItemStateChanged {
                state: SyncState::Pinned,
                ..
            }
        )));
        assert_eq!(
            std::fs::read(temp.path().join("cache/doc")).unwrap(),
            b"hello"
        );
        let row = sync.db.get_item_by_id("doc").await.unwrap().unwrap();
        assert!(row.pinned && !row.is_placeholder && row.sync_state == SyncState::Pinned);
    }

    #[tokio::test]
    async fn pin_preserves_queued_and_failed_sources_and_invalid_mode() {
        let temp = tempfile::tempdir().unwrap();
        let mut sync = engine(temp.path(), "unused");
        let path = temp.path().join("mount/doc");
        let mut item = test_item("doc", path.to_str().unwrap());
        item.parent_id = Some("root".into());
        item.sync_state = SyncState::LocalOnly;
        sync.db.upsert_item(&item).await.unwrap();
        let source = temp.path().join("cache/doc");
        std::fs::write(&source, b"local").unwrap();
        let entry = PendingUpload {
            item_id: "doc".into(),
            parent_id: "root".into(),
            name: "doc".into(),
            source_path: source.clone(),
            attempts: 0,
            next_attempt: chrono::Utc::now(),
            last_error: None,
        };
        sync.db.enqueue_upload(&entry).await.unwrap();
        Arc::get_mut(&mut sync.config).unwrap().on_demand = false;
        assert!(Arc::new(sync).pin_item(&path).await.is_err());
        let mut sync = engine(temp.path(), "unused");
        assert!(!sync.db.get_item_by_id("doc").await.unwrap().unwrap().pinned);
        Arc::get_mut(&mut sync.config).unwrap().on_demand = false;
        assert!(sync.unpin_item(&path).await.is_err());
        Arc::get_mut(&mut sync.config).unwrap().on_demand = true;
        let sync = Arc::new(sync);
        let mut rx = sync.subscribe();
        sync.clone().pin_item(&path).await.unwrap();
        completion(&mut rx).await;
        let row = sync.db.get_item_by_id("doc").await.unwrap().unwrap();
        assert!(row.pinned && row.sync_state == SyncState::LocalOnly);
        assert_eq!(std::fs::read(&source).unwrap(), b"local");
        assert!(sync
            .db
            .fail_upload(&entry, 1, "failed".into(), None, false)
            .await
            .unwrap());
        sync.clone().pin_item(&path).await.unwrap();
        completion(&mut rx).await;
        let row = sync.db.get_item_by_id("doc").await.unwrap().unwrap();
        assert!(row.pinned && matches!(row.sync_state, SyncState::Error(_)));
        assert_eq!(std::fs::read(&source).unwrap(), b"local");
        for invalid in [
            PathBuf::new(),
            temp.path().join("mount"),
            path.join(".."),
            temp.path().join("mount/missing"),
        ] {
            assert!(sync.clone().pin_item(&invalid).await.is_err());
            assert!(sync.unpin_item(&invalid).await.is_err());
        }
    }
}
