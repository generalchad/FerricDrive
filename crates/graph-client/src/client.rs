use crate::{
    auth::AuthManager,
    error::{GraphError, GraphResult},
    models::{
        CreateFolderRequest, CreateUploadSessionRequest, DeltaResponse, DriveInfo, DriveItem,
        MoveItemRequest, MoveParentReference, UploadSession, UploadSessionItem,
    },
    retry::{retry_after_from_headers, throttled_delay_from_headers, RetryBudget},
};
use bytes::Bytes;
use futures::StreamExt;
use std::{path::Path, sync::Arc};
use tokio::io::AsyncWriteExt;
use tracing::{debug, info, warn};

const GRAPH_BASE: &str = "https://graph.microsoft.com/v1.0";

/// Characters that must be percent-encoded when a file name is embedded in a
/// URL path segment. Without this, names containing `#`, `?`, `%`, etc. are
/// silently misinterpreted by the Graph API.
const PATH_SEGMENT_ENCODE: &percent_encoding::AsciiSet = &percent_encoding::CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}')
    .add(b'%')
    .add(b'/')
    .add(b'\\');

fn encode_name(name: &str) -> String {
    percent_encoding::utf8_percent_encode(name, PATH_SEGMENT_ENCODE).to_string()
}
/// Files larger than this use an upload session.
const LARGE_FILE_THRESHOLD: u64 = 4 * 1024 * 1024; // 4 MB
/// Chunk size for upload sessions (must be multiple of 320 KiB per Graph API).
const UPLOAD_CHUNK_SIZE: usize = 10 * 320 * 1024; // ~3.2 MB
/// Maximum number of retries for transient failures.
/// Items requested per delta page. Graph defaults to roughly 200; asking for
/// the documented maximum keeps a first full sync to far fewer round trips.
const DELTA_PAGE_SIZE: u32 = 1000;

pub struct GraphClient {
    http: reqwest::Client,
    auth: Arc<AuthManager>,
    /// Graph API base URL — overridable so tests can target a mock server.
    base_url: String,
}

impl GraphClient {
    pub fn new(auth: Arc<AuthManager>) -> Self {
        let http = reqwest::Client::builder()
            .user_agent("OneDriveForLinux/0.1")
            .connect_timeout(std::time::Duration::from_secs(15))
            .timeout(std::time::Duration::from_secs(300))
            .build()
            .expect("build reqwest client");
        Self {
            http,
            auth,
            base_url: GRAPH_BASE.to_string(),
        }
    }

    /// Point the client at a mock server instead of Graph.
    ///
    /// Available to other crates' tests through the `test-util` feature, so the
    /// integration test can drive the real HTTP paths without the network.
    #[cfg(any(test, feature = "test-util"))]
    pub fn with_base_url(auth: Arc<AuthManager>, base_url: String) -> Self {
        let mut client = Self::new(auth);
        client.base_url = base_url;
        client
    }

    // ── Auth helper ────────────────────────────────────────────────────────────

    async fn bearer(&self) -> GraphResult<String> {
        self.auth
            .get_access_token()
            .await
            .map_err(|e| GraphError::Auth(e.to_string()))
    }

    async fn get_json<T: serde::de::DeserializeOwned>(&self, url: &str) -> GraphResult<T> {
        let resp = self
            .request_with_retry(|| async {
                let token = self.bearer().await?;
                let resp = self.http.get(url).bearer_auth(&token).send().await?;
                Ok(resp)
            })
            .await?;
        let val: T = resp.json().await?;
        Ok(val)
    }

