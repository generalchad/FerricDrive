//! Full local sync: what a changed local path means for OneDrive.
//!
//! A filesystem event only says that a path may have changed. What to send is
//! decided from the disk and the tracked row when the path has settled, and
//! nothing on OneDrive is removed unless this device knew its latest revision.

use super::{
    local_content::{current_size_and_mtime, exists},
    local_renames::{folders_from, Rename},
    uploads::{failure_reason, retry_delay, MAX_ATTEMPTS},
    SyncEngine,
};
use crate::{
    db::DbItem,
    state::{SyncEvent, SyncState},
    watcher::{rebase_origin, LocalChange, LocalChanges},
};
use graph_client::GraphError;
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tracing::{debug, error, warn};

/// Wait before trying again when nothing can be sent at all.
pub(super) const PASS_RETRY: Duration = Duration::from_secs(30);

/// What to do with a change that could not be sent.
#[derive(Debug, PartialEq, Eq)]
enum Failure {
    /// OneDrive has something this device has not seen. Repeating the request
    /// cannot help; the next delta settles it under the content rules.
    Unseen,
    /// Offline, throttled or signed out. That says nothing about this change,
    /// so it costs no attempt, and the rest of the pass would fail the same.
    Everything(Duration),
    This,
}

/// What else has to be looked at once a change has been sent.
#[derive(Default)]
struct FollowUp {
    /// Folders whose contents nothing reports.
    list: Vec<PathBuf>,
    /// A folder whose rows moved from the first path to the second.
    moved: Option<(PathBuf, PathBuf)>,
    /// Paths whose items are to be deleted once everything else is settled.
    gone: Vec<LocalChange>,
}

fn classify(error: &anyhow::Error) -> Failure {
    match error.downcast_ref::<GraphError>() {
        Some(GraphError::Conflict | GraphError::Api { status: 409, .. }) => Failure::Unseen,
        Some(e @ GraphError::RateLimited { .. }) => {
            Failure::Everything(e.retry_after().unwrap_or_default().max(PASS_RETRY))
        }
        Some(GraphError::Auth(_) | GraphError::TokenRefresh(_)) => Failure::Everything(PASS_RETRY),
        // Not timeouts: one large file on a slow line must not hold up others.
        Some(GraphError::Http(e)) if e.is_connect() => Failure::Everything(PASS_RETRY),
        _ => Failure::This,
    }
}

/// How long a change has to wait for others that decide what it means.
/// `listed` says whether this pass found folders that are new.
fn must_wait(change: &LocalChange, changes: &LocalChanges, listed: bool) -> Option<Duration> {
    if changes.waits_for_folder(&change.path) {
        return Some(Duration::ZERO);
    }
    if !change.is_gone() {
        return None;
    }
    // What was moved out may turn up in a folder that is new.
    if listed {
        return Some(Duration::ZERO);
    }
    let origin = change.moved_from.as_ref().unwrap_or(&change.path);
    changes.is_moving(origin).then_some(PASS_RETRY)
}

/// Queue what is in a folder: nothing is reported for files that arrived with
/// it.
async fn queue_contents(
    folder: &Path,
    changes: &mut LocalChanges,
    now: Instant,
) -> std::io::Result<()> {
    let mut entries = tokio::fs::read_dir(folder).await?;
    while let Some(entry) = entries.next_entry().await? {
        changes.queue(entry.path(), now);
    }
    Ok(())
}

/// Whether a path is in the synced part of the sync directory. A folder
/// that is excluded takes its contents with it.
pub(super) fn is_sendable_path(
    sync_dir: &Path,
    sync_folders: &[String],
    excluded_patterns: &[String],
    path: &Path,
) -> bool {
    let Ok(relative) = path.strip_prefix(sync_dir) else {
        return false;
    };
    // A rename event carries both names, so the watcher's own filter lets
    // through a temporary or staging name paired with a real one.
    let blocked = relative.components().any(|part| {
        part.as_os_str().to_str().is_none_or(|name| {
            crate::watcher::is_transient_name(name)
                || crate::filters::is_excluded_name(name, excluded_patterns)
        })
    });
    !relative.as_os_str().is_empty()
        && !blocked
        && crate::filters::is_selected_path(sync_dir, sync_folders, path)
}

impl SyncEngine {
    /// Whether a path is in the synced part of the sync directory. A folder
    /// that is excluded takes its contents with it.
    pub(super) fn is_sendable(&self, path: &Path) -> bool {
        is_sendable_path(
            &self.config.sync_dir,
            &self.config.sync_folders,
            &self.config.excluded_patterns,
            path,
        )
    }

