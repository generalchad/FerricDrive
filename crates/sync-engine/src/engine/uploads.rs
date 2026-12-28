//! Retry loop for uploads that did not succeed the first time.
//!
//! Without this, a failed upload was logged and forgotten: the user's edit
//! stayed in the local cache while the database still claimed the file was
//! synced, so the app quietly disagreed with the server about the user's data.

use super::*;
use crate::db::PendingUpload;

/// How often the queue is inspected. Individual entries carry their own
/// `next_attempt`, so this only bounds how promptly a due retry starts.
const DRAIN_INTERVAL_SECS: u64 = 15;

/// Most entries attempted per pass, so one large backlog cannot starve
/// everything else the engine does.
pub(super) const BATCH: usize = 8;

/// After this many failures an upload stops being retried automatically and is
/// reported to the user instead. Something is wrong that waiting will not fix.
pub const MAX_ATTEMPTS: u32 = 8;

/// Backoff before attempt number `attempts`: 30s, 1m, 2m, … capped at 30m.
pub fn retry_delay(attempts: u32) -> chrono::Duration {
    const BASE_SECS: i64 = 30;
    const MAX_SECS: i64 = 30 * 60;
    let secs = BASE_SECS
        .saturating_mul(1i64 << attempts.min(10))
        .min(MAX_SECS);
    chrono::Duration::seconds(secs)
}

/// Delay before the next retry, honoring a server-requested throttle delay
/// when it is longer than our own backoff.
pub fn upload_retry_delay(attempts: u32, error: &GraphError) -> chrono::Duration {
    let backoff = retry_delay(attempts);
    let server = error
        .retry_after()
        .and_then(|delay| chrono::Duration::from_std(delay).ok())
        .unwrap_or_else(chrono::Duration::zero);
    backoff.max(server)
}

/// Why Graph did not take a change, fit for logs and notifications: its own
/// messages can contain response bodies and session URLs.
pub(super) fn failure_reason(error: &GraphError) -> String {
    match error {
        GraphError::RateLimited { .. } => "OneDrive is limiting requests".into(),
        GraphError::Api { status, .. } => format!("Upload failed (HTTP {status})"),
        GraphError::Auth(_) | GraphError::TokenRefresh(_) => "Authentication failed".into(),
        GraphError::Io(_) => "Local file access failed".into(),
        _ => "Upload unsuccessful".into(),
    }
}

impl PendingUpload {
    /// Adopt the server ID only after committing a successful upload.
    /// Linking first prevents a collision from replacing either cache file.
    pub async fn adopt_cache_file(&self, new_id: &str) -> std::io::Result<()> {
        if self.item_id == new_id {
            return Ok(());
        }
        let dest = self.source_path.with_file_name(new_id);
        tokio::fs::hard_link(&self.source_path, dest).await?;
        tokio::fs::remove_file(&self.source_path).await
    }
}

impl SyncEngine {
    /// Uploads still waiting to succeed.
    pub async fn pending_uploads(&self) -> usize {
        self.db.pending_upload_count().await.unwrap_or(0)
    }

    /// Background loop draining the upload queue.
    pub(super) async fn upload_retry_loop(self: Arc<Self>) {
        let interval = std::time::Duration::from_secs(DRAIN_INTERVAL_SECS);
        let mut wait = interval;
        loop {
            tokio::time::sleep(wait).await;
            wait = interval;
            if self.is_paused().await {
                continue;
            }
            if let Some(delay) = self.drain_upload_queue().await {
                wait = interval.max(delay);
            }
        }
    }

