//! The one test that exercises the whole stack: a mock Graph server, the real
//! sync engine, a real SQLite database, and a real FUSE mount.
//!
//! Every layer below has unit tests, and the layers still did not agree. Three
//! separate data-loss bugs shipped and were found by hand — an upload that
//! never left the machine, an upload that overwrote a remote change, an
//! exclusion list nothing consulted — and each one lived exactly in the seam
//! between two well-tested crates. A round trip through the mount is the only
//! thing that looks at the seams.
//!
//! What it asserts, end to end:
//!   1. A delta pass turns a Graph response into rows in the database.
//!   2. The mount shows those rows as files.
//!   3. Reading one downloads its content on demand.
//!   4. Writing one uploads it back — with `If-Match`, carrying what was
//!      written and nothing else.
//!
//! Skipped, loudly, where FUSE is unavailable (containers without `/dev/fuse`).

use graph_client::{auth::TokenSet, AuthManager, GraphClient};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use sync_engine::{Config, Database, SyncEngine};
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Content the mock serves for `hello.txt`, and what a read through the mount
/// must produce.
const REMOTE_CONTENT: &[u8] = b"AAAABBBB";
/// Same length as [`REMOTE_CONTENT`], so the write needs no truncate.
const WRITTEN_CONTENT: &[u8] = b"CHANGED!";
/// The version the client believes it has, and must send back as `If-Match`.
const ETAG: &str = "etag-1";
/// Content written into a file created through the mount.
const NEW_CONTENT: &[u8] = b"scaffolded by npm init\n";

/// FUSE needs `/dev/fuse` and `fusermount3`. Both are absent in some build
/// containers, where the honest outcome is "not run", not "passed".
async fn fuse_available() -> bool {
    tokio::fs::try_exists("/dev/fuse").await.unwrap_or(false)
        && tokio::process::Command::new("fusermount3")
            .arg("--version")
            .output()
            .await
            .is_ok()
}

/// A skip is a test that did not run. That is the right answer on a machine
/// without FUSE and the wrong one in CI, where a silently skipped round trip
/// would look exactly like a passing one — so CI sets `ONEDRIVE_REQUIRE_FUSE`
/// and any skip becomes a failure.
fn skip(reason: &str) {
    if std::env::var_os("ONEDRIVE_REQUIRE_FUSE").is_some() {
        panic!("ONEDRIVE_REQUIRE_FUSE is set but the round trip could not run: {reason}");
    }
    eprintln!("SKIPPED: {reason}");
}

fn test_graph(server_uri: &str, token_dir: &Path) -> Arc<GraphClient> {
    Arc::new(GraphClient::with_base_url(
        test_auth(token_dir),
        server_uri.to_string(),
    ))
}

fn test_auth(token_dir: &Path) -> Arc<AuthManager> {
    let token = TokenSet {
        access_token: "test-token".into(),
        refresh_token: Some("refresh".into()),
        expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
        token_type: "Bearer".into(),
        scope: "Files.ReadWrite.All".into(),
    };
    Arc::new(AuthManager::for_tests(token, token_dir.join("tokens.json")))
}

fn test_config(sync_dir: &Path) -> Config {
    Config {
        sync_dir: sync_dir.to_path_buf(),
        client_id: "test-client".into(),
        tenant_id: "common".into(),
        excluded_patterns: Config::default_excluded_patterns(),
        sync_folders: vec![],
        on_demand: true,
        max_upload_threads: 1,
        max_download_threads: 1,
        delta_poll_interval_secs: 3600,
        max_cache_size_gb: 0.0,
        upload_debounce_secs: 0,
        auth_method: "device_code".into(),
    }
}

/// One file, `hello.txt`, in the root of a drive whose root item is `root`.
async fn mock_graph() -> MockServer {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/me/drive/root"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "root",
            "name": "root",
            "folder": { "childCount": 1 }
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/me/drive/items/root/delta"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "value": [{
                "id": "file1",
                "name": "hello.txt",
                "eTag": ETAG,
                "cTag": "ctag-1",
                "size": REMOTE_CONTENT.len(),
                "lastModifiedDateTime": "2026-01-01T00:00:00Z",
                "createdDateTime": "2026-01-01T00:00:00Z",
                "file": { "mimeType": "text/plain" },
                "parentReference": { "id": "root", "path": "/drive/root:" }
            }],
            "@odata.deltaLink": "https://example.invalid/delta?token=next"
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/me/drive/items/file1/content"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(REMOTE_CONTENT))
        .mount(&server)
        .await;

    // Upload target: PUT /me/drive/items/{parent}:/{name}:/content
    Mock::given(method("PUT"))
        .and(path_regex(r"^/me/drive/items/root:/hello\.txt:/content$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "file1",
            "name": "hello.txt",
            "eTag": "etag-2",
            "cTag": "ctag-2",
            "size": WRITTEN_CONTENT.len(),
            "lastModifiedDateTime": "2026-01-02T00:00:00Z",
            "file": { "mimeType": "text/plain" },
            "parentReference": { "id": "root" }
        })))
        .mount(&server)
        .await;

    server
}

