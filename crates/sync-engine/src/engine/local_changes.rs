//! Full local sync: what a changed local path means for OneDrive.
//!
//! A filesystem event only says that a path may have changed. What to send is
//! decided from the disk and the tracked row when the path has settled, and
//! nothing on OneDrive is removed unless this device knew its latest revision.

use super::local_content::exists;
use super::*;

impl SyncEngine {
    /// Whether a path is in the synced part of the sync directory. A folder
    /// that is excluded takes its contents with it.
    fn is_sendable(&self, path: &Path) -> bool {
        let Ok(relative) = path.strip_prefix(&self.config.sync_dir) else {
            return false;
        };
        // A rename event carries both names, so the watcher's own filter lets
        // through a temporary or staging name paired with a real one.
        let blocked = relative.components().any(|part| {
            part.as_os_str().to_str().is_none_or(|name| {
                crate::watcher::is_transient_name(name)
                    || crate::filters::is_excluded_name(name, &self.config.excluded_patterns)
            })
        });
        !relative.as_os_str().is_empty() && !blocked && self.is_selected(path)
    }

    /// Send one settled local change to OneDrive. Returns further paths to
    /// look at: the contents of folders OneDrive did not have, since nothing
    /// is reported for files that arrived together with their folder.
    pub(super) async fn handle_local_change(&self, change: &LocalChange) -> Vec<PathBuf> {
        let path = change.path.as_path();
        if self.is_paused().await || !self.is_sendable(path) {
            return Vec::new();
        }

        let mut new_folders = Vec::new();
        let result = self.send_local_change(change, &mut new_folders).await;
        if let Err(e) = result {
            error!("Could not send a local change: {e}");
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            self.report(format!("Could not send {name} to OneDrive: {e}"));
        }

        let mut further = Vec::new();
        for folder in new_folders {
            match std::fs::read_dir(&folder) {
                Ok(entries) => further.extend(entries.flatten().map(|entry| entry.path())),
                Err(e) => warn!("Could not list a new folder: {}", e.kind()),
            }
        }
        further
    }

    async fn send_local_change(
        &self,
        change: &LocalChange,
        new_folders: &mut Vec<PathBuf>,
    ) -> anyhow::Result<()> {
        let path = change.path.as_path();
        let real_dir = tokio::fs::symlink_metadata(path)
            .await
            .is_ok_and(|m| m.is_dir());
        if real_dir {
            self.ensure_folders(path, new_folders).await?;
        } else if path.is_file() {
            if let Some(parent) = path.parent() {
                self.ensure_folders(parent, new_folders).await?;
            }
            self.upload_if_unsent(path).await?;
        } else if change.removed {
            self.send_local_delete(path).await?;
        }
        Ok(())
    }

    fn report(&self, message: String) {
        if let Err(e) = self.event_tx.send(SyncEvent::Error(message)) {
            warn!("Failed to send Error event: {e}");
        }
    }

    /// Delete the OneDrive copy of a path the user deleted here.
    ///
    /// A newer revision, or a folder that still holds something on OneDrive,
    /// is content this device never had: it stays, and comes back locally.
    async fn send_local_delete(&self, path: &Path) -> anyhow::Result<()> {
        let _layout = self.local_layout.lock().await;
        // Without the sync directory every path looks deleted.
        if !self.config.sync_dir.is_dir() {
            return Ok(());
        }
        let Some(found) = self.db.get_item_by_path(path).await? else {
            return Ok(());
        };
        let _guard = self.item_lock(&found.id).lock_owned().await;
        // A sync that held the lock may have moved the item or restored the
        // file. Only an item that is still missing from its own path counts.
        let Some(row) = self.db.get_item_by_id(&found.id).await? else {
            return Ok(());
        };
        if row.local_path != path
            || row.is_placeholder
            || exists(path).await
            || self.db.queued_upload_ids().await?.contains(&row.id)
        {
            return Ok(());
        }

        let deleted = if row.is_folder {
            // Its contents are deleted one by one, each against its own
            // revision. Anything still tracked was refused or is yet to go.
            anyhow::ensure!(
                self.db.items_below(path).await?.is_empty(),
                "some of its contents are still there"
            );
            self.delete_remote_folder(&row).await
        } else {
            let etag = row
                .etag
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("its OneDrive revision is unknown"))?;
            self.graph.delete_item_if_match(&row.id, Some(etag)).await
        };
        match deleted {
            // Already gone is what the user asked for.
            Ok(()) | Err(GraphError::NotFound(_)) => self.db.delete_item(&row.id).await,
            Err(e) => {
                let message = "Could not delete from OneDrive".to_string();
                self.db
                    .set_sync_state(&row.id, &SyncState::Error(message))
                    .await?;
                if row.is_folder && matches!(e, GraphError::Conflict) {
                    // It holds something this device never had, so the folder
                    // comes back rather than vanishing only here.
                    tokio::fs::create_dir_all(path).await?;
                }
                Err(e.into())
            }
        }
    }

    /// Deleting a folder takes everything in it along, including items this
    /// device never listed or excludes. A folder's ETag does not cover its
    /// children, so ask what is left first.
    async fn delete_remote_folder(&self, row: &DbItem) -> Result<(), GraphError> {
        if !self.graph.list_children(&row.id).await?.is_empty() {
            return Err(GraphError::Conflict);
        }
        self.graph.delete_item(&row.id).await
    }
}
