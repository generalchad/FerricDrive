//! Full local sync keeps real files in the sync directory, so the database
//! must know which local bytes OneDrive already has. Only those may be
//! replaced or removed when the remote changes.
use super::{row_to_item, write_item, Database, DbItem};
use anyhow::Result;
use rusqlite::{params, Connection};
use std::path::{Path, PathBuf};

/// What a local file looked like when its bytes were last known to match
/// OneDrive. `hash` is the QuickXorHash of the local bytes, so the record
/// works for items Graph reports without a hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalFile {
    pub size: u64,
    pub mtime_ns: i64,
    pub hash: String,
    /// True when Graph is known to hold exactly these bytes. False when the
    /// bytes were sent but Graph reported different content (some accounts
    /// rewrite Office files on upload): they are not unsent, but they are not
    /// recoverable either, so only the former question may use this record.
    pub verified: bool,
}

/// A tracked local file and what is known about its last synced bytes.
pub struct TrackedFile {
    pub path: PathBuf,
    /// Size and mtime recorded with those bytes.
    pub recorded: Option<(u64, i64)>,
    /// Graph reported a hash, so the bytes can be compared without a record.
    pub has_remote_hash: bool,
}

impl Database {
    /// Every file full local sync tracks, except queued uploads, which have
    /// their own worker.
    pub async fn tracked_files(&self) -> Result<Vec<TrackedFile>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT i.local_path, i.quick_xor_hash IS NOT NULL, f.size, f.mtime_ns
                 FROM items i LEFT JOIN local_files f ON f.item_id = i.id
                 WHERE i.is_folder = 0 AND i.is_placeholder = 0
                   AND NOT EXISTS (SELECT 1 FROM upload_queue WHERE item_id = i.id)",
            )?;
            let rows = stmt.query_map([], |row| {
                let size: Option<i64> = row.get(2)?;
                let mtime: Option<i64> = row.get(3)?;
                Ok(TrackedFile {
                    path: PathBuf::from(row.get::<_, String>(0)?),
                    recorded: size.zip(mtime).map(|(s, m)| (s.max(0) as u64, m)),
                    has_remote_hash: row.get(1)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
        .await
    }

    pub(super) fn migrate_v5(conn: &Connection) -> Result<()> {
        // No foreign key: `items` rows are rewritten and moved by several
        // paths, so the trigger is what ties this table's lifetime to its row.
        conn.execute_batch(
            "CREATE TABLE local_files (
                 item_id  TEXT PRIMARY KEY,
                 size     INTEGER NOT NULL,
                 mtime_ns INTEGER NOT NULL,
                 hash     TEXT NOT NULL,
                 verified INTEGER NOT NULL
             );
             CREATE TRIGGER items_delete_local_file AFTER DELETE ON items
             BEGIN
                 DELETE FROM local_files WHERE item_id = OLD.id;
             END;",
        )?;
        Ok(())
    }

    pub async fn local_file(&self, id: &str) -> Result<Option<LocalFile>> {
        let id = id.to_owned();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT size, mtime_ns, hash, verified FROM local_files WHERE item_id = ?1",
            )?;
            let mut rows = stmt.query([&id])?;
            match rows.next()? {
                Some(row) => Ok(Some(LocalFile {
                    size: row.get::<_, i64>(0)?.max(0) as u64,
                    mtime_ns: row.get(1)?,
                    hash: row.get(2)?,
                    verified: row.get::<_, i64>(3)? != 0,
                })),
                None => Ok(None),
            }
        })
        .await
    }

    /// Record what an item's local bytes are, leaving its row alone. Does
    /// nothing if the row is gone, so no record can outlive it.
    pub async fn record_local_file(&self, id: &str, file: &LocalFile) -> Result<()> {
        let (id, file) = (id.to_owned(), file.clone());
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT OR REPLACE INTO local_files (item_id, size, mtime_ns, hash, verified)
                 SELECT id, ?2, ?3, ?4, ?5 FROM items WHERE id = ?1",
                params![
                    id,
                    file.size as i64,
                    file.mtime_ns,
                    file.hash,
                    file.verified
                ],
            )?;
            Ok(())
        })
        .await
    }

    /// Record the item and what its local bytes were in one transaction.
    ///
    /// `None` forgets any earlier record: the caller can no longer vouch that
    /// the local bytes match the revision just stored, and a stale record
    /// would let the old bytes pass for the new revision's base.
    pub async fn upsert_item_with_local_file(
        &self,
        item: &DbItem,
        local: Option<&LocalFile>,
    ) -> Result<()> {
        let item = item.clone();
        let local = local.cloned();
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            write_item(conn, &item)?;
            match &local {
                Some(file) => {
                    conn.execute(
                        "INSERT INTO local_files (item_id, size, mtime_ns, hash, verified)
                         VALUES (?1, ?2, ?3, ?4, ?5)
                         ON CONFLICT(item_id) DO UPDATE SET
                             size = excluded.size,
                             mtime_ns = excluded.mtime_ns,
                             hash = excluded.hash,
                             verified = excluded.verified",
                        params![
                            item.id,
                            file.size as i64,
                            file.mtime_ns,
                            file.hash,
                            file.verified
                        ],
                    )?;
                }
                None => {
                    conn.execute("DELETE FROM local_files WHERE item_id = ?1", [&item.id])?;
                }
            }
            tx.commit()?;
            Ok(())
        })
        .await
    }

    /// Everything strictly below `folder`, ordered by path.
    ///
    /// Matched by literal prefix, not GLOB: folder names come from the user's
    /// drive and may contain `*`, `?` or `[`.
    pub async fn items_below(&self, folder: &Path) -> Result<Vec<DbItem>> {
        let prefix = format!("{}/", folder.to_string_lossy());
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, local_path, name, parent_id, etag, ctag, size,
                        modified_at, created_at, sha1_hash, quick_xor_hash,
                        is_folder, is_placeholder, sync_state, pinned
                 FROM items WHERE substr(local_path, 1, ?1) = ?2
                 ORDER BY local_path",
            )?;
            let rows = stmt.query_map(params![prefix.chars().count() as i64, prefix], |row| {
                Ok(row_to_item(row))
            })?;
            rows.map(|row| row?).collect()
        })
        .await
    }

    /// Forget every row strictly below `folder` in one transaction. Rows with
    /// a queued upload stay: their cache file is an unsent edit.
    pub async fn delete_items_below(&self, folder: &Path) -> Result<usize> {
        let prefix = format!("{}/", folder.to_string_lossy());
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let width = prefix.chars().count() as i64;
            // Same predicate twice: modes go first, while the ids can still be
            // looked up. Deleting the rows fires the local_files trigger.
            tx.execute(
                "DELETE FROM local_modes WHERE item_id IN (
                     SELECT id FROM items WHERE substr(local_path, 1, ?1) = ?2
                     AND NOT EXISTS (SELECT 1 FROM upload_queue WHERE item_id = items.id))",
                params![width, prefix],
            )?;
            let removed = tx.execute(
                "DELETE FROM items WHERE substr(local_path, 1, ?1) = ?2
                 AND NOT EXISTS (SELECT 1 FROM upload_queue WHERE item_id = items.id)",
                params![width, prefix],
            )?;
            tx.commit()?;
            Ok(removed)
        })
        .await
    }
}