/// The upload happens in a background task after `release()`, so it has not
/// necessarily reached the server by the time `close()` returns. Waits for the
/// PUT rather than sleeping a guessed interval.
async fn await_upload(server: &MockServer, within: Duration) -> wiremock::Request {
    let deadline = Instant::now() + within;
    loop {
        let requests = server.received_requests().await.unwrap_or_default();
        if let Some(req) = requests.into_iter().find(|r| r.method.as_str() == "PUT") {
            return req;
        }
        assert!(
            Instant::now() < deadline,
            "no upload reached the server within {within:?} — the edit made \
             through the mount never left the machine"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Whether the saved file ended up on OneDrive under its real name — either
/// because the upload addressed it correctly, or because a rename corrected it
/// afterwards. Both are right; only the destination matters.
async fn await_named_correctly(server: &MockServer, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    loop {
        let requests = server.received_requests().await.unwrap_or_default();
        let landed = requests.iter().any(|r| {
            (r.method.as_str() == "PUT" && r.url.path().contains("notes.md:"))
                || r.method.as_str() == "PATCH"
        });
        if landed {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Whether a request with the given method reached the server in time.
async fn await_request(server: &MockServer, verb: &str, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    loop {
        let requests = server.received_requests().await.unwrap_or_default();
        if requests.iter().any(|r| r.method.as_str() == verb) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn edit_through_the_mount_reaches_onedrive() {
    if !fuse_available().await {
        skip("no /dev/fuse or fusermount3 available");
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let mountpoint = tmp.path().join("mount");
    let cache_dir = tmp.path().join("cache");
    std::fs::create_dir_all(&mountpoint).unwrap();
    std::fs::create_dir_all(&cache_dir).unwrap();

    let server = mock_graph().await;
    let graph = test_graph(&server.uri(), tmp.path());
    let db = Arc::new(Database::open(&tmp.path().join("items.db")).unwrap());
    let config = Arc::new(test_config(&mountpoint));

    // ── 1. Delta pass: Graph response → database rows ──────────────────────
    let token = TokenSet {
        access_token: "test-token".into(),
        refresh_token: Some("refresh".into()),
        expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
        token_type: "Bearer".into(),
        scope: "Files.ReadWrite.All".into(),
    };
    let auth = Arc::new(AuthManager::for_tests(token, tmp.path().join("t2.json")));
    let (engine, _events) = SyncEngine::new(
        Arc::clone(&config),
        Arc::clone(&db),
        Arc::clone(&graph),
        auth,
        Some(cache_dir.clone()),
    );
    engine.sync_once().await.expect("delta pass");

    let item = db
        .get_item_by_id("file1")
        .await
        .unwrap()
        .expect("the delta response should have produced a row for hello.txt");
    assert_eq!(item.name, "hello.txt");
    assert!(
        item.is_placeholder,
        "on-demand mode must record the file without downloading it"
    );

    // ── 2. Mount ───────────────────────────────────────────────────────────
    let fs = vfs::OneDriveFS::new(
        Arc::clone(&db),
        Arc::clone(&graph),
        mountpoint.clone(),
        cache_dir.clone(),
        config.excluded_patterns.clone(),
        Duration::from_secs(900),
    )
    .await
    .expect("build filesystem");

    let inodes = fs.inode_counts();
    assert_eq!(inodes.total().await, 0);
    let pending = fs.pending_uploads();
    let mount_handle = match fuse3::raw::Session::new(fuse3::MountOptions::default())
        .mount_with_unprivileged(fs, &mountpoint)
        .await
    {
        Ok(handle) => handle,
        Err(e) => {
            // Sandboxes permit /dev/fuse to exist but not to be mounted.
            skip(&format!("could not mount FUSE: {e}"));
            return;
        }
    };

    // Filesystem calls block the calling thread, so they must not run on the
    // runtime thread that is serving them.
    let mp = mountpoint.clone();
    let result = tokio::task::spawn_blocking(move || {
        // ── 3. The mount shows what the delta recorded ─────────────────────
        let names: Vec<String> = std::fs::read_dir(&mp)
            .expect("readdir on the mount")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(
            names.contains(&"hello.txt".to_string()),
            "the mount should list the file the delta pass recorded, got {names:?}"
        );

        // ── 4. Reading downloads it on demand ──────────────────────────────
        let file = mp.join("hello.txt");
        let read = std::fs::read(&file).expect("read through the mount");
        assert_eq!(
            read, REMOTE_CONTENT,
            "reading a placeholder must fetch its content from OneDrive"
        );

        // ── 5. Writing queues an upload ────────────────────────────────────
        // Same length as the original, so this is a pure write with no
        // truncate — the narrowest path that still proves the round trip.
        use std::io::Write;
        let mut fh = std::fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .expect("open for write through the mount");
        fh.write_all(WRITTEN_CONTENT).expect("write");
        fh.flush().expect("flush");
        drop(fh);
    })
    .await;

    // Unmount before asserting, so a failed assertion cannot leave a mount
    // behind that hangs anything walking the temp directory.
    let upload = if result.is_ok() {
        tokio::time::timeout(Duration::from_secs(5), async {
            while pending.count().await == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("release scheduled the edit");
        assert_eq!(engine.free_up_space().await, 0);
        pending.flush_now().await;
        assert!(pending.wait_idle(Duration::from_secs(15)).await);
        assert_eq!(engine.pending_uploads().await, 0);
        Some(await_upload(&server, Duration::from_secs(15)).await)
    } else {
        None
    };
    let tracked = inodes.total().await;
    let _ = mount_handle.unmount().await;
    result.expect("filesystem operations through the mount");
    assert_eq!(tracked, 1);

    let upload = upload.unwrap();
    assert_eq!(
        upload.body, WRITTEN_CONTENT,
        "the upload must carry what was written through the mount"
    );
    assert_eq!(
        upload
            .headers
            .get("if-match")
            .map(|v| v.to_str().unwrap_or_default()),
        Some(ETAG),
        "the upload must be conditional on the version we last synced, or a \
         change made on OneDrive meanwhile is silently overwritten"
    );
}

/// Creating a file through the mount, which the round trip above never did.
///
/// A new file gets a temporary `_local_*` ID and lives only in the cache until
/// the upload finishes. Three separate bugs lived in that window, and all three
/// showed up the first time anyone ran `npm init` inside the mount:
///
///   * `getattr` answered from the database, so a file that had just been
///     written stat'd as 0 bytes and read back empty — while `fsync()` returned
///     success. Tools that write-then-read saw an empty file.
///   * the real OneDrive ID the upload returned was thrown away, leaving a row
///     that owned the path under an ID Graph had never issued. Every later delta
///     collided with it on `local_path`.
///   * that collision rolled back the whole delta batch, so one created file
///     could stop sync recording anything at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_created_through_the_mount_is_readable_and_adopts_its_real_id() {
    if !fuse_available().await {
        skip("no /dev/fuse or fusermount3 available");
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let mountpoint = tmp.path().join("mount");
    let cache_dir = tmp.path().join("cache");
    std::fs::create_dir_all(&mountpoint).unwrap();
    std::fs::create_dir_all(&cache_dir).unwrap();

    let server = mock_graph().await;
    // The upload of a newly created file answers with the ID OneDrive assigned.
    Mock::given(method("PUT"))
        .and(path_regex(r"^/me/drive/items/root:/created\.txt:/content$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "real-id-from-graph",
            "name": "created.txt",
            "eTag": "etag-new",
            "cTag": "ctag-new",
            "size": NEW_CONTENT.len(),
            "lastModifiedDateTime": "2026-01-03T00:00:00Z",
            "file": { "mimeType": "text/plain" },
            "parentReference": { "id": "root" }
        })))
        .mount(&server)
        .await;

    let graph = test_graph(&server.uri(), tmp.path());
    let db = Arc::new(Database::open(&tmp.path().join("items.db")).unwrap());
    let config = Arc::new(test_config(&mountpoint));

    let token = TokenSet {
        access_token: "test-token".into(),
        refresh_token: Some("refresh".into()),
        expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
        token_type: "Bearer".into(),
        scope: "Files.ReadWrite.All".into(),
    };
    let auth = Arc::new(AuthManager::for_tests(token, tmp.path().join("t2.json")));
    let (engine, _events) = SyncEngine::new(
        Arc::clone(&config),
        Arc::clone(&db),
        Arc::clone(&graph),
        auth,
        Some(cache_dir.clone()),
    );
    // Establishes the root, so the mount has a directory to create into.
    engine.sync_once().await.expect("delta pass");

    let fs = vfs::OneDriveFS::new(
        Arc::clone(&db),
        Arc::clone(&graph),
        mountpoint.clone(),
        cache_dir.clone(),
        config.excluded_patterns.clone(),
        // No debounce: these tests assert on what reaches OneDrive, and the
        // debounce is covered by its own tests in `pending`.
        Duration::ZERO,
    )
    .await
    .expect("build filesystem");

    let mount_handle = match fuse3::raw::Session::new(fuse3::MountOptions::default())
        .mount_with_unprivileged(fs, &mountpoint)
        .await
    {
        Ok(handle) => handle,
        Err(e) => {
            skip(&format!("could not mount FUSE: {e}"));
            return;
        }
    };

    let mp = mountpoint.clone();
    let result = tokio::task::spawn_blocking(move || {
        use std::io::Write;
        let file = mp.join("created.txt");

        // Exactly what a scaffolding tool does: create, write, fsync, close.
        let mut fh = std::fs::File::create(&file).expect("create through the mount");
        fh.write_all(NEW_CONTENT).expect("write");
        fh.sync_all().expect("fsync");
        drop(fh);

        // Immediately — no waiting for the upload. fsync() said the data was
        // durable, so stat and read must agree with it right now.
        let meta = std::fs::metadata(&file).expect("stat the file just written");
        assert_eq!(
            meta.len(),
            NEW_CONTENT.len() as u64,
            "a file reports {} bytes straight after a successful fsync — this is \
             what made `npm init` produce an empty package.json",
            meta.len()
        );

        let read_back = std::fs::read(&file).expect("read back what was just written");
        assert_eq!(
            read_back, NEW_CONTENT,
            "reading a just-written file must return what was written"
        );
    })
    .await;

    let upload = if result.is_ok() {
        Some(await_upload(&server, Duration::from_secs(15)).await)
    } else {
        None
    };
    let _ = mount_handle.unmount().await;
    result.expect("filesystem operations through the mount");
    assert_eq!(
        upload.unwrap().body,
        NEW_CONTENT,
        "the created file must reach OneDrive with its content"
    );

    // ── The real ID must be adopted ────────────────────────────────────────
    // Poll: the database write happens in the upload's background task.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if db
            .get_item_by_id("real-id-from-graph")
            .await
            .unwrap()
            .is_some()
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the row still holds the temporary _local_ ID after the upload \
             returned a real one — every later delta will collide with it on \
             local_path"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // ── And a later delta must be able to record over it ────────────────────
    // This is the failure that stopped sync entirely: the collision aborted the
    // whole batch, not just the one row.
    db.upsert_items_batch(vec![sync_engine::DbItem {
        id: "real-id-from-graph".into(),
        local_path: mountpoint.join("created.txt"),
        name: "created.txt".into(),
        parent_id: Some("root".into()),
        etag: Some("etag-new".into()),
        ctag: None,
        size: NEW_CONTENT.len() as u64,
        modified_at: None,
        created_at: None,
        sha1_hash: None,
        quick_xor_hash: None,
        is_folder: false,
        is_placeholder: false,
        sync_state: sync_engine::SyncState::Synced,
        pinned: false,
    }])
    .await
    .expect("a delta pass must be able to record a file created through the mount");
}

/// Deleting a file within seconds of writing it did not take: the file came
/// back, with its content.
///
/// A locally created file uploads in the background after `release()`. `unlink()`
/// deleted the row and the cached copy, but the upload was already in flight —
/// and on completion it re-read the row, found it gone, fell back to its own
/// stale copy and wrote it back. Meanwhile the upload had created the file on
/// OneDrive, so the resurrected row pointed at real remote content.
///
/// `unlink()` could not have prevented it. For a `_local_*` item there is
/// nothing on OneDrive to delete at the time it runs; the remote copy only comes
/// into existence when the upload finishes. Removing it belongs to the upload.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleting_a_file_while_its_upload_is_in_flight_makes_the_delete_win() {
    if !fuse_available().await {
        skip("no /dev/fuse or fusermount3 available");
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let mountpoint = tmp.path().join("mount");
    let cache_dir = tmp.path().join("cache");
    std::fs::create_dir_all(&mountpoint).unwrap();
    std::fs::create_dir_all(&cache_dir).unwrap();

    let server = mock_graph().await;
    // Held open long enough that the unlink lands mid-upload every run, rather
    // than depending on how fast the machine is.
    Mock::given(method("PUT"))
        .and(path_regex(r"^/me/drive/items/root:/churn\.bin:/content$"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(2))
                .set_body_json(serde_json::json!({
                    "id": "uploaded-then-deleted",
                    "name": "churn.bin",
                    "eTag": "etag-churn",
                    "size": NEW_CONTENT.len(),
                    "lastModifiedDateTime": "2026-01-04T00:00:00Z",
                    "file": { "mimeType": "application/octet-stream" },
                    "parentReference": { "id": "root" }
                })),
        )
        .mount(&server)
        .await;
    // The upload must clean up after itself.
    Mock::given(method("DELETE"))
        .and(path("/me/drive/items/uploaded-then-deleted"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;

    let graph = test_graph(&server.uri(), tmp.path());
    let db = Arc::new(Database::open(&tmp.path().join("items.db")).unwrap());
    let config = Arc::new(test_config(&mountpoint));

    let token = TokenSet {
        access_token: "test-token".into(),
        refresh_token: Some("refresh".into()),
        expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
        token_type: "Bearer".into(),
        scope: "Files.ReadWrite.All".into(),
    };
    let auth = Arc::new(AuthManager::for_tests(token, tmp.path().join("t2.json")));
    let (engine, _events) = SyncEngine::new(
        Arc::clone(&config),
        Arc::clone(&db),
        Arc::clone(&graph),
        auth,
        Some(cache_dir.clone()),
    );
    engine.sync_once().await.expect("delta pass");

    let fs = vfs::OneDriveFS::new(
        Arc::clone(&db),
        Arc::clone(&graph),
        mountpoint.clone(),
        cache_dir.clone(),
        config.excluded_patterns.clone(),
        // No debounce: these tests assert on what reaches OneDrive, and the
        // debounce is covered by its own tests in `pending`.
        Duration::ZERO,
    )
    .await
    .expect("build filesystem");

    let mount_handle = match fuse3::raw::Session::new(fuse3::MountOptions::default())
        .mount_with_unprivileged(fs, &mountpoint)
        .await
    {
        Ok(handle) => handle,
        Err(e) => {
            skip(&format!("could not mount FUSE: {e}"));
            return;
        }
    };

    let mp = mountpoint.clone();
    let written = tokio::task::spawn_blocking(move || {
        use std::io::Write;
        let mut fh = std::fs::File::create(mp.join("churn.bin")).expect("create");
        fh.write_all(NEW_CONTENT).expect("write");
        drop(fh);
    })
    .await;

    // Delete only once the upload is genuinely in flight. The mock holds the
    // PUT open for 2s, so waiting for the request to arrive puts the unlink
    // squarely inside the window — rather than relying on it losing a race it
    // is now designed to win.
    let started = await_request(&server, "PUT", Duration::from_secs(15)).await;
    let mp = mountpoint.clone();
    let result = tokio::task::spawn_blocking(move || {
        let file = mp.join("churn.bin");
        std::fs::remove_file(&file).expect("delete while the upload is in flight");
        assert!(
            !file.exists(),
            "the file must be gone the moment unlink() returns"
        );
    })
    .await;
    written.expect("write through the mount");
    assert!(
        started,
        "the upload never started, so there was no window to test"
    );

    // Outlast the upload, so the completion path has run.
    let outcome = if result.is_ok() {
        let deleted = await_request(&server, "DELETE", Duration::from_secs(15)).await;
        // And it must still be gone once everything has settled.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let row = db.get_item_by_id("uploaded-then-deleted").await.unwrap();
        let still_there = mountpoint.join("churn.bin");
        Some((deleted, row, still_there.exists()))
    } else {
        None
    };
    let _ = mount_handle.unmount().await;
    result.expect("filesystem operations through the mount");

    let (deleted, row, path_exists) = outcome.unwrap();
    assert!(
        deleted,
        "the upload created the file on OneDrive after the local delete and never \
         removed it — the file comes back on the next delta, and a rewrite of the \
         same name gets 409 nameAlreadyExists"
    );
    assert!(
        row.is_none(),
        "the completed upload wrote the deleted file's row back — this is the \
         resurrection: delete a file within seconds of writing it and it returns"
    );
    assert!(!path_exists, "the deleted file reappeared in the mount");
}

/// The atomic save: write a temp file, then rename it over the target.
///
/// This is how vim, VS Code and most build tools save — it is the normal case,
/// not an edge case. It lost the target file: `README.md` disappeared and
/// `README.md.tmp.194149.5089d5eff10a` was left holding the content.
///
/// `rename()` was not the culprit; it applies the rename locally. The upload of
/// the temp file was still in flight, having started under the temp name, so
/// OneDrive ended up holding the file under *that* name. The next delta then
/// dragged the temp name back down over the local one — the target vanished and
/// the temp file appeared, which reads exactly like data loss.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_atomic_save_leaves_the_file_under_its_real_name() {
    if !fuse_available().await {
        skip("no /dev/fuse or fusermount3 available");
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let mountpoint = tmp.path().join("mount");
    let cache_dir = tmp.path().join("cache");
    std::fs::create_dir_all(&mountpoint).unwrap();
    std::fs::create_dir_all(&cache_dir).unwrap();

    let server = mock_graph().await;
    // The temp file's upload, held open so the rename lands mid-flight —
    // which is what happens in practice, and made the bug deterministic.
    Mock::given(method("PUT"))
        .and(path_regex(
            r"^/me/drive/items/root:/notes\.md\.tmp\.[0-9a-f]+:/content$",
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(2))
                .set_body_json(serde_json::json!({
                    "id": "saved-item",
                    "name": "notes.md.tmp.194149",
                    "eTag": "etag-tmp",
                    "size": NEW_CONTENT.len(),
                    "lastModifiedDateTime": "2026-01-05T00:00:00Z",
                    "file": { "mimeType": "text/markdown" },
                    "parentReference": { "id": "root" }
                })),
        )
        .mount(&server)
        .await;
    // The upload re-reads the row after waiting, so it often addresses the final
    // name directly — the case the debounce is for.
    Mock::given(method("PUT"))
        .and(path_regex(r"^/me/drive/items/root:/notes\.md:/content$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "saved-item",
            "name": "notes.md",
            "eTag": "etag-final",
            "size": NEW_CONTENT.len(),
            "lastModifiedDateTime": "2026-01-05T00:00:01Z",
            "file": { "mimeType": "text/markdown" },
            "parentReference": { "id": "root" }
        })))
        .mount(&server)
        .await;
    // And when it does go out under the temp name, a PATCH corrects it.
    Mock::given(method("PATCH"))
        .and(path("/me/drive/items/saved-item"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "saved-item",
            "name": "notes.md",
            "eTag": "etag-final",
            "size": NEW_CONTENT.len(),
            "lastModifiedDateTime": "2026-01-05T00:00:01Z",
            "file": { "mimeType": "text/markdown" },
            "parentReference": { "id": "root" }
        })))
        .mount(&server)
        .await;

    let graph = test_graph(&server.uri(), tmp.path());
    let db = Arc::new(Database::open(&tmp.path().join("items.db")).unwrap());
    let config = Arc::new(test_config(&mountpoint));

    let token = TokenSet {
        access_token: "test-token".into(),
        refresh_token: Some("refresh".into()),
        expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
        token_type: "Bearer".into(),
        scope: "Files.ReadWrite.All".into(),
    };
    let auth = Arc::new(AuthManager::for_tests(token, tmp.path().join("t2.json")));
    let (engine, _events) = SyncEngine::new(
        Arc::clone(&config),
        Arc::clone(&db),
        Arc::clone(&graph),
        auth,
        Some(cache_dir.clone()),
    );
    engine.sync_once().await.expect("delta pass");

    let fs = vfs::OneDriveFS::new(
        Arc::clone(&db),
        Arc::clone(&graph),
        mountpoint.clone(),
        cache_dir.clone(),
        config.excluded_patterns.clone(),
        // No debounce: these tests assert on what reaches OneDrive, and the
        // debounce is covered by its own tests in `pending`.
        Duration::ZERO,
    )
    .await
    .expect("build filesystem");

    let mount_handle = match fuse3::raw::Session::new(fuse3::MountOptions::default())
        .mount_with_unprivileged(fs, &mountpoint)
        .await
    {
        Ok(handle) => handle,
        Err(e) => {
            skip(&format!("could not mount FUSE: {e}"));
            return;
        }
    };

    let mp = mountpoint.clone();
    let result = tokio::task::spawn_blocking(move || {
        use std::io::Write;
        let target = mp.join("notes.md");
        let temp = mp.join("notes.md.tmp.194149");

        let mut fh = std::fs::File::create(&temp).expect("create the temp file");
        fh.write_all(NEW_CONTENT).expect("write");
        drop(fh);
        std::fs::rename(&temp, &target).expect("rename the temp file over the target");

        assert!(
            target.exists(),
            "the saved file is missing straight after the rename"
        );
        assert!(
            !temp.exists(),
            "the temp file is still there — the rename did not replace it"
        );
        assert_eq!(
            std::fs::read(&target).expect("read the saved file"),
            NEW_CONTENT,
            "the saved file must hold what was written"
        );
    })
    .await;

    // Let the in-flight upload finish and correct itself.
    let outcome = if result.is_ok() {
        // Either route is correct; what matters is where the file ends up.
        let landed = await_named_correctly(&server, Duration::from_secs(15)).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let row = db.get_item_by_id("saved-item").await.unwrap();
        Some((
            landed,
            row,
            mountpoint.join("notes.md").exists(),
            mountpoint.join("notes.md.tmp.194149").exists(),
        ))
    } else {
        None
    };
    let _ = mount_handle.unmount().await;
    result.expect("filesystem operations through the mount");

    let (landed, row, target_there, temp_there) = outcome.unwrap();
    assert!(
        landed,
        "OneDrive ended up holding the file as `notes.md.tmp.194149` — the next \
         delta renames the local file back to that and the saved file disappears"
    );
    let row = row.expect("the saved file must still have a row");
    assert_eq!(
        row.name, "notes.md",
        "the row must carry the name the file was saved under"
    );
    assert!(
        target_there,
        "the saved file vanished after the upload settled"
    );
    assert!(
        !temp_there,
        "the temp name came back — this is what made an edit look like data loss"
    );
}

/// The debounce's actual payoff: a file written and deleted inside the quiet
/// period never reaches OneDrive at all.
///
/// Before, every close started an upload immediately, so a scratch file raced
/// its own delete — and the fixes for that race are recovery, not prevention:
/// the file is created remotely and then removed again. Waiting for quiet means
/// there is nothing to recover from, and no request is spent either.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_deleted_inside_the_quiet_period_never_uploads() {
    if !fuse_available().await {
        skip("no /dev/fuse or fusermount3 available");
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let mountpoint = tmp.path().join("mount");
    let cache_dir = tmp.path().join("cache");
    std::fs::create_dir_all(&mountpoint).unwrap();
    std::fs::create_dir_all(&cache_dir).unwrap();

    let server = mock_graph().await;
    let graph = test_graph(&server.uri(), tmp.path());
    let db = Arc::new(Database::open(&tmp.path().join("items.db")).unwrap());
    let config = Arc::new(test_config(&mountpoint));

    let token = TokenSet {
        access_token: "test-token".into(),
        refresh_token: Some("refresh".into()),
        expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
        token_type: "Bearer".into(),
        scope: "Files.ReadWrite.All".into(),
    };
    let auth = Arc::new(AuthManager::for_tests(token, tmp.path().join("t2.json")));
    let (engine, _events) = SyncEngine::new(
        Arc::clone(&config),
        Arc::clone(&db),
        Arc::clone(&graph),
        auth,
        Some(cache_dir.clone()),
    );
    engine.sync_once().await.expect("delta pass");

    let fs = vfs::OneDriveFS::new(
        Arc::clone(&db),
        Arc::clone(&graph),
        mountpoint.clone(),
        cache_dir.clone(),
        config.excluded_patterns.clone(),
        // Long enough that the delete lands well inside it, short enough that a
        // failing test does not hang.
        Duration::from_secs(30),
    )
    .await
    .expect("build filesystem");
    let pending = fs.pending_uploads();

    let mount_handle = match fuse3::raw::Session::new(fuse3::MountOptions::default())
        .mount_with_unprivileged(fs, &mountpoint)
        .await
    {
        Ok(handle) => handle,
        Err(e) => {
            skip(&format!("could not mount FUSE: {e}"));
            return;
        }
    };

    let mp = mountpoint.clone();
    let result = tokio::task::spawn_blocking(move || {
        use std::io::Write;
        let file = mp.join("scratch.bin");
        let mut fh = std::fs::File::create(&file).expect("create");
        fh.write_all(NEW_CONTENT).expect("write");
        drop(fh);
        std::fs::remove_file(&file).expect("delete inside the quiet period");
    })
    .await;

    let outcome = if result.is_ok() {
        // No upload should ever be attempted, so there is nothing to wait for
        // except the absence of one.
        let uploaded = await_request(&server, "PUT", Duration::from_secs(3)).await;
        Some((uploaded, pending.count().await))
    } else {
        None
    };
    let _ = mount_handle.unmount().await;
    result.expect("filesystem operations through the mount");

    let (uploaded, still_queued) = outcome.unwrap();
    assert!(
        !uploaded,
        "a file created and deleted inside the quiet period was uploaded anyway — \
         the wait is not preventing the race, only papering over it"
    );
    assert_eq!(
        still_queued, 0,
        "the deleted file is still queued, so it will upload later and come back"
    );
}

/// A `chmod +x` made before the upload finishes must still apply afterwards.
///
/// OneDrive has nowhere to store a mode, so the client keeps it. Two things had
/// to be true and neither was: the mode had to be persisted at all — `setattr`
/// accepted it and dropped it, so `chmod +x` returned success and changed
/// nothing — and it had to survive the upload adopting the real OneDrive ID.
/// The mode is keyed by item ID, and adoption changes that ID, so a mode set
/// while the upload was in flight was orphaned under a `_local_*` key nothing
/// would ever ask about again. The cache file already moves across adoption;
/// the mode has to move with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chmod_survives_the_upload_that_adopts_a_real_id() {
    if !fuse_available().await {
        skip("no /dev/fuse or fusermount3 available");
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let mountpoint = tmp.path().join("mount");
    let cache_dir = tmp.path().join("cache");
    std::fs::create_dir_all(&mountpoint).unwrap();
    std::fs::create_dir_all(&cache_dir).unwrap();

    let server = mock_graph().await;
    // A created file uploads to its own name, and comes back with a real ID.
    Mock::given(method("PUT"))
        .and(path_regex(r"^/me/drive/items/root:/run\.sh:/content$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "real-id-for-run-sh",
            "name": "run.sh",
            "eTag": "etag-run",
            "size": 20,
            "lastModifiedDateTime": "2026-01-05T00:00:00Z",
            "file": { "mimeType": "application/x-shellscript" },
            "parentReference": { "id": "root" }
        })))
        .mount(&server)
        .await;

    let graph = test_graph(&server.uri(), tmp.path());
    let db = Arc::new(Database::open(&tmp.path().join("items.db")).unwrap());
    let config = Arc::new(test_config(&mountpoint));

    let token = TokenSet {
        access_token: "test-token".into(),
        refresh_token: Some("refresh".into()),
        expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
        token_type: "Bearer".into(),
        scope: "Files.ReadWrite.All".into(),
    };
    let auth = Arc::new(AuthManager::for_tests(token, tmp.path().join("t2.json")));
    let (engine, _events) = SyncEngine::new(
        Arc::clone(&config),
        Arc::clone(&db),
        Arc::clone(&graph),
        auth,
        Some(cache_dir.clone()),
    );
    engine.sync_once().await.expect("delta pass");

    let fs = vfs::OneDriveFS::new(
        Arc::clone(&db),
        Arc::clone(&graph),
        mountpoint.clone(),
        cache_dir.clone(),
        config.excluded_patterns.clone(),
        Duration::ZERO,
    )
    .await
    .expect("build filesystem");

    let mount_handle = match fuse3::raw::Session::new(fuse3::MountOptions::default())
        .mount_with_unprivileged(fs, &mountpoint)
        .await
    {
        Ok(handle) => handle,
        Err(e) => {
            skip(&format!("could not mount FUSE: {e}"));
            return;
        }
    };

    let mp = mountpoint.clone();
    let result = tokio::task::spawn_blocking(move || {
        use std::os::unix::fs::PermissionsExt;
        let script = mp.join("run.sh");
        std::fs::write(&script, b"#!/bin/sh\necho hi\n").expect("write script");

        let mut perms = std::fs::metadata(&script).expect("stat").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).expect("chmod +x");

        let after_chmod = std::fs::metadata(&script)
            .expect("stat after chmod")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            after_chmod, 0o755,
            "chmod +x returned success and changed nothing — the exec bit was \
             never applied, so a script the user made executable will not run"
        );
    })
    .await;

    // Let the upload land and adopt the real OneDrive ID.
    let _ = await_upload(&server, Duration::from_secs(10)).await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    let mp = mountpoint.clone();
    let after = tokio::task::spawn_blocking(move || {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(mp.join("run.sh"))
            .expect("stat after the upload adopted the real ID")
            .permissions()
            .mode()
            & 0o777
    })
    .await;

    let _ = mount_handle.unmount().await;
    result.expect("the pre-upload half panicked");
    assert_eq!(
        after.expect("stat panicked"),
        0o755,
        "the mode was lost when the upload adopted the real OneDrive ID — it is \
         keyed by item ID, and nothing carried it across the swap"
    );
}

/// A download that ends early must be refused, not served as a short file.
///
/// The placeholder's size comes from the delta pass. If the object changes on
/// OneDrive before anyone reads it, the download brings a different number of
/// bytes — and serving those means the reader asked about a file of one size
/// and received another, with no error. Worse, `getattr` answers from the cache
/// file, so the wrong size becomes what `stat` reports from then on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_short_download_is_refused_rather_than_served_truncated() {
    if !fuse_available().await {
        skip("no /dev/fuse or fusermount3 available");
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let mountpoint = tmp.path().join("mount");
    let cache_dir = tmp.path().join("cache");
    std::fs::create_dir_all(&mountpoint).unwrap();
    std::fs::create_dir_all(&cache_dir).unwrap();

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/me/drive/root"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "root", "name": "root", "folder": { "childCount": 1 }
        })))
        .mount(&server)
        .await;
    // The delta says 4096 bytes...
    Mock::given(method("GET"))
        .and(path("/me/drive/items/root/delta"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "value": [{
                "id": "short1",
                "name": "report.pdf",
                "eTag": "etag-1",
                "size": 4096,
                "lastModifiedDateTime": "2026-01-01T00:00:00Z",
                "file": { "mimeType": "application/pdf" },
                "parentReference": { "id": "root", "path": "/drive/root:" }
            }],
            "@odata.deltaLink": "https://example.invalid/delta?token=next"
        })))
        .mount(&server)
        .await;
    // ...but the content is half that, as it would be if the object changed.
    Mock::given(method("GET"))
        .and(path("/me/drive/items/short1/content"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b'x'; 2048]))
        .mount(&server)
        .await;

    let graph = test_graph(&server.uri(), tmp.path());
    let db = Arc::new(Database::open(&tmp.path().join("items.db")).unwrap());
    let config = Arc::new(test_config(&mountpoint));

    let token = TokenSet {
        access_token: "test-token".into(),
        refresh_token: Some("refresh".into()),
        expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
        token_type: "Bearer".into(),
        scope: "Files.ReadWrite.All".into(),
    };
    let auth = Arc::new(AuthManager::for_tests(token, tmp.path().join("t2.json")));
    let (engine, _events) = SyncEngine::new(
        Arc::clone(&config),
        Arc::clone(&db),
        Arc::clone(&graph),
        auth,
        Some(cache_dir.clone()),
    );
    engine.sync_once().await.expect("delta pass");

    let fs = vfs::OneDriveFS::new(
        Arc::clone(&db),
        Arc::clone(&graph),
        mountpoint.clone(),
        cache_dir.clone(),
        config.excluded_patterns.clone(),
        Duration::ZERO,
    )
    .await
    .expect("build filesystem");

    let mount_handle = match fuse3::raw::Session::new(fuse3::MountOptions::default())
        .mount_with_unprivileged(fs, &mountpoint)
        .await
    {
        Ok(handle) => handle,
        Err(e) => {
            skip(&format!("could not mount FUSE: {e}"));
            return;
        }
    };

    let mp = mountpoint.clone();
    let cache = cache_dir.clone();
    let result = tokio::task::spawn_blocking(move || {
        use std::os::unix::fs::MetadataExt;
        let file = mp.join("report.pdf");

        // A placeholder holds nothing, and must say so — otherwise `du` claims
        // disk that is not in use and on-demand cannot be seen to be working.
        let md = std::fs::metadata(&file).expect("stat placeholder");
        assert_eq!(md.len(), 4096, "a placeholder must report the real size");
        assert_eq!(
            md.blocks(),
            0,
            "a placeholder reported {} allocated blocks for content it does not hold",
            md.blocks()
        );

        let err = std::fs::read(&file)
            .expect_err("a download that brought 2048 of 4096 bytes must not be served");
        assert_eq!(
            err.raw_os_error(),
            Some(libc::EIO),
            "expected EIO for a download that disagreed with the placeholder, got {err:?}"
        );

        assert!(
            !cache.join("short1").exists(),
            "the truncated download was left in the cache — it looks hydrated, it \
             is not, and getattr answers from it"
        );
    })
    .await;

    let _ = mount_handle.unmount().await;
    result.expect("assertions ran on the mount");
}