    /// Attempt every upload whose retry time has arrived.
    ///
    /// Returns the server-requested delay when Graph throttled this pass; the
    /// pass ends on that entry so remaining due entries keep their attempts.
    pub async fn drain_upload_queue(&self) -> Option<std::time::Duration> {
        let due = match self.db.due_uploads(BATCH).await {
            Ok(due) => due,
            Err(e) => {
                error!("Could not read the upload queue: {e}");
                return None;
            }
        };
        if due.is_empty() {
            return None;
        }
        info!("Retrying {} queued upload(s)", due.len());

        for entry in due {
            let _guard = self.item_lock(&entry.item_id).lock_owned().await;
            match self.db.retry_phase(&entry).await {
                Ok(Some(phase)) if phase == "interrupted" => {
                    self.stop_upload(
                        &entry,
                        entry.attempts,
                        "Interrupted before close, check for incomplete content".into(),
                    )
                    .await;
                    continue;
                }
                Ok(Some(phase)) if phase == "retry" => (),
                _ => continue,
            }
            if !tokio::fs::symlink_metadata(&entry.source_path)
                .await
                .is_ok_and(|m| m.is_file())
            {
                self.stop_upload(
                    &entry,
                    entry.attempts,
                    "Local upload source unavailable".into(),
                )
                .await;
                continue;
            }

            let item = match self.db.get_item_by_id(&entry.item_id).await {
                Ok(Some(item)) => item,
                Ok(None) => {
                    self.stop_upload(&entry, entry.attempts, "Upload target unavailable".into())
                        .await;
                    continue;
                }
                Err(e) => {
                    warn!("Cannot check queued upload: {e}");
                    continue;
                }
            };
            if !self.is_selected(&item.local_path)
                || self.is_excluded(&item.local_path)
                || (!item.id.starts_with("_local_") && item.etag.is_none())
            {
                self.stop_upload(
                    &entry,
                    entry.attempts,
                    "Upload target excluded or missing revision".into(),
                )
                .await;
                continue;
            }
            if item.name != entry.name || item.parent_id.as_deref() != Some(&entry.parent_id) {
                self.stop_upload(&entry, entry.attempts, "Upload target changed".into())
                    .await;
                continue;
            }
            match self.upload_resumable(&entry, item.etag.as_deref()).await {
                Ok(updated) => self.mark_uploaded(&entry, updated).await,
                Err(GraphError::Conflict | GraphError::Api { status: 409, .. }) => {
                    match self.db.preserve_conflict(&entry).await {
                        Ok(true) => {
                            let _ = self.event_tx.send(SyncEvent::ItemStateChanged {
                                path: item.local_path,
                                state: SyncState::Conflict,
                            });
                        }
                        Ok(false) => (),
                        Err(e) => error!("Cannot record conflict, leaving upload queued: {e}"),
                    }
                }
                Err(e) => {
                    let throttled = e.retry_after();
                    let attempts = entry.attempts.saturating_add(1);
                    let reason = failure_reason(&e);
                    if attempts >= MAX_ATTEMPTS {
                        self.stop_upload(&entry, attempts, reason).await;
                    } else {
                        let delay = upload_retry_delay(attempts, &e);
                        if let Err(e) = self.db.retry_edit(&entry, delay, reason).await {
                            error!("Could not defer upload: {e}");
                        }
                    }
                    if let Some(delay) = throttled {
                        return Some(delay);
                    }
                }
            }
        }
        None
    }

    /// Upload a queued entry, continuing a previous attempt where possible.
    ///
    /// Large files go through a Graph upload session. Without remembering the
    /// session, a transfer interrupted at 90% starts again from zero on the
    /// next attempt — and with backoff up to eight attempts, a big file on a
    /// poor connection can resend itself many times over and still fail.
    async fn upload_resumable(
        &self,
        entry: &PendingUpload,
        etag: Option<&str>,
    ) -> Result<DriveItem, GraphError> {
        let size = tokio::fs::metadata(&entry.source_path)
            .await
            .map(|m| m.len())
            .unwrap_or(0);

        if size <= GraphClient::large_file_threshold() {
            return self
                .graph
                .upload_edit(&entry.parent_id, &entry.name, &entry.source_path, etag)
                .await;
        }

        // Continue the stored session if Graph still has it.
        if let Ok(Some(url)) = self.db.get_upload_session(&entry.item_id).await {
            match self.graph.upload_session_offset(&url).await {
                Ok(Some(offset)) => {
                    let session = graph_client::UploadSession {
                        upload_url: url,
                        expiration_date_time: None,
                        next_expected_ranges: None,
                    };
                    info!(
                        "Resuming upload of {} from byte {offset} of {size}",
                        entry.name
                    );
                    let result = self
                        .graph
                        .upload_via_session_from(&session, &entry.source_path, size, offset)
                        .await;
                    if result.is_ok() {
                        let _ = self.db.clear_upload_session(&entry.item_id).await;
                    }
                    return result;
                }
                Ok(None) => {
                    // Gone or expired — fall through and start a fresh one.
                    let _ = self.db.clear_upload_session(&entry.item_id).await;
                }
                // Throttled probe: keep the stored session for the next attempt.
                Err(e) => return Err(e),
            }
        }

        let session = self
            .graph
            .edit_session(&entry.parent_id, &entry.name, etag)
            .await?;
        // Stored before the first byte goes out, so an interruption at any
        // point still leaves something to resume from.
        if let Err(e) = self
            .db
            .save_upload_session(&entry.item_id, &session.upload_url)
            .await
        {
            warn!(
                "Could not remember the upload session for {}: {e}",
                entry.name
            );
        }
        let result = self
            .graph
            .upload_via_session_from(&session, &entry.source_path, size, 0)
            .await;
        if result.is_ok() {
            let _ = self.db.clear_upload_session(&entry.item_id).await;
        }
        result
    }

