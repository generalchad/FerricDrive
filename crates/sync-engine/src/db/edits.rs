//! A FUSE write is protected before changing bytes. Only the last dirty
//! handle's close makes it eligible for automatic upload. The retry worker
//! never competes with the live mount's debounce timer.
use super::*;
use rusqlite::OptionalExtension;

impl Database {
    pub(super) fn migrate_v3(conn: &Connection) -> Result<()> {
        conn.execute_batch(
            "ALTER TABLE upload_queue ADD COLUMN phase TEXT NOT NULL DEFAULT 'retry'
                 CHECK (phase IN ('writing','waiting','retry','interrupted'));
             CREATE INDEX upload_phase ON upload_queue(phase, next_attempt);",
        )?;
        Ok(())
    }

    /// If the recovery directory was unavailable, the old cache file is
    /// still the only copy. Retry preservation before allowing its replacement.
    pub async fn secure_failed_source(&self, id: &str) -> Result<()> {
        let id = id.to_owned();
        let dir = self.recovery_dir.clone();
        self.with_conn(move |conn| {
            let source: Option<String> = conn.query_row(
                "SELECT source_path FROM failed_uploads WHERE item_id=?1 AND snapshot IS NULL LIMIT 1",
                [&id], |row| row.get(0)).optional()?;
            if let Some(source) = source {
                let name = crate::engine::snapshot(Path::new(&source),&dir)?;
                conn.execute("UPDATE failed_uploads SET snapshot=?2
                    WHERE item_id=?1 AND snapshot IS NULL AND source_path=?3",
                    params![id,name,source])?;
            }
            Ok(())
        }).await
    }

    pub async fn begin_edit(&self, id: &str, source: &Path) -> Result<()> {
        let id = id.to_owned();
        self.secure_failed_source(&id).await?;
        let source = source.to_str().context("invalid cache path")?.to_owned();
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            anyhow::ensure!(
                std::fs::symlink_metadata(&source)?.is_file(),
                "missing cache file"
            );
            let inserted = tx.execute(
                "INSERT OR REPLACE INTO upload_queue
                 (item_id, parent_id, name, source_path, attempts, next_attempt, phase)
                 SELECT id, parent_id, name, ?2, 0, ?3, 'writing' FROM items
                 WHERE id=?1 AND parent_id IS NOT NULL AND is_placeholder=0
                 AND NOT EXISTS (SELECT 1 FROM upload_queue WHERE item_id=?1 AND phase='interrupted')
                 AND NOT EXISTS (SELECT 1 FROM failed_uploads WHERE item_id=?1 AND snapshot IS NULL)",
                params![id, source, Utc::now().to_rfc3339()],
            )?;
            anyhow::ensure!(inserted == 1, "cannot identify local edit");
            tx.execute("DELETE FROM upload_sessions WHERE item_id=?1", [&id])?;
            tx.execute(
                "UPDATE items SET sync_state='local_only' WHERE id=?1",
                [&id],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn close_edit(&self, id: &str) -> Result<bool> {
        let id = id.to_owned();
        self.with_conn(move |conn| {
            Ok(conn.execute(
                "UPDATE upload_queue SET phase='waiting', next_attempt=?2
                 WHERE item_id=?1 AND phase='writing'",
                params![id, Utc::now().to_rfc3339()],
            )? == 1)
        })
        .await
    }

    /// Called once, before starting any workers or accepting mount requests.
    pub(crate) async fn restart_edits(&self) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE upload_queue SET phase=CASE WHEN phase='writing' THEN 'interrupted'
                 ELSE 'retry' END, next_attempt=?1 WHERE phase IN ('waiting','writing')",
                [Utc::now().to_rfc3339()],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn waiting_edit(&self, id: &str) -> Result<Option<PendingUpload>> {
        let id = id.to_owned();
        self.with_conn(move |conn| {
            Ok(conn
                .query_row(
                    "SELECT item_id,parent_id,name,source_path,attempts,next_attempt,last_error
                 FROM upload_queue WHERE item_id=?1 AND phase='waiting'",
                    [id],
                    read_upload,
                )
                .optional()?)
        })
        .await
    }

    pub(crate) async fn retry_phase(&self, entry: &PendingUpload) -> Result<Option<String>> {
        let entry = entry.clone();
        self.with_conn(move |conn| {
            Ok(conn.query_row(
                "SELECT phase FROM upload_queue WHERE item_id=?1 AND next_attempt=?2 AND attempts=?3",
                params![entry.item_id,entry.next_attempt.to_rfc3339(),entry.attempts],
                |r| r.get(0)).optional()?)
        }).await
    }

    /// Compare the attempt as well as the ID. A later save owns its own timer
    /// and must survive an old request returning after the new write.
    pub async fn retry_edit(
        &self,
        entry: &PendingUpload,
        delay: chrono::Duration,
        reason: String,
    ) -> Result<()> {
        let entry = entry.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE upload_queue SET attempts=attempts+1, next_attempt=?4, last_error=?5, phase='retry'
                 WHERE item_id=?1 AND next_attempt=?2 AND attempts=?3",
                params![entry.item_id,entry.next_attempt.to_rfc3339(),entry.attempts,
                        (Utc::now()+delay).to_rfc3339(),reason])?;
            Ok(())
        }).await
    }

    /// Publish the new identity and retire the matching queue entry together.
    /// The old cache name stays protected until the server has the bytes.
    pub async fn finish_edit(&self, entry: &PendingUpload, item: &DbItem) -> Result<bool> {
        let entry = entry.clone();
        let item = item.clone();
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            if tx.execute(
                "DELETE FROM upload_queue WHERE item_id=?1 AND next_attempt=?2 AND attempts=?3",
                params![
                    entry.item_id,
                    entry.next_attempt.to_rfc3339(),
                    entry.attempts
                ],
            )? == 0
            {
                return Ok(false);
            }
            let changed = tx.execute(
                "UPDATE items SET id=?2, size=?3, etag=?4, ctag=?5, modified_at=?6,
                 is_placeholder=0, sync_state='synced' WHERE id=?1",
                params![
                    entry.item_id,
                    item.id,
                    i64::try_from(item.size)?,
                    item.etag,
                    item.ctag,
                    item.modified_at.map(|d| d.to_rfc3339())
                ],
            )?;
            anyhow::ensure!(changed == 1, "missing upload target");
            tx.execute(
                "UPDATE local_modes SET item_id=?2 WHERE item_id=?1",
                params![entry.item_id, item.id],
            )?;
            tx.execute(
                "DELETE FROM upload_sessions WHERE item_id=?1",
                [entry.item_id],
            )?;
            tx.commit()?;
            Ok(true)
        })
        .await
    }

    /// Only explicit unlink/replacement through the mount cancels work.
    pub async fn unlink_item(&self, id: &str) -> Result<()> {
        let id = id.to_owned();
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let protected: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM failed_uploads WHERE item_id=?1 AND snapshot IS NULL)",
                [&id],
                |row| row.get(0),
            )?;
            anyhow::ensure!(!protected, "cache is the only recovery copy");
            tx.execute("DELETE FROM upload_queue WHERE item_id=?1", [&id])?;
            tx.execute("DELETE FROM upload_sessions WHERE item_id=?1", [&id])?;
            tx.execute("DELETE FROM local_modes WHERE item_id=?1", [&id])?;
            tx.execute("DELETE FROM items WHERE id=?1", [&id])?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    /// A candidate list can be stale by the time eviction reaches this file.
    /// Serialize the final check and unlink with begin_edit.
    pub(crate) async fn evict_cache_file(&self, id: &str, path: &Path) -> Result<bool> {
        let id = id.to_owned();
        let path = path.to_owned();
        self.with_conn(move |conn| evict_cache_file_locked(conn, &id, &path))
            .await
    }
}