// Exercise the actual FUSE callbacks even on runners without a kernel mount.
// A separate process owns the first SQLite connection and all upload tasks.
async fn edit_fixture(
    root: &Path,
    server: &MockServer,
) -> (Arc<Database>, Arc<SyncEngine>, vfs::OneDriveFS) {
    selected_fixture(root, server, vec![]).await
}

async fn selected_fixture(
    root: &Path,
    server: &MockServer,
    folders: Vec<String>,
) -> (Arc<Database>, Arc<SyncEngine>, vfs::OneDriveFS) {
    let mount = root.join("mount");
    std::fs::create_dir_all(&mount).unwrap();
    let db = Arc::new(Database::open(&root.join("items.db")).unwrap());
    let graph = test_graph(&server.uri(), root);
    let auth = Arc::new(AuthManager::for_tests(
        TokenSet {
            access_token: "test".into(),
            refresh_token: None,
            expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
            token_type: "Bearer".into(),
            scope: String::new(),
        },
        root.join("auth.json"),
    ));
    let cache = root.join("cache");
    let mut config = test_config(&mount);
    config.sync_folders = folders.clone();
    let engine = Arc::new(
        SyncEngine::new(
            Arc::new(config),
            db.clone(),
            graph.clone(),
            auth,
            Some(cache.clone()),
        )
        .0,
    );
    let fs = vfs::OneDriveFS::new(
        db.clone(),
        graph,
        mount,
        cache,
        Config::default_excluded_patterns(),
        Duration::from_secs(900),
    )
    .await
    .unwrap()
    .with_sync_folders(folders);
    (db, engine, fs)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nested_folder_pin_survives_restart_offline_and_unpins_only_its_descendants() {
    if !fuse_available().await {
        skip("no /dev/fuse or fusermount3 available");
        return;
    }

    const LEFT: &[u8] = b"pinned left bytes";
    const DEEP: &[u8] = b"pinned nested bytes";
    let root = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    for (id, content) in [("left", LEFT), ("deep", DEEP)] {
        Mock::given(method("GET"))
            .and(path(format!("/me/drive/items/{id}/content")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(content))
            .expect(1)
            .mount(&server)
            .await;
    }

    let mount = root.path().join("mount");
    let cache = root.path().join("cache");
    std::fs::create_dir_all(&mount).unwrap();
    std::fs::create_dir_all(&cache).unwrap();
    let db_path = root.path().join("items.db");
    let db = Arc::new(Database::open(&db_path).unwrap());
    let auth = test_auth(root.path());
    let graph = Arc::new(GraphClient::with_base_url(auth.clone(), server.uri()));
    let config = Arc::new(test_config(&mount));
    let (engine, _) = SyncEngine::new(
        config.clone(),
        db.clone(),
        graph.clone(),
        auth.clone(),
        Some(cache.clone()),
    );
    let engine = Arc::new(engine);
    let items = serde_json::from_value(serde_json::json!([
        {"id":"folder","name":"folder[pin]","folder":{},"parentReference":{"id":"root","path":"/drive/root:"}},
        {"id":"nested","name":"nested","folder":{},"parentReference":{"id":"folder","path":"/drive/root:/folder[pin]"}},
        {"id":"left","name":"left.txt","size":LEFT.len(),"eTag":"left-etag","file":{},"parentReference":{"id":"folder","path":"/drive/root:/folder[pin]"}},
        {"id":"deep","name":"deep.txt","size":DEEP.len(),"eTag":"deep-etag","file":{},"parentReference":{"id":"nested","path":"/drive/root:/folder[pin]/nested"}},
        {"id":"sibling","name":"sibling.txt","size":8,"file":{},"parentReference":{"id":"root","path":"/drive/root:"}}
    ]))
    .unwrap();
    engine.handle_delta(items).await.unwrap();

    let folder = mount.join("folder[pin]");
    let mut pin_events = engine.subscribe();
    engine.clone().pin_item(&folder).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if matches!(
                pin_events.recv().await.unwrap(),
                sync_engine::SyncEvent::SyncCompleted
            ) {
                break;
            }
        }
    })
    .await
    .expect("folder pin completes every descendant download");
    for (id, expected) in [("left", LEFT), ("deep", DEEP)] {
        let item = db.get_item_by_id(id).await.unwrap().unwrap();
        assert!(item.pinned, "{id} should persist its pin");
        assert!(!item.is_placeholder, "{id} should be locally available");
        assert_eq!(std::fs::read(cache.join(id)).unwrap(), expected);
    }
    let before_offline = server.received_requests().await.unwrap().len();
    assert_eq!(before_offline, 2, "only the two pinned files are fetched");

    // Reopen SQLite and use an unreachable Graph endpoint. The mounted reads
    // must come entirely from the durable cache after the process restart.
    drop(engine);
    drop(db);
    let db = Arc::new(Database::open(&db_path).unwrap());
    let offline_server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&offline_server)
        .await;
    let offline_graph = Arc::new(GraphClient::with_base_url(
        auth.clone(),
        offline_server.uri(),
    ));
    let (offline_engine, _) = SyncEngine::new(
        config.clone(),
        db.clone(),
        offline_graph.clone(),
        auth.clone(),
        Some(cache.clone()),
    );
    assert_eq!(
        offline_engine.cache_usage().await,
        LEFT.len() as u64 + DEEP.len() as u64
    );
    let offline_fs = vfs::OneDriveFS::new(
        db.clone(),
        offline_graph,
        mount.clone(),
        cache.clone(),
        config.excluded_patterns.clone(),
        Duration::from_secs(900),
    )
    .await
    .unwrap();
    let handle = fuse3::raw::Session::new(fuse3::MountOptions::default())
        .mount_with_unprivileged(offline_fs, &mount)
        .await
        .expect("mount pinned cache while Graph is offline");
    let read_mount = mount.clone();
    let reads = tokio::task::spawn_blocking(move || {
        assert_eq!(
            std::fs::read(read_mount.join("folder[pin]/left.txt")).unwrap(),
            LEFT
        );
        assert_eq!(
            std::fs::read(read_mount.join("folder[pin]/nested/deep.txt")).unwrap(),
            DEEP
        );
    })
    .await;
    handle.unmount().await.unwrap();
    reads.unwrap();
    assert!(offline_server.received_requests().await.unwrap().is_empty());
    assert_eq!(
        server.received_requests().await.unwrap().len(),
        before_offline
    );

    // Reconnect and unpin the same nested tree. The unrelated sibling remains
    // a cloud-only placeholder and never receives a cache file.
    let (reconnected, _) =
        SyncEngine::new(config, db.clone(), graph.clone(), auth, Some(cache.clone()));
    reconnected.unpin_item(&folder).await.unwrap();
    for id in ["left", "deep"] {
        let item = db.get_item_by_id(id).await.unwrap().unwrap();
        assert!(!item.pinned, "{id} should be unpinned");
        assert!(item.is_placeholder, "{id} should return to cloud-only");
        assert!(
            !cache.join(id).exists(),
            "{id}'s cache file should be removed"
        );
    }
    let sibling = db.get_item_by_id("sibling").await.unwrap().unwrap();
    assert!(!sibling.pinned);
    assert!(sibling.is_placeholder);
    assert!(!cache.join("sibling").exists());
}