    /// Queue tracked files that are not the bytes last synced, for edits made
    /// while nothing was watching. `below` limits this to one folder.
    ///
    /// Size and mtime only pick candidates; the hash decides later. Files that
    /// are missing or untracked are left alone: without an event there is no
    /// telling a deletion from an unmounted disk, or a new file from one that
    /// was kept when OneDrive deleted it.
    pub(super) async fn queue_unsent_edits(
        &self,
        changes: &mut LocalChanges,
        below: Option<&Path>,
        now: Instant,
    ) -> anyhow::Result<()> {
        for file in self.db.tracked_files().await? {
            if below.is_some_and(|folder| !file.path.starts_with(folder)) {
                continue;
            }
            if file.recorded.is_none() && !file.has_remote_hash {
                // Nothing to compare with, so nothing says it was edited.
                continue;
            }
            let current = current_size_and_mtime(&file.path).await;
            if current.is_some() && current != file.recorded {
                changes.queue(file.path, now);
            }
        }
        Ok(())
    }

    /// Send every settled local change to OneDrive. What cannot be sent now
    /// goes back to `changes`.
    pub(super) async fn send_local_changes(&self, changes: &mut LocalChanges, now: Instant) {
        let mut batch = VecDeque::from(changes.take_ready(now));
        let mut listed = false;
        while let Some(mut change) = batch.pop_front() {
            if self.is_paused().await {
                changes.defer(change, now);
                break;
            }
            if let Some(delay) = must_wait(&change, changes, listed) {
                changes.defer(change, now + delay);
                continue;
            }
            if !change.moved_out {
                self.find_origin(&mut change, changes, &mut batch).await;
            }
            let mut follow_up = FollowUp::default();
            let result = self.send_local_change(&change, &mut follow_up).await;
            listed |= !follow_up.list.is_empty();
            self.queue_follow_up(follow_up, &change, changes, &mut batch, now)
                .await;
            if let Err(error) = result {
                self.keep_unsent(change, &error, changes, &mut batch, now)
                    .await;
            }
        }
        for rest in batch {
            changes.defer(rest, now);
        }
    }

    /// Queue what sending `change` has left to look at.
    async fn queue_follow_up(
        &self,
        follow_up: FollowUp,
        change: &LocalChange,
        changes: &mut LocalChanges,
        batch: &mut VecDeque<LocalChange>,
        now: Instant,
    ) {
        if let Some((from, to)) = follow_up.moved {
            changes.folder_moved(&from, &to);
            for later in batch {
                rebase_origin(&mut later.moved_from, &from, &to);
            }
            // The watch on the folder was replaced along with its name.
            if let Err(e) = self.queue_unsent_edits(changes, Some(&to), now).await {
                warn!("Could not check a renamed folder for unsent edits: {e}");
            }
        }
        for gone in follow_up.gone {
            if gone.path == change.path || !changes.is_moving(&gone.path) {
                changes.defer(gone, now);
            }
        }
        for folder in follow_up.list {
            if let Err(e) = queue_contents(&folder, changes, now).await {
                warn!("Could not list a new folder: {}", e.kind());
            }
        }
    }

    /// Decide whether a change that failed is tried again, and when.
    async fn keep_unsent(
        &self,
        mut change: LocalChange,
        error: &anyhow::Error,
        changes: &mut LocalChanges,
        batch: &mut VecDeque<LocalChange>,
        now: Instant,
    ) {
        match classify(error) {
            Failure::Unseen => self.report_failure(&change, error, true).await,
            Failure::Everything(delay) => {
                debug!("Local changes wait: OneDrive cannot be reached");
                changes.defer(change, now + delay);
                for rest in batch.drain(..) {
                    changes.defer(rest, now + delay);
                }
            }
            Failure::This => {
                change.attempts += 1;
                let last = change.attempts >= MAX_ATTEMPTS;
                self.report_failure(&change, error, last).await;
                if !last {
                    let delay = retry_delay(change.attempts).to_std().unwrap_or(PASS_RETRY);
                    changes.defer(change, now + delay);
                }
            }
        }
    }

    /// Recognise a file whose rename was only seen from one end.
    async fn find_origin(
        &self,
        change: &mut LocalChange,
        changes: &mut LocalChanges,
        batch: &mut VecDeque<LocalChange>,
    ) {
        if change.moved_from.is_some() || !self.is_sendable(&change.path) {
            return;
        }
        let mut gone: Vec<PathBuf> = changes.moved_out().map(Path::to_owned).collect();
        for later in batch.iter().filter(|later| later.moved_out) {
            gone.push(later.path.clone());
            gone.extend(later.moved_from.clone());
        }
        if gone.is_empty() {
            return;
        }
        match self.moved_out_origin(&change.path, &gone).await {
            Ok(Some(origin)) => {
                changes.found(&origin);
                batch.retain(|later| later.path != origin);
                change.moved_from = Some(origin);
            }
            Ok(None) => {}
            Err(e) => warn!("Could not look for a renamed file: {e}"),
        }
    }