    /// Execute a request closure with automatic retry on transient errors.
    /// Retries on: 429 (rate limit), 500, 502, 503, 504 (server errors),
    /// and network/timeout errors. Throttled responses honor a bounded
    /// Retry-After; other transient failures use exponential backoff.
    async fn request_with_retry<F, Fut>(&self, make_request: F) -> GraphResult<reqwest::Response>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = GraphResult<reqwest::Response>>,
    {
        let mut budget = RetryBudget::new();
        let mut refreshed = false;
        loop {
            let result = make_request().await;

            match result {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    match status {
                        200..=299 => return Ok(resp),
                        401 => {
                            if refreshed {
                                // Already retried once after a refresh — give up.
                                return Err(GraphError::Auth(
                                    "401 Unauthorized after token refresh — re-authentication required".into(),
                                ));
                            }
                            refreshed = true;
                            warn!("Got 401, forcing token refresh");
                            if let Err(e) = self.auth.force_refresh().await {
                                return Err(GraphError::Auth(format!(
                                    "Token refresh failed after 401: {e} — re-authentication required"
                                )));
                            }
                            // Retry with the new token.
                        }
                        429 => {
                            let delay = throttled_delay_from_headers(resp.headers());
                            match budget.throttled(delay) {
                                Ok(delay) => {
                                    warn!("Rate limited (429), retry after {}s", delay.as_secs());
                                    tokio::time::sleep(delay).await;
                                }
                                Err(e) => return Err(e),
                            }
                        }
                        404 => return Err(GraphError::NotFound(status.to_string())),
                        // Our If-Match precondition failed: the item changed on
                        // OneDrive. Retrying would just fail again, and dropping
                        // the precondition would overwrite someone's change.
                        412 => return Err(GraphError::Conflict),
                        500 | 502 | 503 | 504 => {
                            if status == 503 {
                                if let Some(delay) = retry_after_from_headers(resp.headers()) {
                                    match budget.throttled(delay) {
                                        Ok(delay) => {
                                            warn!(
                                                "Server error (503), retry after {}s",
                                                delay.as_secs()
                                            );
                                            tokio::time::sleep(delay).await;
                                            continue;
                                        }
                                        Err(e) => return Err(e),
                                    }
                                }
                            }
                            match budget.transient() {
                                Some(delay) => {
                                    warn!(
                                        "Server error ({status}), retry after {}s",
                                        delay.as_secs()
                                    );
                                    tokio::time::sleep(delay).await;
                                }
                                None => {
                                    return Err(GraphError::Api {
                                        status,
                                        message: resp
                                            .status()
                                            .canonical_reason()
                                            .unwrap_or("server error")
                                            .into(),
                                    });
                                }
                            }
                        }
                        _ => {
                            // Graph returns a JSON error body with the actual
                            // failure reason — include it for diagnosability.
                            let reason = resp.status().canonical_reason().unwrap_or("unknown");
                            let body = resp.text().await.unwrap_or_default();
                            // 410 Gone with code "resyncRequired" means our
                            // delta token is no longer valid. Surface it as its
                            // own error so the caller can drop the token and
                            // start over, rather than retrying it forever.
                            if status == 410 && body.contains("resyncRequired") {
                                warn!("Delta token invalidated by Graph — full resync required");
                                return Err(GraphError::ResyncRequired);
                            }
                            let body: String = body.chars().take(512).collect();
                            return Err(GraphError::Api {
                                status,
                                message: if body.is_empty() {
                                    reason.into()
                                } else {
                                    format!("{reason}: {body}")
                                },
                            });
                        }
                    }
                }
                Err(GraphError::Http(e)) if e.is_timeout() || e.is_connect() => {
                    match budget.transient() {
                        Some(delay) => {
                            warn!("Network error, retry after {}s", delay.as_secs());
                            tokio::time::sleep(delay).await;
                        }
                        None => return Err(GraphError::Http(e)),
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }

    // ── Drive root ─────────────────────────────────────────────────────────────

    pub async fn get_drive_root(&self) -> GraphResult<DriveItem> {
        let url = format!("{}/me/drive/root", self.base_url);
        debug!("GET {url}");
        self.get_json(&url).await
    }

    /// Refresh the revision after a conditional upload was refused.
    pub async fn get_item(&self, id: &str) -> GraphResult<DriveItem> {
        self.get_json(&format!(
            "{}/me/drive/items/{}",
            self.base_url,
            encode_name(id)
        ))
        .await
    }

    /// Drive metadata including the storage quota.
    pub async fn get_drive(&self) -> GraphResult<DriveInfo> {
        let url = format!("{}/me/drive", self.base_url);
        debug!("GET {url}");
        self.get_json(&url).await
    }

    // ── Children ───────────────────────────────────────────────────────────────

    pub async fn list_children(&self, item_id: &str) -> GraphResult<Vec<DriveItem>> {
        let mut items = Vec::new();
        let mut url = format!(
            "{}/me/drive/items/{item_id}/children\
             ?$select=id,name,eTag,cTag,size,createdDateTime,lastModifiedDateTime,\
             file,folder,parentReference,fileSystemInfo,deleted",
            self.base_url
        );

        loop {
            let page: DeltaResponse = self.get_json(&url).await?;
            items.extend(page.items);
            match page.next_link {
                Some(next) => url = next,
                None => break,
            }
        }

        debug!("list_children({item_id}): {} items", items.len());
        Ok(items)
    }

    // ── Delta ──────────────────────────────────────────────────────────────────

    pub async fn get_delta(
        &self,
        folder_id: &str,
        delta_link: Option<&str>,
    ) -> GraphResult<DeltaResponse> {
        self.get_delta_with_progress(folder_id, delta_link, |_, _| {})
            .await
    }

    /// As [`get_delta`], reporting `(page, items_so_far)` after each page so
    /// callers can show progress during a long first sync.
    pub async fn get_delta_with_progress<F>(
        &self,
        folder_id: &str,
        delta_link: Option<&str>,
        on_page: F,
    ) -> GraphResult<DeltaResponse>
    where
        F: Fn(u32, usize),
    {
        let url = match delta_link {
            Some(link) => link.to_string(),
            // No $select — omitting it ensures ALL facets (folder, file, deleted,
            // remoteItem, etc.) are returned reliably. With $select the Graph API
            // sometimes silently drops facets like `folder` for delta responses,
            // causing folders to be misidentified as files.
            // $top raises the page size from Graph's ~200 default, cutting the
            // number of sequential round trips on a first full sync by ~5x.
            // Graph carries it through into @odata.nextLink automatically.
            None => format!(
                "{}/me/drive/items/{folder_id}/delta?$top={DELTA_PAGE_SIZE}",
                self.base_url
            ),
        };

        // Collect all pages into one response so callers get a complete batch.
        let mut all_items = Vec::new();
        let mut current_url = url;
        let mut visited = std::collections::HashSet::new();
        let mut page = 0u32;

        let final_delta_link = loop {
            if !visited.insert(current_url.clone()) {
                return Err(GraphError::InvalidDelta);
            }
            page += 1;
            let resp = self
                .request_with_retry(|| async {
                    let token = self.bearer().await?;
                    let resp = self
                        .http
                        .get(&current_url)
                        .bearer_auth(&token)
                        .send()
                        .await?;
                    Ok(resp)
                })
                .await?;

            // A missing row in a full listing can be interpreted as a deletion.
            // Reject the entire pass before exposing any changes to the engine.
            let DeltaResponse {
                items,
                next_link,
                delta_link,
            } = resp.json::<DeltaResponse>().await.map_err(|e| {
                if e.is_decode() {
                    GraphError::InvalidDelta
                } else {
                    GraphError::Http(e.without_url())
                }
            })?;
            match (&next_link, &delta_link) {
                (Some(link), None) | (None, Some(link))
                    if url::Url::parse(link)
                        .is_ok_and(|url| matches!(url.scheme(), "http" | "https")) => {}
                _ => return Err(GraphError::InvalidDelta),
            }
            if items
                .iter()
                .any(|item| item.id.is_empty() || (!item.is_deleted() && item.name.is_empty()))
            {
                return Err(GraphError::InvalidDelta);
            }
            all_items.extend(items);

            // A first full sync can run to many pages; report progress so the
            // wait doesn't look like a hang.
            info!(
                "Delta page {page}: {} items so far{}",
                all_items.len(),
                if next_link.is_some() {
                    ", fetching more…"
                } else {
                    " (last page)"
                }
            );
            on_page(page, all_items.len());

            if let Some(next) = next_link {
                current_url = next;
            } else {
                break delta_link;
            }
        };

        Ok(DeltaResponse {
            items: all_items,
            next_link: None,
            delta_link: final_delta_link,
        })
    }

    // ── Download ───────────────────────────────────────────────────────────────

    pub async fn download_file(&self, item_id: &str, dest: &Path) -> GraphResult<()> {
        self.download_file_resumable(item_id, dest, None).await
    }

    /// Download, continuing a previous partial transfer when one is present.
    ///
    /// `etag` is what we believe the remote content to be. It is sent as
    /// `If-Range`, so the server resumes only if the file is still that
    /// version and otherwise sends the whole thing — appending to a partial
    /// copy of a *different* version would produce a corrupt file that looks
    /// complete.
    pub async fn download_file_resumable(
        &self,
        item_id: &str,
        dest: &Path,
        etag: Option<&str>,
    ) -> GraphResult<()> {
        let url = format!("{}/me/drive/items/{item_id}/content", self.base_url);
        debug!("download_file({item_id}) -> {dest:?}");

        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        // Atomic download: write to a temp file first, then rename.
        // If the daemon crashes mid-download, only the .tmp file is left
        // (and will be cleaned up on next run), not a corrupt target file.
        let tmp_path = dest.with_extension(format!(
            "{}.tmp",
            dest.extension().and_then(|e| e.to_str()).unwrap_or("")
        ));

        // How much of a previous attempt survives. Only worth resuming when we
        // can name the version it belongs to.
        let have = match (etag, tokio::fs::metadata(&tmp_path).await) {
            (Some(_), Ok(meta)) if meta.len() > 0 => meta.len(),
            _ => 0,
        };

        let resp = self
            .request_with_retry(|| async {
                let token = self.bearer().await?;
                let mut req = self.http.get(&url).bearer_auth(&token);
                if have > 0 {
                    req = req
                        .header("Range", format!("bytes={have}-"))
                        .header("If-Range", etag.unwrap_or_default());
                }
                let resp = req.send().await?;
                Ok(resp)
            })
            .await?;

        // 206 means the server honoured the range; anything else is a full body
        // and must replace what we had rather than extend it.
        let resuming = have > 0 && resp.status().as_u16() == 206;
        if have > 0 {
            if resuming {
                info!("Resuming download of {item_id} at byte {have}");
            } else {
                debug!("Server sent the whole file; discarding the partial copy");
            }
        }

        let result = async {
            let mut file = if resuming {
                tokio::fs::OpenOptions::new()
                    .append(true)
                    .open(&tmp_path)
                    .await?
            } else {
                tokio::fs::File::create(&tmp_path).await?
            };
            let mut stream = resp.bytes_stream();

            while let Some(chunk) = stream.next().await {
                let chunk: Bytes = chunk?;
                file.write_all(&chunk).await?;
            }
            file.flush().await?;
            file.sync_all().await?;
            GraphResult::Ok(())
        }
        .await;

        match result {
            Ok(()) => {
                tokio::fs::rename(&tmp_path, dest).await?;
                info!("Downloaded item {item_id} to {dest:?}");
                Ok(())
            }
            Err(e) => {
                // The partial file is deliberately kept: it is what the next
                // attempt resumes from. Cleanup removes ones that go stale.
                debug!("Download of {item_id} failed; keeping the partial copy to resume");
                Err(e)
            }
        }
    }

    // ── Upload ─────────────────────────────────────────────────────────────────

    pub async fn upload_file(
        &self,
        parent_id: &str,
        name: &str,
        path: &Path,
    ) -> GraphResult<DriveItem> {
        self.upload_file_if_match(parent_id, name, path, None).await
    }

    /// Upload, optionally only if the remote item still has `if_match` as its
    /// ETag.
    ///
    /// Without the precondition an upload is last-writer-wins: if the file
    /// changed on OneDrive after we last synced it, we overwrite that change
    /// and nobody is told. With it, Graph answers 412 and the caller can keep
    /// both versions instead.
    pub async fn upload_file_if_match(
        &self,
        parent_id: &str,
        name: &str,
        path: &Path,
        if_match: Option<&str>,
    ) -> GraphResult<DriveItem> {
        let metadata = tokio::fs::metadata(path).await?;
        let size = metadata.len();

        if size <= LARGE_FILE_THRESHOLD {
            self.upload_small(parent_id, name, path, if_match, false)
                .await
        } else {
            let session = self
                .get_upload_session(parent_id, name, size, if_match)
                .await?;
            self.upload_via_session(&session, path, size).await
        }
    }

    /// A new FUSE file may already have reached Graph before a crash.
    /// Never replace an existing name when replaying a create.
    pub async fn upload_edit(
        &self,
        parent_id: &str,
        name: &str,
        path: &Path,
        etag: Option<&str>,
    ) -> GraphResult<DriveItem> {
        let size = tokio::fs::metadata(path).await?.len();
        if size <= LARGE_FILE_THRESHOLD {
            self.upload_small(parent_id, name, path, etag, etag.is_none())
                .await
        } else {
            let session = self.edit_session(parent_id, name, etag).await?;
            self.upload_via_session(&session, path, size).await
        }
    }

    async fn upload_small(
        &self,
        parent_id: &str,
        name: &str,
        path: &Path,
        if_match: Option<&str>,
        create_only: bool,
    ) -> GraphResult<DriveItem> {
        let url = format!(
            "{}/me/drive/items/{parent_id}:/{}:/content",
            self.base_url,
            encode_name(name)
        );
        debug!("upload_small -> {url}");

        let data = tokio::fs::read(path).await?;
        let content_length = data.len();

        let resp = self
            .request_with_retry(|| {
                let data = data.clone();
                let url = url.clone();
                async move {
                    let token = self.bearer().await?;
                    let mut req = self
                        .http
                        .put(&url)
                        .bearer_auth(&token)
                        .header("Content-Type", "application/octet-stream")
                        .header("Content-Length", content_length.to_string());
                    if let Some(etag) = if_match {
                        req = req.header("If-Match", etag);
                    }
                    if create_only {
                        req = req
                            .header("If-None-Match", "*")
                            .query(&[("@microsoft.graph.conflictBehavior", "fail")]);
                    }
                    let resp = req.body(data).send().await?;
                    Ok(resp)
                }
            })
            .await?;
        let item: DriveItem = resp.json().await?;
        info!("Uploaded (small) {name} -> id={}", item.id);
        Ok(item)
    }

    /// Threshold above which uploads go through a resumable session.
    pub const fn large_file_threshold() -> u64 {
        LARGE_FILE_THRESHOLD
    }

    pub async fn get_upload_session(
        &self,
        parent_id: &str,
        name: &str,
        _size: u64,
        if_match: Option<&str>,
    ) -> GraphResult<UploadSession> {
        self.create_session(parent_id, name, if_match, false).await
    }

    pub async fn edit_session(
        &self,
        parent_id: &str,
        name: &str,
        etag: Option<&str>,
    ) -> GraphResult<UploadSession> {
        self.create_session(parent_id, name, etag, etag.is_none())
            .await
    }

    async fn create_session(
        &self,
        parent_id: &str,
        name: &str,
        if_match: Option<&str>,
        create_only: bool,
    ) -> GraphResult<UploadSession> {
        let url = format!(
            "{}/me/drive/items/{parent_id}:/{}:/createUploadSession",
            self.base_url,
            encode_name(name)
        );
        let body = CreateUploadSessionRequest {
            item: UploadSessionItem {
                conflict_behavior: if create_only { "fail" } else { "replace" }.into(),
                name: name.to_string(),
            },
        };

        let if_match_owned = if_match.map(|s| s.to_string());

        let resp = self
            .request_with_retry(|| {
                let url = url.clone();
                let body = body.clone();
                let if_match_owned = if_match_owned.clone();
                async move {
                    let token = self.bearer().await?;
                    let mut req = self.http.post(&url).bearer_auth(&token).json(&body);
                    if let Some(etag) = if_match_owned {
                        req = req.header("If-Match", etag);
                    }
                    let resp = req.send().await?;
                    Ok(resp)
                }
            })
            .await?;
        let session: UploadSession = resp.json().await?;
        debug!("Upload session created");
        Ok(session)
    }

    /// Ask Graph how much of an upload session it already holds.
    ///
    /// Returns the next byte it expects, or `None` if the session is gone —
    /// expired, cancelled, or already completed. A throttled probe returns
    /// `RateLimited` so the caller keeps the session instead of restarting.
    /// Sessions live for hours, so a transfer interrupted by a closed laptop or
    /// a dropped connection can pick up where it stopped instead of resending
    /// everything.
    pub async fn upload_session_offset(&self, upload_url: &str) -> GraphResult<Option<u64>> {
        let resp = match self.http.get(upload_url).send().await {
            Ok(resp) => resp,
            Err(_) => return Ok(None),
        };
        match resp.status().as_u16() {
            429 => {
                let delay = throttled_delay_from_headers(resp.headers());
                return Err(GraphError::RateLimited {
                    retry_after_secs: delay.as_secs(),
                });
            }
            503 => {
                if let Some(delay) = retry_after_from_headers(resp.headers()) {
                    return Err(GraphError::RateLimited {
                        retry_after_secs: delay.as_secs(),
                    });
                }
            }
            _ => {}
        }
        if !resp.status().is_success() {
            return Ok(None);
        }
        let Ok(session) = resp.json::<UploadSession>().await else {
            return Ok(None);
        };
        // "bytes 12345-" or "12345-67890" — the first number is what to send next.
        let Some(first) = session
            .next_expected_ranges
            .and_then(|ranges| ranges.into_iter().next())
        else {
            return Ok(None);
        };
        Ok(first
            .trim_start_matches("bytes ")
            .split('-')
            .next()
            .and_then(|s| s.parse().ok()))
    }

    /// Upload the remaining chunks of a session, starting at `start_offset`.
    pub async fn upload_via_session_from(
        &self,
        session: &UploadSession,
        path: &Path,
        total_size: u64,
        start_offset: u64,
    ) -> GraphResult<DriveItem> {
        self.upload_chunks(session, path, total_size, start_offset)
            .await
    }

    async fn upload_via_session(
        &self,
        session: &UploadSession,
        path: &Path,
        total_size: u64,
    ) -> GraphResult<DriveItem> {
        self.upload_chunks(session, path, total_size, 0).await
    }

    async fn upload_chunks(
        &self,
        session: &UploadSession,
        path: &Path,
        total_size: u64,
        start_offset: u64,
    ) -> GraphResult<DriveItem> {
        use tokio::io::AsyncReadExt;
        use tokio::io::AsyncSeekExt;

        // Stream the file chunk-by-chunk — this path handles files above the
        // small-upload threshold, which can be arbitrarily large, so the whole
        // file must never be held in memory at once.
        let mut file = tokio::fs::File::open(path).await?;
        let mut offset: u64 = start_offset.min(total_size);
        if offset > 0 {
            file.seek(std::io::SeekFrom::Start(offset)).await?;
            let done = offset as f64 / total_size.max(1) as f64 * 100.0;
            info!("Resuming upload at byte {offset} ({done:.0}% already sent)");
        }
        let mut buf = vec![0u8; UPLOAD_CHUNK_SIZE];

        while offset < total_size {
            let chunk_len = ((total_size - offset) as usize).min(UPLOAD_CHUNK_SIZE);
            file.read_exact(&mut buf[..chunk_len]).await?;
            // Bytes clones are refcounted — retries resend without recopying.
            let chunk = Bytes::copy_from_slice(&buf[..chunk_len]);
            let end = offset + chunk_len as u64;
            let range = format!("bytes {}-{}/{}", offset, end - 1, total_size);
            debug!("Uploading chunk: {range}");

            let mut budget = RetryBudget::new();
            loop {
                let result = self
                    .http
                    .put(&session.upload_url)
                    .header("Content-Range", &range)
                    .header("Content-Length", chunk_len.to_string())
                    .body(chunk.clone())
                    .send()
                    .await;

                let resp = match result {
                    Ok(resp) => resp,
                    Err(e) if e.is_timeout() || e.is_connect() => match budget.transient() {
                        Some(delay) => {
                            warn!(
                                "Network error uploading chunk, retry after {}s",
                                delay.as_secs()
                            );
                            tokio::time::sleep(delay).await;
                            continue;
                        }
                        None => return Err(GraphError::Http(e)),
                    },
                    Err(e) => return Err(GraphError::Http(e)),
                };

                let status = resp.status().as_u16();
                match status {
                    200 | 201 => {
                        // Upload complete — Graph returns the DriveItem
                        let item: DriveItem = resp.json().await?;
                        info!("Upload complete via session: id={}", item.id);
                        return Ok(item);
                    }
                    202 => {
                        // Chunk accepted, continue with the next one.
                        if end >= total_size {
                            warn!("Uploaded all bytes but got 202 — unexpected");
                            return Err(GraphError::UploadSession(
                                "unexpected 202 after final chunk".into(),
                            ));
                        }
                        break;
                    }
                    429 => {
                        let delay = throttled_delay_from_headers(resp.headers());
                        match budget.throttled(delay) {
                            Ok(delay) => {
                                warn!(
                                    "Rate limited during upload, retry after {}s",
                                    delay.as_secs()
                                );
                                tokio::time::sleep(delay).await;
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    500..=504 => {
                        if status == 503 {
                            if let Some(delay) = retry_after_from_headers(resp.headers()) {
                                match budget.throttled(delay) {
                                    Ok(delay) => {
                                        warn!(
                                            "Server error (503) uploading chunk, retry after {}s",
                                            delay.as_secs()
                                        );
                                        tokio::time::sleep(delay).await;
                                        continue;
                                    }
                                    Err(e) => return Err(e),
                                }
                            }
                        }
                        if let Some(delay) = budget.transient() {
                            warn!(
                                "Server error ({status}) uploading chunk, retry after {}s",
                                delay.as_secs()
                            );
                            tokio::time::sleep(delay).await;
                            continue;
                        }
                        let body = resp.text().await.unwrap_or_default();
                        return Err(GraphError::UploadSession(format!(
                            "Unexpected status {status} at range {range}: {}",
                            body.chars().take(512).collect::<String>()
                        )));
                    }
                    _ => {
                        let body = resp.text().await.unwrap_or_default();
                        return Err(GraphError::UploadSession(format!(
                            "Unexpected status {status} at range {range}: {}",
                            body.chars().take(512).collect::<String>()
                        )));
                    }
                }
            }
            offset = end;
        }

        Err(GraphError::UploadSession(
            "upload session ended without completion response".into(),
        ))
    }

    // ── Folder / item operations ───────────────────────────────────────────────

    pub async fn create_folder(&self, parent_id: &str, name: &str) -> GraphResult<DriveItem> {
        self.post_folder(parent_id, name, "rename").await
    }

    /// Create a folder, or return the one that already has this name. OneDrive
    /// compares names without case. A file of that name is a conflict.
    pub async fn create_folder_if_absent(
        &self,
        parent_id: &str,
        name: &str,
    ) -> GraphResult<DriveItem> {
        match self.post_folder(parent_id, name, "fail").await {
            Err(GraphError::Api { status: 409, .. }) => {}
            result => return result,
        }
        let wanted = name.to_lowercase();
        self.list_children(parent_id)
            .await?
            .into_iter()
            .find(|item| item.is_folder() && item.name.to_lowercase() == wanted)
            .ok_or(GraphError::Conflict)
    }

    async fn post_folder(
        &self,
        parent_id: &str,
        name: &str,
        conflict_behavior: &str,
    ) -> GraphResult<DriveItem> {
        let url = format!("{}/me/drive/items/{parent_id}/children", self.base_url);
        let body = CreateFolderRequest {
            name: name.to_string(),
            folder: serde_json::json!({}),
            conflict_behavior: conflict_behavior.into(),
        };

        let resp = self
            .request_with_retry(|| async {
                let token = self.bearer().await?;
                let resp = self
                    .http
                    .post(&url)
                    .bearer_auth(&token)
                    .json(&body)
                    .send()
                    .await?;
                Ok(resp)
            })
            .await?;
        let item: DriveItem = resp.json().await?;
        info!("Created folder id={}", item.id);
        Ok(item)
    }

    pub async fn delete_item(&self, item_id: &str) -> GraphResult<()> {
        self.delete_item_if_match(item_id, None).await
    }

    /// Delete, optionally only if the item still has `if_match` as its ETag.
    /// A newer revision answers 412, reported as [`GraphError::Conflict`], and
    /// stays on OneDrive.
    pub async fn delete_item_if_match(
        &self,
        item_id: &str,
        if_match: Option<&str>,
    ) -> GraphResult<()> {
        let url = format!("{}/me/drive/items/{item_id}", self.base_url);
        // Anything but a success status is already an error here.
        self.request_with_retry(|| async {
            let token = self.bearer().await?;
            let mut req = self.http.delete(&url).bearer_auth(&token);
            if let Some(etag) = if_match {
                req = req.header("If-Match", etag);
            }
            Ok(req.send().await?)
        })
        .await?;
        info!("Deleted item {item_id}");
        Ok(())
    }

    pub async fn move_item(
        &self,
        item_id: &str,
        new_parent_id: &str,
        new_name: &str,
    ) -> GraphResult<DriveItem> {
        let url = format!("{}/me/drive/items/{item_id}", self.base_url);
        self.send_move(&url, item_id, new_parent_id, new_name, None)
            .await
    }

    /// Move or rename only if the item still has `if_match` as its ETag, and
    /// never onto a name that is taken. A newer revision is reported as
    /// [`GraphError::Conflict`], a taken name as a 409.
    pub async fn move_item_if_match(
        &self,
        item_id: &str,
        new_parent_id: &str,
        new_name: &str,
        if_match: &str,
    ) -> GraphResult<DriveItem> {
        let url = format!(
            "{}/me/drive/items/{item_id}?@microsoft.graph.conflictBehavior=fail",
            self.base_url
        );
        self.send_move(&url, item_id, new_parent_id, new_name, Some(if_match))
            .await
    }

    async fn send_move(
        &self,
        url: &str,
        item_id: &str,
        new_parent_id: &str,
        new_name: &str,
        if_match: Option<&str>,
    ) -> GraphResult<DriveItem> {
        let body = MoveItemRequest {
            parent_reference: MoveParentReference {
                id: new_parent_id.to_string(),
            },
            name: new_name.to_string(),
        };

        let resp = self
            .request_with_retry(|| async {
                let token = self.bearer().await?;
                let mut req = self.http.patch(url).bearer_auth(&token).json(&body);
                if let Some(etag) = if_match {
                    req = req.header("If-Match", etag);
                }
                Ok(req.send().await?)
            })
            .await?;
        let item: DriveItem = resp.json().await?;
        info!("Moved item {item_id} -> parent={new_parent_id} name={new_name}");
        Ok(item)
    }
}

#[cfg(test)]
mod tests {
    use super::encode_name;

    #[test]
    fn plain_names_unchanged() {
        assert_eq!(encode_name("report.docx"), "report.docx");
    }

    #[test]
    fn special_characters_are_escaped() {
        assert_eq!(encode_name("a b#c?.txt"), "a%20b%23c%3F.txt");
        assert_eq!(encode_name("50%.txt"), "50%25.txt");
        assert_eq!(encode_name("a/b"), "a%2Fb");
    }

    #[test]
    fn unicode_is_preserved_via_utf8_encoding() {
        assert_eq!(encode_name("møte.txt"), "m%C3%B8te.txt");
    }
}

/// Mock-server tests exercising the real HTTP paths: pagination, retry,
/// downloads, uploads, and error mapping.
#[cfg(test)]
mod http_tests {
    use super::*;
    use crate::auth::TokenSet;
    use wiremock::matchers::{header, method, path, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn test_client(server_uri: &str, dir: &std::path::Path) -> GraphClient {
        let token = TokenSet {
            access_token: "test-token".into(),
            refresh_token: Some("refresh".into()),
            expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
            token_type: "Bearer".into(),
            scope: "Files.ReadWrite.All".into(),
        };
        let auth = Arc::new(AuthManager::for_tests(token, dir.join("tokens.json")));
        GraphClient::with_base_url(auth, server_uri.to_string())
    }

    #[tokio::test]
    async fn get_drive_root_sends_bearer_token() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        Mock::given(method("GET"))
            .and(path("/me/drive/root"))
            .and(header("authorization", "Bearer test-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "root-id", "name": "root", "folder": {}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = test_client(&server.uri(), dir.path());
        let root = client.get_drive_root().await.unwrap();
        assert_eq!(root.id, "root-id");
    }

    #[tokio::test]
    async fn delta_follows_next_link_and_returns_delta_link() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();

        // Page 1 points at page 2 via @odata.nextLink.
        Mock::given(method("GET"))
            .and(path("/me/drive/items/root/delta"))
            .and(query_param_is_missing("page"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "value": [{"id": "a", "name": "a.txt", "file": {}}],
                "@odata.nextLink": format!("{}/me/drive/items/root/delta?page=2", server.uri())
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/me/drive/items/root/delta"))
            .and(wiremock::matchers::query_param("page", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "value": [{"id": "b", "name": "b.txt", "file": {}}],
                "@odata.deltaLink": "https://example/delta?token=final"
            })))
            .mount(&server)
            .await;

        let client = test_client(&server.uri(), dir.path());
        let resp = client.get_delta("root", None).await.unwrap();
        assert_eq!(resp.items.len(), 2);
        assert_eq!(
            resp.delta_link.as_deref(),
            Some("https://example/delta?token=final")
        );
    }

    #[tokio::test]
    async fn expired_delta_token_surfaces_as_resync_required() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        Mock::given(method("GET"))
            .and(path("/me/drive/items/root/delta"))
            .respond_with(ResponseTemplate::new(410).set_body_json(serde_json::json!({
                "error": {
                    "code": "resyncRequired",
                    "message": "Resync required. Replace any local items with the server's version."
                }
            })))
            .mount(&server)
            .await;

        let client = test_client(&server.uri(), dir.path());
        let err = client
            .get_delta(
                "root",
                Some(&format!("{}/me/drive/items/root/delta", server.uri())),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, GraphError::ResyncRequired),
            "expected ResyncRequired, got {err:?}"
        );
    }

    #[tokio::test]
    async fn other_410s_are_not_treated_as_resync_required() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        Mock::given(method("GET"))
            .and(path("/me/drive/items/root/delta"))
            .respond_with(ResponseTemplate::new(410).set_body_json(serde_json::json!({
                "error": {"code": "itemNotFound", "message": "Gone for good."}
            })))
            .mount(&server)
            .await;

        let client = test_client(&server.uri(), dir.path());
        let err = client.get_delta("root", None).await.unwrap_err();
        assert!(
            !matches!(err, GraphError::ResyncRequired),
            "an unrelated 410 must not trigger a full resync"
        );
    }

    #[tokio::test]
    async fn an_interrupted_download_resumes_from_the_partial_copy() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("big.bin");

        // A previous attempt left the first four bytes behind.
        let tmp = dest.with_extension("bin.tmp");
        std::fs::write(&tmp, b"AAAA").unwrap();

        Mock::given(method("GET"))
            .and(path("/me/drive/items/item1/content"))
            .and(wiremock::matchers::header("Range", "bytes=4-"))
            .and(wiremock::matchers::header("If-Range", "etag-1"))
            .respond_with(ResponseTemplate::new(206).set_body_bytes(b"BBBB".to_vec()))
            .mount(&server)
            .await;

        let client = test_client(&server.uri(), dir.path());
        client
            .download_file_resumable("item1", &dest, Some("etag-1"))
            .await
            .unwrap();

        // Appended, not overwritten: losing the first half would be silent
        // corruption of a file that then looks complete.
        assert_eq!(std::fs::read(&dest).unwrap(), b"AAAABBBB");
    }

    #[tokio::test]
    async fn a_changed_file_replaces_the_partial_copy() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("doc.txt");
        let tmp = dest.with_extension("txt.tmp");
        std::fs::write(&tmp, b"OLDPARTIAL").unwrap();

        // 200 rather than 206: the server ignored the range because the file
        // is no longer the version our ETag names.
        Mock::given(method("GET"))
            .and(path("/me/drive/items/item1/content"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"fresh".to_vec()))
            .mount(&server)
            .await;

        let client = test_client(&server.uri(), dir.path());
        client
            .download_file_resumable("item1", &dest, Some("stale-etag"))
            .await
            .unwrap();

        assert_eq!(
            std::fs::read(&dest).unwrap(),
            b"fresh",
            "appending to a partial copy of a different version would corrupt it"
        );
    }

    #[tokio::test]
    async fn session_offset_parses_what_graph_still_expects() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        Mock::given(method("GET"))
            .and(path("/session/abc"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "uploadUrl": "https://example/session/abc",
                "nextExpectedRanges": ["26214400-104857599"]
            })))
            .mount(&server)
            .await;

