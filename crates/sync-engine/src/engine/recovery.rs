//! Recovery never sends a request to Graph. Failed uploads can outlive both
//! the mount entry and a later edit of the same file.
use super::*;
use crate::db::PendingUpload;
use anyhow::{ensure, Context, Result};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use tempfile::NamedTempFile;

fn private_copy(source: &Path, dir: &Path) -> Result<NamedTempFile> {
    let mut input = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(source)
        .context("cannot open the local upload source")?;
    let before = input.metadata()?;
    ensure!(before.is_file(), "upload source is not a regular file");
    let mut copy = NamedTempFile::new_in(dir).context("cannot create recovery copy")?;
    let bytes = std::io::copy(&mut input, &mut copy)?;
    let after = input.metadata()?;
    ensure!(
        bytes == before.len() && after.len() == bytes && before.modified()? == after.modified()?,
        "upload source changed during recovery"
    );
    copy.as_file().sync_all()?;
    Ok(copy)
}

pub(crate) fn snapshot(source: &Path, dir: &Path) -> Result<String> {
    std::fs::create_dir_all(dir)?;
    let copy = private_copy(source, dir)?;
    let name = copy
        .path()
        .file_name()
        .and_then(|s| s.to_str())
        .context("invalid recovery filename")?
        .to_owned();
    // Persist before committing the reference. A crash can leave an extra
    // copy, but cannot remove the only copy after committing the transaction.
    File::open(dir)?.sync_all()?;
    copy.keep().map_err(|e| e.error)?;
    Ok(name)
}

impl Database {
    /// The initial FUSE upload and a restarted retry use the same durable
    /// history. Losing the queue race means a newer edit owns the bytes.
    pub async fn preserve_conflict(&self, entry: &PendingUpload) -> Result<bool> {
        self.preserve_upload(
            entry,
            entry.attempts.saturating_add(1),
            "File changed on OneDrive".into(),
            true,
        )
        .await
    }

    async fn preserve_upload(
        &self,
        entry: &PendingUpload,
        attempts: u32,
        mut reason: String,
        conflict: bool,
    ) -> Result<bool> {
        let dir = self.recovery_dir.clone();
        let source = entry.source_path.clone();
        let saved = match tokio::task::spawn_blocking(move || snapshot(&source, &dir)).await {
            Ok(Ok(name)) => Some(name),
            _ => {
                reason.push_str(" (snapshot unavailable, check local source)");
                None
            }
        };
        let recorded = self
            .fail_upload(entry, attempts, reason, saved.clone(), conflict)
            .await?;
        if !recorded {
            if let Some(name) = saved {
                let _ = tokio::fs::remove_file(self.recovery_dir.join(name)).await;
            }
        }
        Ok(recorded)
    }
}

impl SyncEngine {
    pub(super) async fn stop_upload(&self, entry: &PendingUpload, attempts: u32, reason: String) {
        match self
            .db
            .preserve_upload(entry, attempts, reason.clone(), false)
            .await
        {
            Ok(true) => {
                let _ = self.event_tx.send(SyncEvent::UploadFailed {
                    name: entry.name.clone(),
                    error: reason,
                });
            }
            Ok(false) => debug!("A newer edit superseded this upload"),
            Err(e) => error!("Could not record failed upload, leaving it queued: {e}"),
        }
    }

    /// One page of (recovery ID, original filename, safe failure description).
    pub async fn failed_uploads(&self, after: i64) -> Result<Vec<(i64, String, String)>> {
        self.db.failed_uploads(after).await
    }