    /// Record a successful upload against the item's current database row.
    async fn mark_uploaded(&self, entry: &PendingUpload, updated: DriveItem) {
        // Re-read: a rename may have changed name/local_path while we uploaded.
        let Ok(Some(mut item)) = self.db.get_item_by_id(&entry.item_id).await else {
            return;
        };
        item.size = match updated.size {
            Some(size) => size,
            None => tokio::fs::metadata(&entry.source_path)
                .await
                .map(|m| m.len())
                .unwrap_or(0),
        };
        item.etag = updated.e_tag;
        item.ctag = updated.c_tag;
        item.modified_at = updated.last_modified_date_time;
        item.is_placeholder = false;
        item.sync_state = SyncState::Synced;
        let path = item.local_path.clone();
        item.id = updated.id;
        match self.db.finish_edit(entry, &item).await {
            Ok(true) => (),
            Ok(false) => return,
            Err(e) => {
                error!("Failed to record uploaded item: {e}");
                return;
            }
        }
        if let Err(e) = entry.adopt_cache_file(&item.id).await {
            warn!("Could not move uploaded cache file to its new ID: {e}");
        }
        let _ = self.event_tx.send(SyncEvent::ItemStateChanged {
            path,
            state: SyncState::Synced,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    #[tokio::test]
    async fn cache_adoption_preserves_both_files_on_collision() {
        let dir = tempfile::tempdir().unwrap();
        let upload = PendingUpload {
            item_id: "_local_1".into(),
            parent_id: "root".into(),
            name: "doc".into(),
            source_path: dir.path().join("_local_1"),
            attempts: 0,
            next_attempt: Utc::now(),
            last_error: None,
        };
        let occupied = dir.path().join("occupied");
        tokio::fs::write(&upload.source_path, b"new").await.unwrap();
        tokio::fs::write(&occupied, b"existing").await.unwrap();
        upload.adopt_cache_file(&upload.item_id).await.unwrap();
        let err = upload.adopt_cache_file("occupied").await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(tokio::fs::read(&occupied).await.unwrap(), b"existing");
        assert_eq!(tokio::fs::read(&upload.source_path).await.unwrap(), b"new");
        upload.adopt_cache_file("available").await.unwrap();
        assert!(!tokio::fs::try_exists(&upload.source_path).await.unwrap());
        assert_eq!(
            tokio::fs::read(dir.path().join("available")).await.unwrap(),
            b"new"
        );
    }

    #[test]
    fn backoff_grows_then_saturates() {
        assert_eq!(retry_delay(0).num_seconds(), 30);
        assert_eq!(retry_delay(1).num_seconds(), 60);
        assert_eq!(retry_delay(2).num_seconds(), 120);
        // Capped rather than growing without bound.
        assert_eq!(retry_delay(20).num_seconds(), 30 * 60);
    }

    #[test]
    fn backoff_never_overflows() {
        // A corrupt attempts value must not panic the retry loop.
        assert_eq!(retry_delay(u32::MAX).num_seconds(), 30 * 60);
    }

    #[test]
    fn giving_up_takes_long_enough_to_outlast_an_outage() {
        let total: i64 = (0..MAX_ATTEMPTS)
            .map(|n| retry_delay(n).num_seconds())
            .sum();
        assert!(
            total >= 30 * 60,
            "retries exhaust after {total}s — too quick to survive a short outage"
        );
    }

    #[test]
    fn upload_retry_delay_honours_server_delay_when_longer() {
        let throttled = GraphError::RateLimited {
            retry_after_secs: 3600,
        };
        assert_eq!(upload_retry_delay(1, &throttled).num_seconds(), 3600);

        let short = GraphError::RateLimited {
            retry_after_secs: 5,
        };
        assert_eq!(
            upload_retry_delay(2, &short).num_seconds(),
            retry_delay(2).num_seconds()
        );
    }

    #[test]
    fn upload_retry_delay_uses_backoff_for_other_errors() {
        let api = GraphError::Api {
            status: 500,
            message: "server error".into(),
        };
        assert_eq!(
            upload_retry_delay(1, &api).num_seconds(),
            retry_delay(1).num_seconds()
        );
        let io = GraphError::Io(std::io::Error::other("disk"));
        assert_eq!(
            upload_retry_delay(3, &io).num_seconds(),
            retry_delay(3).num_seconds()
        );
    }
}
