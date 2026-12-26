//! Row updates for items OneDrive moved or renamed. The files move first; these
//! make the rows match, and replaying them after a crash converges.
use super::Database;
use anyhow::Result;
use rusqlite::{params, Connection};
use std::path::Path;

impl Database {
    /// Point one item's row at its new path and name. Another row that owns the
    /// destination path is evicted, as `upsert_item` does; a queued upload
    /// cannot be evicted and makes the update fail before anything changes.
    pub async fn move_item_path(&self, id: &str, new_path: &Path, new_name: &str) -> Result<()> {
        let id = id.to_owned();
        let new_path = new_path.to_string_lossy().into_owned();
        let new_name = new_name.to_owned();
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            relocate_row(&tx, &id, &new_path, &new_name)?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    /// Move a folder row and everything below it from `old` to `new` in one
    /// transaction, by literal prefix. `forget` names rows that did not move
    /// with the directory; they are dropped so their files count as untracked.
    /// A descendant whose destination is already owned by another row is
    /// dropped the same way instead of evicting that row or aborting. Rows with
    /// a queued upload are never moved, dropped or evicted.
    pub async fn move_folder_rows(
        &self,
        id: &str,
        old: &Path,
        new: &Path,
        new_name: &str,
        forget: &[String],
    ) -> Result<()> {
        let id = id.to_owned();
        let old_prefix = format!("{}/", old.to_string_lossy());
        let new_prefix = format!("{}/", new.to_string_lossy());
        let new = new.to_string_lossy().into_owned();
        let new_name = new_name.to_owned();
        let forget: std::collections::HashSet<String> = forget.iter().cloned().collect();
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let width = old_prefix.chars().count() as i64;
            let below: Vec<(String, String)> = {
                let mut stmt = tx.prepare(
                    "SELECT id, local_path FROM items
                     WHERE substr(local_path, 1, ?1) = ?2
                     AND NOT EXISTS (SELECT 1 FROM upload_queue WHERE item_id = items.id)",
                )?;
                let rows = stmt.query_map(params![width, old_prefix], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?;
                rows.collect::<rusqlite::Result<_>>()?
            };
            for (row_id, path) in below {
                let Some(rest) = path.strip_prefix(&old_prefix) else {
                    continue;
                };
                let destination = format!("{new_prefix}{rest}");
                let taken: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM items WHERE local_path = ?1 AND id != ?2)",
                    params![destination, row_id],
                    |row| row.get(0),
                )?;
                if forget.contains(&row_id) || taken {
                    tx.execute("DELETE FROM local_modes WHERE item_id = ?1", [&row_id])?;
                    tx.execute("DELETE FROM items WHERE id = ?1", [&row_id])?;
                } else {
                    tx.execute(
                        "UPDATE items SET local_path = ?2 WHERE id = ?1",
                        params![row_id, destination],
                    )?;
                }
            }
            relocate_row(&tx, &id, &new, &new_name)?;
            tx.commit()?;
            Ok(())
        })
        .await
    }
}

fn relocate_row(conn: &Connection, id: &str, path: &str, name: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM items WHERE local_path = ?1 AND id != ?2
         AND NOT EXISTS (SELECT 1 FROM upload_queue WHERE item_id = items.id)",
        params![path, id],
    )?;
    conn.execute(
        "UPDATE items SET local_path = ?2, name = ?3 WHERE id = ?1",
        params![id, path, name],
    )?;
    Ok(())
}