async fn write_existing(fs: &vfs::OneDriveFS, close: bool) {
    use fuse3::raw::{Filesystem, Request};
    let req = Request::default();
    let ino = fs
        .lookup(req, 1, "hello.txt".as_ref())
        .await
        .unwrap()
        .attr
        .ino;
    let fh = fs.open(req, ino, libc::O_RDWR as u32).await.unwrap().fh;
    fs.write(req, ino, fh, 0, WRITTEN_CONTENT, 0, 0)
        .await
        .unwrap();
    if close {
        fs.release(req, ino, fh, 0, 0, false).await.unwrap();
    }
}

#[tokio::test]
async fn shutdown_recovers_closed_edits_and_preserves_incomplete_writes() {
    if let Some(root) = std::env::var_os("FERRIC_EDIT_CHILD") {
        let root = Path::new(&root);
        let mode = std::env::var("FERRIC_EDIT_MODE").unwrap();
        let server = mock_graph().await;
        let (db, engine, fs) = edit_fixture(root, &server).await;
        engine.sync_once().await.unwrap();
        if mode == "replacement" {
            use fuse3::raw::{Filesystem, Request};
            save_draft(&fs, "draft").await;
            fs.rename(
                Request::default(),
                1,
                "draft".as_ref(),
                1,
                "hello.txt".as_ref(),
            )
            .await
            .unwrap();
        } else {
            write_existing(&fs, mode != "open").await;
        }
        assert_eq!(engine.pending_uploads().await, 1);
        assert!(db.due_uploads(8).await.unwrap().is_empty());
        engine
            .unpin_item(&root.join("mount/hello.txt"))
            .await
            .unwrap();
        assert_eq!(engine.free_up_space().await, 0);
        engine.cleanup_cache().await;
        let item = db
            .get_child_by_name("root", "hello.txt")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            std::fs::read(root.join("cache").join(item.id)).unwrap(),
            WRITTEN_CONTENT
        );
        let pending = fs.pending_uploads();
        if mode == "timeout" {
            Mock::given(method("PUT"))
                .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(120)))
                .with_priority(1)
                .mount(&server)
                .await;
            pending.flush_now().await;
            await_upload(&server, Duration::from_secs(5)).await;
            assert!(!pending.wait_idle(Duration::ZERO).await);
        }
        // No Rust destructors, graceful unmount, or runtime cleanup.
        std::process::exit(42);
    }
    for mode in ["open", "waiting", "timeout", "replacement"] {
        let root = tempfile::tempdir().unwrap();
        let status = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "shutdown_recovers_closed_edits_and_preserves_incomplete_writes",
                "--nocapture",
            ])
            .env("FERRIC_EDIT_CHILD", root.path())
            .env("FERRIC_EDIT_MODE", mode)
            .status()
            .await
            .unwrap();
        assert_eq!(status.code(), Some(42), "{mode}");
        let server = mock_graph().await;
        let (db, engine, _) = edit_fixture(root.path(), &server).await;
        engine.pause().await;
        engine.clone().start().await.unwrap();
        assert_eq!(engine.pending_uploads().await, 1);
        let _ = engine.drain_upload_queue().await;
        let _ = engine.drain_upload_queue().await;
        assert_eq!(engine.pending_uploads().await, 0);
        let requests = server.received_requests().await.unwrap();
        if mode == "open" {
            assert!(requests.is_empty());
            let failed = engine.failed_uploads(0).await.unwrap();
            assert_eq!(failed.len(), 1);
            let copy = root.path().join("export");
            engine
                .recover_upload(failed[0].0, copy.clone())
                .await
                .unwrap();
            assert_eq!(std::fs::read(copy).unwrap(), WRITTEN_CONTENT);
        } else {
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].body, WRITTEN_CONTENT);
            assert_eq!(requests[0].headers["if-match"], ETAG);
            assert_eq!(
                db.get_item_by_id("file1")
                    .await
                    .unwrap()
                    .unwrap()
                    .etag
                    .as_deref(),
                Some("etag-2")
            );
        }
    }
}