    /// Export to a new local file, leaving the saved copy and record intact.
    pub async fn recover_upload(&self, id: i64, destination: PathBuf) -> Result<()> {
        let source = self.db.recovery_source(id).await?;
        let sync_dir = self.config.sync_dir.clone();
        let recovery_dir = self.db.recovery_dir.clone();
        let cache_dir = self.cache_dir.clone();
        tokio::task::spawn_blocking(move || {
            ensure!(destination.is_absolute(), "use an absolute destination");
            let name = destination
                .file_name()
                .context("missing destination filename")?;
            let parent = destination
                .parent()
                .context("missing destination directory")?
                .canonicalize()
                .context("cannot resolve destination directory")?;
            for dir in [Some(sync_dir), Some(recovery_dir), cache_dir]
                .into_iter()
                .flatten()
            {
                let root = match dir.canonicalize() {
                    Ok(root) => root,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => dir,
                    Err(_) => anyhow::bail!("cannot verify destination"),
                };
                ensure!(
                    !parent.starts_with(root),
                    "choose a destination outside sync and application storage"
                );
            }
            private_copy(&source, &parent)?
                .persist_noclobber(parent.join(name))
                .map_err(|e| e.error)
                .context("cannot save recovery copy, choose a new filename")?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        self.db.mark_exported(id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::tests::test_item;
    use crate::engine::test_support::engine;
    use chrono::Utc;
    use std::fs;
    use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};

    async fn queue(engine: &SyncEngine) -> PendingUpload {
        let path = engine.config.sync_dir.join("doc");
        let mut item = test_item("item", path.to_str().unwrap());
        item.parent_id = Some("parent".into());
        engine.db.upsert_item(&item).await.unwrap();
        let entry = PendingUpload {
            item_id: item.id,
            parent_id: "parent".into(),
            name: item.name,
            source_path: engine.cache_dir.as_ref().unwrap().join("item"),
            attempts: 7,
            next_attempt: Utc::now() - chrono::Duration::seconds(1),
            last_error: None,
        };
        engine.db.enqueue_upload(&entry).await.unwrap();
        entry
    }

    #[tokio::test]
    async fn exhausted_upload_survives_restart_and_later_edits_without_retrying() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(403).set_body_string("mock response"))
            .expect(1)
            .mount(&server)
            .await;
        let first = engine(root, &server.uri());
        let entry = queue(&first).await;
        fs::write(&entry.source_path, b"unsent").unwrap();
        first.db.save_upload_session("item", "mock").await.unwrap();
        let mut events = first.subscribe();
        let _ = first.drain_upload_queue().await;
        assert!(matches!(
            events.try_recv(),
            Ok(SyncEvent::UploadFailed { .. })
        ));
        drop(first);

        let restarted = engine(root, &server.uri());
        let _ = restarted.drain_upload_queue().await;
        assert_eq!(restarted.pending_uploads().await, 0);
        assert!(restarted
            .db
            .get_upload_session("item")
            .await
            .unwrap()
            .is_none());
        assert!(matches!(
            restarted
                .db
                .get_item_by_id("item")
                .await
                .unwrap()
                .unwrap()
                .sync_state,
            SyncState::Error(_)
        ));
        let failures = restarted.failed_uploads(0).await.unwrap();
        assert_eq!(failures.len(), 1);
        let (id, _, reason) = &failures[0];
        assert!(reason.contains("403") && !reason.contains("mock response"));
        fs::write(&entry.source_path, b"later").unwrap();
        restarted.db.delete_item("item").await.unwrap();
        restarted.cleanup_cache().await;
        let copy = root.join("copy");
        restarted.recover_upload(*id, copy.clone()).await.unwrap();
        assert_eq!(fs::read(&copy).unwrap(), b"unsent");
        assert!(restarted.recover_upload(*id, copy).await.is_err());
        assert!(restarted
            .recover_upload(*id, root.join("mount/copy"))
            .await
            .is_err());
        assert!(restarted
            .recover_upload(999, root.join("unknown"))
            .await
            .is_err());
        assert_eq!(restarted.failed_uploads(0).await.unwrap(), failures);
    }

    #[tokio::test]
    async fn unavailable_snapshot_protects_cache_through_unpin_and_cleanup() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let engine = engine(root, "unused");
        let entry = queue(&engine).await;
        fs::write(&entry.source_path, b"unsent").unwrap();
        fs::write(root.join("recovery"), b"blocked").unwrap();
        engine.stop_upload(&entry, 8, "stopped".into()).await;
        engine.unpin_item(&root.join("mount/doc")).await.unwrap();
        engine.db.delete_item("item").await.unwrap();
        engine.cleanup_cache().await;
        assert_eq!(engine.free_up_space().await, 0);
        let records = engine.failed_uploads(0).await.unwrap();
        assert!(records[0].2.contains("snapshot unavailable"));
        engine
            .recover_upload(records[0].0, root.join("copy"))
            .await
            .unwrap();
        assert_eq!(fs::read(root.join("copy")).unwrap(), b"unsent");
    }