        let client = test_client(&server.uri(), dir.path());
        let offset = client
            .upload_session_offset(&format!("{}/session/abc", server.uri()))
            .await
            .unwrap();
        assert_eq!(
            offset,
            Some(26_214_400),
            "resuming from the wrong offset corrupts the upload"
        );
    }

    #[tokio::test]
    async fn a_gone_session_reports_no_offset() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        Mock::given(method("GET"))
            .and(path("/session/expired"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let client = test_client(&server.uri(), dir.path());
        // None means "start over", which is the safe reading of a session
        // Graph no longer has.
        assert_eq!(
            client
                .upload_session_offset(&format!("{}/session/expired", server.uri()))
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn delta_rejects_partial_listings_instead_of_losing_unparseable_items() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        Mock::given(method("GET"))
            .and(path("/me/drive/items/root/delta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "value": [
                    {"id": "good", "name": "ok.txt", "file": {}},
                    {"name": "missing-id-field"}
                ],
                "@odata.deltaLink": "https://example/delta"
            })))
            .mount(&server)
            .await;

        let client = test_client(&server.uri(), dir.path());
        assert!(matches!(
            client.get_delta("root", None).await,
            Err(GraphError::InvalidDelta)
        ));
    }

    #[tokio::test]
    async fn transient_503_is_retried_until_success() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        // First response 503, subsequent 200 — up_to_n_times consumes the mock.
        Mock::given(method("GET"))
            .and(path("/me/drive/root"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/me/drive/root"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "root-id", "name": "root", "folder": {}
            })))
            .mount(&server)
            .await;

        let client = test_client(&server.uri(), dir.path());
        let root = client.get_drive_root().await.unwrap();
        assert_eq!(root.id, "root-id");
    }

    #[tokio::test]
    async fn get_drive_parses_quota() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        Mock::given(method("GET"))
            .and(path("/me/drive"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "drive1",
                "quota": {"used": 340_000, "total": 1_000_000, "remaining": 660_000}
            })))
            .mount(&server)
            .await;

        let client = test_client(&server.uri(), dir.path());
        let drive = client.get_drive().await.unwrap();
        let quota = drive.quota.unwrap();
        assert_eq!(quota.used, 340_000);
        assert_eq!(quota.total, 1_000_000);
    }

    #[tokio::test]
    async fn missing_item_maps_to_not_found() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        Mock::given(method("GET"))
            .and(path("/me/drive/root"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let client = test_client(&server.uri(), dir.path());
        let err = client.get_drive_root().await.unwrap_err();
        assert!(matches!(err, GraphError::NotFound(_)));
    }

    #[tokio::test]
    async fn a_conditional_delete_sends_its_revision_and_reports_a_newer_one() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/me/drive/items/item"))
            .and(header("If-Match", "e1"))
            .respond_with(ResponseTemplate::new(412))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let client = test_client(&server.uri(), dir.path());

        let err = client
            .delete_item_if_match("item", Some("e1"))
            .await
            .unwrap_err();
        assert!(matches!(err, GraphError::Conflict));
    }

    #[tokio::test]
    async fn a_conditional_move_sends_its_revision_and_never_takes_a_used_name() {
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .and(path("/me/drive/items/item"))
            .and(header("If-Match", "e1"))
            .and(wiremock::matchers::query_param(
                "@microsoft.graph.conflictBehavior",
                "fail",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "parentReference": {"id": "parent"}, "name": "new",
            })))
            .respond_with(ResponseTemplate::new(412))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let client = test_client(&server.uri(), dir.path());

        let err = client
            .move_item_if_match("item", "parent", "new", "e1")
            .await
            .unwrap_err();
        assert!(matches!(err, GraphError::Conflict));
    }

    #[tokio::test]
    async fn an_existing_folder_is_returned_instead_of_a_renamed_copy() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        Mock::given(method("POST"))
            .and(path("/me/drive/items/root/children"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "@microsoft.graph.conflictBehavior": "fail"
            })))
            .respond_with(ResponseTemplate::new(409))
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/me/drive/items/root/children"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "value": [
                    {"id": "file", "name": "Taken", "file": {}},
                    {"id": "folder", "name": "Photos", "folder": {"childCount": 1}},
                ]
            })))
            .mount(&server)
            .await;
        let client = test_client(&server.uri(), dir.path());

        let found = client.create_folder_if_absent("root", "photos").await;
        assert_eq!(found.unwrap().id, "folder");
        let taken = client.create_folder_if_absent("root", "taken").await;
        assert!(matches!(taken, Err(GraphError::Conflict)));
    }

    #[tokio::test]
    async fn api_error_includes_response_body() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        Mock::given(method("GET"))
            .and(path("/me/drive/root"))
            .respond_with(
                ResponseTemplate::new(400)
                    .set_body_json(serde_json::json!({"error": {"code": "invalidRequest"}})),
            )
            .mount(&server)
            .await;

        let client = test_client(&server.uri(), dir.path());
        let err = client.get_drive_root().await.unwrap_err();
        match err {
            GraphError::Api { status, message } => {
                assert_eq!(status, 400);
                assert!(message.contains("invalidRequest"));
            }
            other => panic!("expected Api error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn download_file_writes_atomically() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        Mock::given(method("GET"))
            .and(path("/me/drive/items/item1/content"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"hello world".to_vec()))
            .mount(&server)
            .await;

        let client = test_client(&server.uri(), dir.path());
        let dest = dir.path().join("out.txt");
        client.download_file("item1", &dest).await.unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"hello world");
        // No leftover temp file.
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[tokio::test]
    async fn upload_small_puts_percent_encoded_name() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.txt");
        std::fs::write(&src, b"data").unwrap();

        // Name with a space and '#': URL path must carry the encoded form.
        Mock::given(method("PUT"))
            .and(wiremock::matchers::path_regex(
                r"^/me/drive/items/parent1:/a(%20| )b%23\.txt:/content$",
            ))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "new-item", "name": "a b#.txt", "size": 4, "file": {}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = test_client(&server.uri(), dir.path());
        let item = client
            .upload_file("parent1", "a b#.txt", &src)
            .await
            .unwrap();
        assert_eq!(item.id, "new-item");
    }

    #[tokio::test]
    async fn metadata_429_retries_then_succeeds() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        Mock::given(method("GET"))
            .and(path("/me/drive/root"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
            .up_to_n_times(2)
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/me/drive/root"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "root-id", "name": "root", "folder": {}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = test_client(&server.uri(), dir.path());
        let root = client.get_drive_root().await.unwrap();
        assert_eq!(root.id, "root-id");
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn metadata_429_budget_exhausts_after_four_requests() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        Mock::given(method("GET"))
            .and(path("/me/drive/root"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
            .expect(4)
            .mount(&server)
            .await;

        let client = test_client(&server.uri(), dir.path());
        let err = client.get_drive_root().await.unwrap_err();
        assert!(
            matches!(
                err,
                GraphError::RateLimited {
                    retry_after_secs: 0
                }
            ),
            "expected RateLimited, got {err:?}"
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 4);
    }

    #[tokio::test]
    async fn metadata_429_large_delay_stops_without_waiting() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        Mock::given(method("GET"))
            .and(path("/me/drive/root"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "3600"))
            .expect(1)
            .mount(&server)
            .await;

        let client = test_client(&server.uri(), dir.path());
        let err = client.get_drive_root().await.unwrap_err();
        assert!(
            matches!(
                err,
                GraphError::RateLimited {
                    retry_after_secs: 3600
                }
            ),
            "expected RateLimited with server delay, got {err:?}"
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn metadata_503_retry_after_is_honoured() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        Mock::given(method("GET"))
            .and(path("/me/drive/root"))
            .respond_with(ResponseTemplate::new(503).insert_header("Retry-After", "3600"))
            .expect(1)
            .mount(&server)
            .await;

        let client = test_client(&server.uri(), dir.path());
        let err = client.get_drive_root().await.unwrap_err();
        assert!(
            matches!(
                err,
                GraphError::RateLimited {
                    retry_after_secs: 3600
                }
            ),
            "expected RateLimited, got {err:?}"
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn small_upload_429_retries_with_same_body_and_if_match() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("small.txt");
        std::fs::write(&src, b"payload").unwrap();
        let upload_path = "/me/drive/items/parent1:/small.txt:/content";

        Mock::given(method("PUT"))
            .and(path(upload_path))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path(upload_path))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "new-item", "name": "small.txt", "size": 7, "file": {}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = test_client(&server.uri(), dir.path());
        let item = client
            .upload_file_if_match("parent1", "small.txt", &src, Some("etag-1"))
            .await
            .unwrap();
        assert_eq!(item.id, "new-item");
        let requests = server.received_requests().await.unwrap();
        let puts: Vec<_> = requests
            .iter()
            .filter(|r| r.method.as_str() == "PUT")
            .collect();
        assert_eq!(puts.len(), 2);
        for req in puts {
            assert_eq!(req.body, b"payload");
            assert_eq!(
                req.headers.get("if-match").unwrap().to_str().unwrap(),
                "etag-1"
            );
        }
    }

    fn write_large_upload(dir: &std::path::Path, name: &str) -> (std::path::PathBuf, Vec<u8>) {
        let src = dir.join(name);
        let total = LARGE_FILE_THRESHOLD as usize + 1;
        let data: Vec<u8> = (0..total).map(|i| (i % 251) as u8).collect();
        std::fs::write(&src, &data).unwrap();
        (src, data)
    }

    #[tokio::test]
    async fn chunked_upload_429_then_success_keeps_range_and_body() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let (src, data) = write_large_upload(dir.path(), "big.bin");
        let total = data.len();
        let first_range = format!("bytes 0-{}/{}", UPLOAD_CHUNK_SIZE - 1, total);
        let second_range = format!("bytes {}-{}/{}", UPLOAD_CHUNK_SIZE, total - 1, total);
        let session_url = format!("{}/session/upload", server.uri());

        Mock::given(method("POST"))
            .and(path(
                "/me/drive/items/parent1:/big.bin:/createUploadSession",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "uploadUrl": session_url
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/session/upload"))
            .and(header("Content-Range", first_range.as_str()))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/session/upload"))
            .and(header("Content-Range", first_range.as_str()))
            .respond_with(ResponseTemplate::new(202))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/session/upload"))
            .and(header("Content-Range", second_range.as_str()))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "big-id", "name": "big.bin", "size": total, "file": {}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = test_client(&server.uri(), dir.path());
        let item = client
            .upload_file_if_match("parent1", "big.bin", &src, Some("etag-1"))
            .await
            .unwrap();
        assert_eq!(item.id, "big-id");

        let requests = server.received_requests().await.unwrap();
        let puts: Vec<_> = requests
            .iter()
            .filter(|r| r.method.as_str() == "PUT")
            .collect();
        assert_eq!(puts.len(), 3);
        let ranges: Vec<_> = puts
            .iter()
            .map(|r| {
                r.headers
                    .get("content-range")
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(ranges, vec![first_range.clone(), first_range, second_range]);
        assert_eq!(puts[0].body, puts[1].body);
        assert_eq!(puts[0].body.as_slice(), &data[..UPLOAD_CHUNK_SIZE]);
        assert_eq!(puts[2].body.as_slice(), &data[UPLOAD_CHUNK_SIZE..]);
    }

    #[tokio::test]
    async fn chunked_upload_429_exhaustion_is_rate_limited() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let (src, data) = write_large_upload(dir.path(), "big.bin");
        let session_url = format!("{}/session/upload", server.uri());

        Mock::given(method("POST"))
            .and(path(
                "/me/drive/items/parent1:/big.bin:/createUploadSession",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "uploadUrl": session_url
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/session/upload"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
            .expect(4)
            .mount(&server)
            .await;

        let client = test_client(&server.uri(), dir.path());
        let err = client
            .upload_file_if_match("parent1", "big.bin", &src, Some("etag-1"))
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                GraphError::RateLimited {
                    retry_after_secs: 0
                }
            ),
            "expected RateLimited, got {err:?}"
        );
        let requests = server.received_requests().await.unwrap();
        let puts = requests
            .iter()
            .filter(|r| r.method.as_str() == "PUT")
            .count();
        assert_eq!(puts, 4);
        assert_eq!(data.len(), LARGE_FILE_THRESHOLD as usize + 1);
    }

    #[tokio::test]
    async fn throttled_session_probe_is_rate_limited() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        Mock::given(method("GET"))
            .and(path("/session/throttled"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
            .expect(1)
            .mount(&server)
            .await;

        let client = test_client(&server.uri(), dir.path());
        let err = client
            .upload_session_offset(&format!("{}/session/throttled", server.uri()))
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                GraphError::RateLimited {
                    retry_after_secs: 0
                }
            ),
            "expected RateLimited, got {err:?}"
        );
    }

    #[tokio::test]
    async fn unauthorized_after_rate_limit_attempts_refresh() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        Mock::given(method("GET"))
            .and(path("/me/drive/root"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/me/drive/root"))
            .respond_with(ResponseTemplate::new(401))
            .expect(1)
            .mount(&server)
            .await;

        let token = TokenSet {
            access_token: "test-token".into(),
            refresh_token: None,
            expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
            token_type: "Bearer".into(),
            scope: "Files.ReadWrite.All".into(),
        };
        let auth = Arc::new(AuthManager::for_tests(
            token,
            dir.path().join("tokens.json"),
        ));
        let client = GraphClient::with_base_url(auth, server.uri());
        let err = client.get_drive_root().await.unwrap_err();
        assert!(
            matches!(err, GraphError::Auth(ref m) if m.contains("Token refresh failed after 401")),
            "a 401 after another retry must still attempt a refresh, got {err:?}"
        );
    }
}