// with_conn runs this on Tokio's blocking pool. Keep the unlink inside
// the critical section so a new edit cannot start after the final check.
fn evict_cache_file_locked(conn: &Connection, id: &str, path: &Path) -> Result<bool> {
    let protected: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM upload_queue WHERE item_id=?1)
         OR EXISTS(SELECT 1 FROM failed_uploads WHERE item_id=?1 AND snapshot IS NULL)
         OR EXISTS(SELECT 1 FROM items WHERE id=?1 AND pinned=1)",
        [id],
        |r| r.get(0),
    )?;
    if protected || id.starts_with("_local_") || id.starts_with("conflict-") {
        return Ok(false);
    }
    match std::fs::remove_file(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        other => other?,
    }
    conn.execute(
        "UPDATE items SET is_placeholder=1,
         sync_state=CASE WHEN sync_state='conflict' THEN sync_state ELSE 'cloud_only' END
         WHERE id=?1",
        [id],
    )?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::super::tests::{open_temp_db, test_item};

    #[tokio::test]
    async fn a_new_save_survives_stale_completions_delta_and_eviction() {
        let (root, db) = open_temp_db();
        let path = root.path().join("item");
        std::fs::write(&path, b"local").unwrap();
        let mut item = test_item("item", "/sync/doc");
        item.parent_id = Some("root".into());
        db.upsert_item(&item).await.unwrap();
        db.begin_edit("item", &path).await.unwrap();
        assert!(db.close_edit("item").await.unwrap());
        let old = db.waiting_edit("item").await.unwrap().unwrap();
        db.begin_edit("item", &path).await.unwrap();
        db.close_edit("item").await.unwrap();
        item.etag = Some("changed".into());
        db.upsert_items_batch(vec![item.clone(), test_item("other", "/sync/doc")])
            .await
            .unwrap();
        db.delete_item("item").await.unwrap();
        assert!(!db.finish_edit(&old, &item).await.unwrap());
        db.retry_edit(&old, chrono::Duration::zero(), "failure".into())
            .await
            .unwrap();
        assert!(!db.evict_cache_file("item", &path).await.unwrap());
        assert_eq!(
            db.get_item_by_id("item")
                .await
                .unwrap()
                .unwrap()
                .etag
                .as_deref(),
            Some("etag1")
        );
        assert!(db.waiting_edit("item").await.unwrap().is_some());
        assert_eq!(std::fs::read(path).unwrap(), b"local");
    }
}