    #[tokio::test]
    async fn missing_source_stops_once_and_cannot_report_success() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = engine(tmp.path(), "unused");
        queue(&engine).await;
        let _ = engine.drain_upload_queue().await;
        let _ = engine.drain_upload_queue().await;
        let records = engine.failed_uploads(0).await.unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(engine.pending_uploads().await, 0);
        let copy = tmp.path().join("copy");
        assert!(engine
            .recover_upload(records[0].0, copy.clone())
            .await
            .is_err());
        assert!(!copy.exists());
    }
    #[tokio::test]
    async fn repeated_retry_conflicts_have_independent_exports_after_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(wiremock::matchers::header("if-match", "etag1"))
            .respond_with(ResponseTemplate::new(412))
            .expect(2)
            .mount(&server)
            .await;
        let first = engine(root, &server.uri());
        for bytes in [b"one", b"two"] {
            let entry = queue(&first).await;
            fs::write(&entry.source_path, bytes).unwrap();
            let _ = first.drain_upload_queue().await;
            assert_eq!(first.pending_uploads().await, 0);
        }
        drop(first);
        let restarted = engine(root, &server.uri());
        restarted.cleanup_cache().await;
        restarted.free_up_space().await;
        let conflicts = restarted.conflicts(50).await;
        assert_eq!(conflicts.len(), 2);
        assert_ne!(conflicts[0].1, conflicts[1].1);
        assert_eq!(restarted.conflicts(1).await.len(), 1);
        let failures = restarted.failed_uploads(0).await.unwrap();
        assert_eq!(failures.len(), 2);
        let details = restarted.conflict_details(false).await.unwrap();
        assert_eq!(
            details.iter().map(|row| row.0).collect::<Vec<_>>(),
            vec![failures[1].0, failures[0].0]
        );
        assert_eq!(details[0].1, details[1].1);
        assert_eq!(details[0].2, conflicts[0].1);
        let path = root.join("saved");
        restarted
            .recover_upload(failures[0].0, path.clone())
            .await
            .unwrap();
        assert!(restarted
            .recover_upload(failures[1].0, path.clone())
            .await
            .is_err());
        assert_eq!(fs::read(path).unwrap(), b"one");
        assert_eq!(restarted.conflicts(50).await.len(), 1);
        assert_eq!(
            restarted.conflict_details(true).await.unwrap()[0].0,
            failures[1].0
        );
        restarted
            .recover_upload(failures[1].0, root.join("other"))
            .await
            .unwrap();
        assert_eq!(fs::read(root.join("other")).unwrap(), b"two");
        assert!(restarted.conflicts(50).await.is_empty());
        assert!(restarted.conflict_details(true).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn failed_conflict_snapshot_exposes_no_invented_copy_and_keeps_source() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let engine = engine(root, "unused");
        let entry = queue(&engine).await;
        fs::write(&entry.source_path, b"unsent").unwrap();
        fs::write(root.join("recovery"), b"blocked").unwrap();
        assert!(engine.db.preserve_conflict(&entry).await.unwrap());
        assert_eq!(
            engine.conflicts(50).await,
            vec![(root.join("mount/doc"), String::new())]
        );
        let details = engine.conflict_details(true).await.unwrap();
        assert!(details[0].0 > 0);
        assert_eq!(details[0].2, "");
        assert!(
            !engine
                .db
                .get_item_by_id("item")
                .await
                .unwrap()
                .unwrap()
                .is_placeholder
        );
        assert!(engine
            .db
            .begin_edit("item", &entry.source_path)
            .await
            .is_err());
        engine.unpin_item(&root.join("mount/doc")).await.unwrap();
        assert_eq!(engine.free_up_space().await, 0);
        engine.cleanup_cache().await;
        let id = engine.failed_uploads(0).await.unwrap()[0].0;
        engine
            .recover_upload(id, root.join("export"))
            .await
            .unwrap();
        assert_eq!(fs::read(root.join("export")).unwrap(), b"unsent");
        // Once storage is available again a new write can proceed only
        // after preserving the old version independently.
        fs::remove_file(root.join("recovery")).unwrap();
        engine
            .db
            .begin_edit("item", &entry.source_path)
            .await
            .unwrap();
        fs::write(&entry.source_path, b"later").unwrap();
        engine.recover_upload(id, root.join("again")).await.unwrap();
        assert_eq!(fs::read(root.join("again")).unwrap(), b"unsent");
    }

    #[tokio::test]
    async fn conflict_details_include_legacy_and_limit_newest_records() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let engine = engine(root, "unused");
        let mut item = test_item("legacy", root.join("mount/legacy").to_str().unwrap());
        item.sync_state = SyncState::Conflict;
        engine.db.upsert_item(&item).await.unwrap();
        fs::write(root.join("cache/conflict-legacy"), b"legacy").unwrap();
        assert!(engine.conflict_details(false).await.unwrap().is_empty());
        let legacy = engine.conflict_details(true).await.unwrap();
        assert_eq!(legacy.len(), 1);
        assert_eq!(legacy[0].0, 0);
        assert_eq!(legacy[0].1, item.local_path);
        for _ in 0..52 {
            let entry = queue(&engine).await;
            fs::write(&entry.source_path, b"unsent").unwrap();
            assert!(engine.db.preserve_conflict(&entry).await.unwrap());
        }
        let rows = engine.conflict_details(true).await.unwrap();
        assert_eq!(rows.len(), 50);
        assert!(rows.windows(2).all(|pair| pair[0].0 > pair[1].0));
        assert!(rows.iter().all(|row| row.0 > 0));
        fs::remove_file(&rows[0].2).unwrap();
        assert_eq!(engine.conflict_details(true).await.unwrap()[0].2, "");
    }

    #[tokio::test]
    async fn conflict_details_propagate_database_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = engine(tmp.path(), "unused");
        let conn = rusqlite::Connection::open(tmp.path().join("sync.db")).unwrap();
        conn.execute("DROP TABLE failed_uploads", []).unwrap();
        assert!(engine.conflict_details(true).await.is_err());
        assert!(engine.conflicts(50).await.is_empty());
    }
}