#[tokio::test]
async fn shutdown_flushes_renamed_edits_and_does_not_replay_unlinked_files() {
    use fuse3::raw::{Filesystem, Request};
    let root = tempfile::tempdir().unwrap();
    let server = mock_graph().await;
    let (db, engine, fs) = edit_fixture(root.path(), &server).await;
    engine.sync_once().await.unwrap();
    let req = Request::default();
    for name in ["draft", "discard"] {
        let opened = fs.create(req, 1, name.as_ref(), 0, 0).await.unwrap();
        fs.write(req, opened.attr.ino, opened.fh, 0, NEW_CONTENT, 0, 0)
            .await
            .unwrap();
        fs.release(req, opened.attr.ino, opened.fh, 0, 0, false)
            .await
            .unwrap();
    }
    fs.unlink(req, 1, "discard".as_ref()).await.unwrap();
    fs.rename(req, 1, "draft".as_ref(), 1, "final".as_ref())
        .await
        .unwrap();
    assert_eq!(engine.pending_uploads().await, 1);
    Mock::given(method("PUT"))
        .and(path("/me/drive/items/root:/final:/content"))
        .and(wiremock::matchers::header("if-none-match", "*"))
        .respond_with(
            ResponseTemplate::new(201)
                .set_body_json(serde_json::json!({"id":"real","name":"final","eTag":"v1"})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let pending = fs.pending_uploads();
    pending.flush_now().await;
    assert!(pending.wait_idle(Duration::from_secs(5)).await);
    assert_eq!(engine.pending_uploads().await, 0);
    assert_eq!(
        db.get_item_by_id("real").await.unwrap().unwrap().name,
        "final"
    );
    assert_eq!(
        std::fs::read(root.path().join("cache/real")).unwrap(),
        NEW_CONTENT
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_disconnected_ferricdrive_mount_is_recovered() {
    if !fuse_available().await {
        skip("no /dev/fuse or fusermount3 available");
        return;
    }
    if let Some(root) = std::env::var_os("FERRIC_MOUNT_CHILD") {
        let root = Path::new(&root);
        let mount = root.join("mount with spaces");
        let graph = test_graph("http://127.0.0.1", root);
        let fs = vfs::OneDriveFS::new(
            Arc::new(Database::open(&root.join("db")).unwrap()),
            graph,
            mount.clone(),
            root.join("cache"),
            vec![],
            Duration::ZERO,
        )
        .await
        .unwrap();
        let _handle = fuse3::raw::Session::new(vfs::mount_options())
            .mount_with_unprivileged(fs, &mount)
            .await
            .unwrap();
        let path = mount.clone();
        let error = tokio::task::spawn_blocking(move || vfs::recover_stale_mount(&path))
            .await
            .unwrap()
            .unwrap_err();
        assert!(error.to_string().contains("still active"), "{error:#}");
        // Exit without dropping the session to leave a real disconnected mount.
        std::process::exit(42);
    }
    let root = tempfile::tempdir().unwrap();
    let mount = root.path().join("mount with spaces");
    tokio::fs::create_dir(&mount).await.unwrap();
    let status = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "only_a_disconnected_ferricdrive_mount_is_recovered",
            "--nocapture",
        ])
        .env("FERRIC_MOUNT_CHILD", root.path())
        .status()
        .await
        .unwrap();
    let path = mount.clone();
    let (disconnected, result) = tokio::task::spawn_blocking(move || {
        let disconnected = std::fs::read_dir(&path)
            .and_then(|mut dir| dir.next().transpose())
            .err()
            .and_then(|e| e.raw_os_error());
        (disconnected, vfs::recover_stale_mount(&path))
    })
    .await
    .unwrap();
    if result.is_err() && disconnected == Some(libc::ENOTCONN) {
        // The fixture is ours, even when the code under test refused it.
        let _ = tokio::process::Command::new("fusermount3")
            .arg("-uz")
            .arg(&mount)
            .status()
            .await;
    }
    assert_eq!(status.code(), Some(42));
    assert_eq!(disconnected, Some(libc::ENOTCONN));
    result.unwrap();
    tokio::task::spawn_blocking(move || {
        assert_eq!(std::fs::read_dir(&mount).unwrap().count(), 0);
        std::fs::write(mount.join("local"), b"kept").unwrap();
        vfs::recover_stale_mount(&mount).unwrap();
        assert_eq!(std::fs::read(mount.join("local")).unwrap(), b"kept");
    })
    .await
    .unwrap();
}

async fn save_draft(fs: &vfs::OneDriveFS, name: &str) {
    use fuse3::raw::{Filesystem, Request};
    let req = Request::default();
    let file = fs.create(req, 1, name.as_ref(), 0, 0).await.unwrap();
    fs.write(req, file.attr.ino, file.fh, 0, WRITTEN_CONTENT, 0, 0)
        .await
        .unwrap();
    fs.release(req, file.attr.ino, file.fh, 0, 0, false)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_throttled_close_keeps_the_edit_queued_and_bytes_intact() {
    let root = tempfile::tempdir().unwrap();
    let server = mock_graph().await;
    let (db, engine, fs) = edit_fixture(root.path(), &server).await;
    engine.sync_once().await.unwrap();
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "3600"))
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;

    write_existing(&fs, true).await;
    let pending = fs.pending_uploads();
    pending.flush_now().await;
    assert!(pending.wait_idle(Duration::from_secs(5)).await);

    assert_eq!(engine.pending_uploads().await, 1);
    assert!(db.due_uploads(8).await.unwrap().is_empty());
    assert_eq!(
        std::fs::read(root.path().join("cache/file1")).unwrap(),
        WRITTEN_CONTENT
    );
}

#[tokio::test]
async fn replacement_preserves_a_queued_destination_and_both_sources() {
    use fuse3::raw::{Filesystem, Request};
    let root = tempfile::tempdir().unwrap();
    let server = mock_graph().await;
    let (db, engine, fs) = edit_fixture(root.path(), &server).await;
    engine.sync_once().await.unwrap();
    write_existing(&fs, true).await;
    save_draft(&fs, "draft").await;
    assert!(fs
        .rename(
            Request::default(),
            1,
            "draft".as_ref(),
            1,
            "hello.txt".as_ref()
        )
        .await
        .is_err());
    assert_eq!(engine.pending_uploads().await, 2);
    for name in ["draft", "hello.txt"] {
        let item = db.get_child_by_name("root", name).await.unwrap().unwrap();
        let edit = db.waiting_edit(&item.id).await.unwrap().unwrap();
        assert_eq!(std::fs::read(edit.source_path).unwrap(), WRITTEN_CONTENT);
    }
    assert!(server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .all(|req| req.method == "GET"));
}

#[tokio::test]
async fn replacement_uses_the_target_revision_and_recovers_conflicts() {
    use fuse3::raw::{Filesystem, Request};
    for (draft, conflict) in [("draft", false), ("draft.tmp", true)] {
        let root = tempfile::tempdir().unwrap();
        let server = mock_graph().await;
        let (db, engine, fs) = edit_fixture(root.path(), &server).await;
        engine.sync_once().await.unwrap();
        if conflict {
            Mock::given(method("PUT"))
                .respond_with(ResponseTemplate::new(412))
                .with_priority(1)
                .mount(&server)
                .await;
        }
        let req = Request::default();
        let ino = fs
            .lookup(req, 1, "hello.txt".as_ref())
            .await
            .unwrap()
            .attr
            .ino;
        let handle = fs.open(req, ino, 0).await.unwrap();
        fs.release(req, ino, handle.fh, 0, 0, false).await.unwrap();
        save_draft(&fs, draft).await;
        fs.rename(req, 1, draft.as_ref(), 1, "hello.txt".as_ref())
            .await
            .unwrap();
        let pending = fs.pending_uploads();
        pending.flush_now().await;
        assert!(pending.wait_idle(Duration::from_secs(5)).await);
        let requests = server.received_requests().await.unwrap();
        let writes: Vec<_> = requests.iter().filter(|req| req.method != "GET").collect();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].method, "PUT");
        assert_eq!(
            writes[0].url.path(),
            "/me/drive/items/root:/hello.txt:/content"
        );
        assert_eq!(writes[0].headers["if-match"], ETAG);
        assert_eq!(writes[0].body, WRITTEN_CONTENT);
        assert_eq!(engine.pending_uploads().await, 0);
        assert!(db.get_child_by_name("root", draft).await.unwrap().is_none());
        if conflict {
            let failed = engine.failed_uploads(0).await.unwrap();
            assert_eq!(failed.len(), 1);
            let export = root.path().join("export");
            engine
                .recover_upload(failed[0].0, export.clone())
                .await
                .unwrap();
            assert_eq!(std::fs::read(export).unwrap(), WRITTEN_CONTENT);
        } else {
            assert_eq!(
                std::fs::read(root.path().join("cache/file1")).unwrap(),
                WRITTEN_CONTENT
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn selective_mount_rejects_out_of_scope_mutations_before_graph() {
    if !fuse_available().await {
        skip("no /dev/fuse or fusermount3 available");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let server = mock_graph().await;
    let (db, engine, fs) = selected_fixture(root.path(), &server, vec!["Café".into()]).await;
    let items = serde_json::from_value(serde_json::json!([
        {"id":"keep","name":"Café","folder":{},"parentReference":{"id":"root","path":"/drive/root:"}},
        {"id":"visible","name":"doc","file":{},"parentReference":{"id":"keep","path":"/drive/root:/Café"}},
        {"id":"drop","name":"Café-old","folder":{},"parentReference":{"id":"root","path":"/drive/root:"}},
        {"id":"hidden","name":"doc","file":{},"parentReference":{"id":"drop","path":"/drive/root:/Café-old"}}
    ])).unwrap();
    engine.handle_delta(items).await.unwrap();
    for id in ["drop", "hidden"] {
        assert!(db.get_item_by_id(id).await.unwrap().is_none());
    }
    engine.prune_unselected().await;
    let mount = root.path().join("mount");
    let handle = fuse3::raw::Session::new(fuse3::MountOptions::default())
        .mount_with_unprivileged(fs, &mount)
        .await
        .unwrap();
    let result = tokio::task::spawn_blocking(move || {
        let doc = mount.join("Café/doc");
        assert!(doc.is_file());
        assert!(!mount.join("Café-old").exists());
        assert_eq!(std::fs::read_dir(&mount).unwrap().count(), 1);
        for error in [
            std::fs::create_dir(mount.join("Café-old")).unwrap_err(),
            std::fs::write(mount.join("other"), NEW_CONTENT).unwrap_err(),
            std::fs::rename(&doc, mount.join("outside")).unwrap_err(),
            std::os::unix::fs::symlink("Café", mount.join("link")).unwrap_err(),
        ] {
            assert_eq!(error.raw_os_error(), Some(libc::EACCES));
        }
        assert!(doc.is_file());
        let draft = mount.join("Café/draft");
        std::fs::write(&draft, NEW_CONTENT).unwrap();
        assert_eq!(std::fs::read(&draft).unwrap(), NEW_CONTENT);
        std::fs::remove_file(&draft).unwrap();
    })
    .await;
    handle.unmount().await.unwrap();
    result.unwrap();
    let moved = serde_json::from_value(serde_json::json!([
        {"id":"visible","name":"doc","file":{},"parentReference":{"id":"drop","path":"/drive/root:/Café-old"}}
    ])).unwrap();
    engine.handle_delta(moved).await.unwrap();
    assert!(db.get_item_by_id("visible").await.unwrap().is_none());
    assert_eq!(engine.pending_uploads().await, 0);
    assert!(server.received_requests().await.unwrap().is_empty());
}
