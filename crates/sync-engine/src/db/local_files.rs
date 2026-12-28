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

/// A tracked local item (file or folder) for offline-change detection.
#[derive(Debug, Clone)]
pub struct TrackedItem {
    pub path: PathBuf,
    pub is_folder: bool,
    /// Size and mtime recorded with the last synced bytes (files only).
    pub recorded: Option<(u64, i64)>,
    /// Graph reported a hash, so the bytes can be compared without a record.
    pub has_remote_hash: bool,
}

/// A local file or folder kept on disk when its OneDrive row was removed or
/// moved away, so a restart does not mistake it for a new offline creation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptLocal {
    pub path: PathBuf,
    pub is_folder: bool,
    pub size: Option<u64>,
    pub mtime_ns: Option<i64>,
    pub hash: Option<String>,
}

impl KeptLocal {
    pub fn folder(path: &Path) -> Self {
        Self {
            path: path.to_owned(),
            is_folder: true,
            size: None,
            mtime_ns: None,
            hash: None,
        }
    }

    pub fn file(path: &Path, file: &LocalFile) -> Self {
        Self {
            path: path.to_owned(),
            is_folder: false,
            size: Some(file.size),
            mtime_ns: Some(file.mtime_ns),
            hash: Some(file.hash.clone()),
        }
    }

    pub fn unknown(path: &Path) -> Self {
        Self {
            path: path.to_owned(),
            is_folder: false,
            size: None,
            mtime_ns: None,
            hash: None,
        }
    }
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

    /// Every file and folder full local sync tracks (excluding placeholders,
    /// unsent `_local_*` rows, and queued uploads).
    pub async fn tracked_items(&self) -> Result<Vec<TrackedItem>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT i.local_path, i.is_folder, i.quick_xor_hash IS NOT NULL, f.size, f.mtime_ns
                 FROM items i LEFT JOIN local_files f ON f.item_id = i.id
                 WHERE i.is_placeholder = 0
                   AND i.id NOT LIKE '_local_%'
                   AND NOT EXISTS (SELECT 1 FROM upload_queue WHERE item_id = i.id)",
            )?;
            let rows = stmt.query_map([], |row| {
                let size: Option<i64> = row.get(3)?;
                let mtime: Option<i64> = row.get(4)?;
                Ok(TrackedItem {
                    path: PathBuf::from(row.get::<_, String>(0)?),
                    is_folder: row.get::<_, i64>(1)? != 0,
                    recorded: size.zip(mtime).map(|(s, m)| (s.max(0) as u64, m)),
                    has_remote_hash: row.get(2)?,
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

    pub(super) fn migrate_v6(conn: &Connection) -> Result<()> {
        // `local_sync_root` pairs the database with a marker file inside
        // sync_dir so an unmounted or replaced disk cannot look like offline
        // deletions. `kept_local` records files/folders intentionally left on
        // disk after a remote deletion or move; triggers clear an entry once
        // the path becomes tracked again.
        conn.execute_batch(
            "CREATE TABLE local_sync_root (
                 id       INTEGER PRIMARY KEY CHECK (id = 1),
                 sync_dir TEXT NOT NULL,
                 token    TEXT NOT NULL
             );
             CREATE TABLE kept_local (
                 local_path TEXT PRIMARY KEY,
                 is_folder  INTEGER NOT NULL,
                 size       INTEGER,
                 mtime_ns   INTEGER,
                 hash       TEXT
             );
             CREATE TRIGGER items_insert_clear_kept AFTER INSERT ON items
             BEGIN
                 DELETE FROM kept_local WHERE local_path = NEW.local_path;
             END;
             CREATE TRIGGER items_update_clear_kept AFTER UPDATE OF local_path ON items
             BEGIN
                 DELETE FROM kept_local WHERE local_path = NEW.local_path;
             END;",
        )?;
        Ok(())
    }

    pub async fn local_sync_root(&self) -> Result<Option<(PathBuf, String)>> {
        self.with_conn(|conn| {
            let mut stmt =
                conn.prepare_cached("SELECT sync_dir, token FROM local_sync_root WHERE id = 1")?;
            let mut rows = stmt.query([])?;
            match rows.next()? {
                Some(row) => Ok(Some((
                    PathBuf::from(row.get::<_, String>(0)?),
                    row.get::<_, String>(1)?,
                ))),
                None => Ok(None),
            }
        })
        .await
    }

    pub async fn set_local_sync_root(&self, sync_dir: &Path, token: &str) -> Result<()> {
        let sync_dir = sync_dir.to_string_lossy().into_owned();
        let token = token.to_owned();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO local_sync_root (id, sync_dir, token)
                 VALUES (1, ?1, ?2)
                 ON CONFLICT(id) DO UPDATE SET
                     sync_dir = excluded.sync_dir,
                     token    = excluded.token",
                params![sync_dir, token],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn record_kept_local(&self, kept: &KeptLocal) -> Result<()> {
        let kept = kept.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO kept_local (local_path, is_folder, size, mtime_ns, hash)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(local_path) DO UPDATE SET
                     is_folder = excluded.is_folder,
                     size      = excluded.size,
                     mtime_ns  = excluded.mtime_ns,
                     hash      = excluded.hash",
                params![
                    kept.path.to_string_lossy().into_owned(),
                    kept.is_folder as i64,
                    kept.size.map(|s| s as i64),
                    kept.mtime_ns,
                    kept.hash
                ],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn all_kept_local(&self) -> Result<Vec<KeptLocal>> {
        self.with_conn(|conn| {
            let mut stmt =
                conn.prepare("SELECT local_path, is_folder, size, mtime_ns, hash FROM kept_local")?;
            let rows = stmt.query_map([], |row| {
                let size: Option<i64> = row.get(2)?;
                Ok(KeptLocal {
                    path: PathBuf::from(row.get::<_, String>(0)?),
                    is_folder: row.get::<_, i64>(1)? != 0,
                    size: size.map(|s| s.max(0) as u64),
                    mtime_ns: row.get(3)?,
                    hash: row.get(4)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
        .await
    }

    pub async fn delete_kept_local(&self, paths: &[PathBuf]) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let paths = paths.to_vec();
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            {
                let mut stmt = tx.prepare("DELETE FROM kept_local WHERE local_path = ?1")?;
                for path in paths {
                    stmt.execute([path.to_string_lossy().into_owned()])?;
                }
            }
            tx.commit()?;
            Ok(())
        })
        .await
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