    /// Mark the item and tell the user, once when it first fails and once when
    /// it is given up.
    async fn report_failure(&self, change: &LocalChange, error: &anyhow::Error, last: bool) {
        let reason = match error.downcast_ref::<GraphError>() {
            Some(GraphError::Conflict) => "OneDrive has a newer version".to_string(),
            Some(GraphError::Api { status: 409, .. }) => "the name is taken on OneDrive".into(),
            Some(e) => failure_reason(e),
            None => error.to_string(),
        };
        error!(
            "Could not send a local change (attempt {}): {reason}",
            change.attempts
        );
        // A rename that failed left the row under its old path.
        for path in [Some(&change.path), change.moved_from.as_ref()] {
            let Some(path) = path else { continue };
            if let Ok(Some(row)) = self.db.get_item_by_path(path).await {
                let state = SyncState::Error(reason.clone());
                if let Err(e) = self.db.set_sync_state(&row.id, &state).await {
                    warn!("Could not mark a failed item: {e}");
                }
                break;
            }
        }
        let name = change.path.file_name().unwrap_or_default();
        let name = name.to_string_lossy();
        // Not `UploadFailed`: that points at the recovery store, while here the
        // user's file is still in its place.
        let message = if last && change.attempts > 0 {
            format!("Gave up sending {name} to OneDrive: {reason}")
        } else if last || change.attempts == 1 {
            format!("Could not send {name} to OneDrive: {reason}")
        } else {
            return;
        };
        if let Err(e) = self.event_tx.send(SyncEvent::Error(message)) {
            warn!("Failed to send Error event: {e}");
        }
    }

    async fn send_local_change(
        &self,
        change: &LocalChange,
        follow_up: &mut FollowUp,
    ) -> anyhow::Result<()> {
        let path = change.path.as_path();
        if !self.is_sendable(path) {
            return Ok(());
        }
        let meta = tokio::fs::symlink_metadata(path).await.ok();
        let real_dir = meta.as_ref().is_some_and(std::fs::Metadata::is_dir);
        let real_file = meta.as_ref().is_some_and(std::fs::Metadata::is_file);
        let mut replaced = None;
        if let (Some(from), true) = (&change.moved_from, exists(path).await) {
            if let Some(parent) = path.parent() {
                self.ensure_folders(parent, &mut follow_up.list).await?;
            }
            match self.send_local_rename(from, path).await? {
                Rename::Sent if real_dir => {
                    follow_up.moved = Some((from.clone(), path.to_owned()));
                    return Ok(());
                }
                // Its contents are sent as new, below folders that may exist.
                Rename::Refused if real_dir => follow_up.list.extend(folders_from(path).await),
                Rename::Replaced => {
                    if real_dir {
                        follow_up.list.extend(folders_from(path).await);
                    }
                    replaced = Some(from);
                }
                // An unsent edit travels with its file.
                _ => {}
            }
        }
        if real_dir {
            self.ensure_folders(path, &mut follow_up.list).await?;
        } else if real_file {
            if let Some(parent) = path.parent() {
                self.ensure_folders(parent, &mut follow_up.list).await?;
            }
            self.upload_if_unsent(path).await?;
        } else if change.removed || change.moved_out {
            for gone in [Some(&change.path), change.moved_from.as_ref()]
                .into_iter()
                .flatten()
            {
                self.send_gone(gone, change, follow_up).await?;
            }
        }
        // Only now that its content is on OneDrive under the other name.
        follow_up.gone.extend(replaced.map(|from| LocalChange {
            path: from.clone(),
            moved_out: true,
            ..Default::default()
        }));
        Ok(())
    }

    /// Delete what was at `path` when `change` took it away.
    ///
    /// Deleting a folder reports everything in it, but moving it away reports
    /// only the folder, and so does deleting it under a name not yet sent. Its contents are queued then, because each of them is
    /// deleted against its own revision.
    async fn send_gone(
        &self,
        path: &Path,
        change: &LocalChange,
        follow_up: &mut FollowUp,
    ) -> anyhow::Result<()> {
        let reported = change.removed && path == change.path;
        let below = self.db.items_below(path).await?;
        if reported || below.is_empty() || exists(path).await {
            return self.send_local_delete(path).await;
        }
        let paths = below.into_iter().map(|row| row.local_path);
        follow_up
            .gone
            .extend(paths.chain([path.to_owned()]).map(|path| LocalChange {
                path,
                removed: true,
                moved_out: true,
                ..Default::default()
            }));
        Ok(())
    }

    /// Delete the OneDrive copy of a path the user deleted here.
    ///
    /// A newer revision, or a folder that still holds something on OneDrive,
    /// is content this device never had: it stays, and comes back locally.
    async fn send_local_delete(&self, path: &Path) -> anyhow::Result<()> {
        let _layout = self.local_layout.lock().await;
        // Without the verified sync directory every path looks deleted.
        if !self.sync_root_present().await? {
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
