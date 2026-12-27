//! Full local sync: detecting edits, creations, renames and deletions made
//! while the daemon was stopped, while protecting unmounted disks and files
//! kept after a remote deletion.

use super::{
    local_content_tests::{deleted, folder, full_sync_engine, serve, set_mtime, Remote},
    local_scan::ScanOutcome,
    local_tests::{accept_changes, mutations, synced_doc},
    SyncEngine,
};
use crate::{
    state::SyncState,
    watcher::{LocalChanges, SYNC_DIR_MARKER},
};
use serde_json::json;
use std::{
    fs,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use wiremock::{
    matchers::{header, method, path},
    Mock, MockServer, Request, ResponseTemplate,
};

async fn scan_and_drain(sync: &SyncEngine) -> ScanOutcome {
    let mut changes = LocalChanges::default();
    let now = Instant::now();
    let outcome = sync.scan_local_changes(&mut changes, now).await.unwrap();
    if outcome == ScanOutcome::Done {
        for _ in 0..8 {
            if changes.waiting().is_empty() {
                break;
            }
            sync.send_local_changes(&mut changes, now).await;
        }
        assert!(
            changes.waiting().is_empty(),
            "unexpected leftover changes: {:?}",
            changes.waiting()
        );
    }
    outcome
}

/// Stamp the marker file and DB row so tests start from a previously verified
/// full-sync profile.
async fn establish_marker(sync: &SyncEngine) {
    let mut changes = LocalChanges::default();
    let outcome = sync
        .scan_local_changes(&mut changes, Instant::now())
        .await
        .unwrap();
    assert_eq!(outcome, ScanOutcome::Done);
    assert!(sync.config.sync_dir.join(SYNC_DIR_MARKER).is_file());
    assert!(sync.db.local_sync_root().await.unwrap().is_some());
}

async fn accept_moves(server: &MockServer) {
    Mock::given(method("PATCH"))
        .respond_with(|request: &Request| {
            let body: serde_json::Value = request.body_json().unwrap();
            let id = request.url.path().rsplit('/').next().unwrap();
            let parent = body["parentReference"]["id"].as_str().unwrap_or("root");
            let name = body["name"].as_str().unwrap_or("moved");
            ResponseTemplate::new(200).set_body_json(json!({
                "id": id,
                "name": name,
                "eTag": "moved-etag",
                "parentReference": {"id": parent},
            }))
        })
        .mount(server)
        .await;
}

async fn sync_folder_with_file(
    sync: &SyncEngine,
    server: &MockServer,
    folder_id: &str,
    folder_name: &str,
    file_id: &str,
    file_name: &str,
    body: &[u8],
) -> (PathBuf, PathBuf) {
    serve(server, file_id, body).await;
    sync.sync_item(&folder(folder_id, folder_name, ""))
        .await
        .unwrap();
    let mut file = Remote::file(file_id, file_name, "e1", body);
    file.parent = folder_name;
    sync.sync_item(&file.item()).await.unwrap();
    let dir = sync.config.sync_dir.join(folder_name);
    let file_path = dir.join(file_name);
    (dir, file_path)
}

#[tokio::test]
async fn offline_creates_and_deletes_sync_after_restart() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let doc = synced_doc(&sync, &server).await;
    let (dir, child) =
        sync_folder_with_file(&sync, &server, "dir", "Dir", "a", "a.txt", b"a").await;
    establish_marker(&sync).await;
    drop(sync);

    let root = temp.path().join("mount");
    fs::write(root.join("new.txt"), b"new").unwrap();
    fs::create_dir(root.join("Empty")).unwrap();
    fs::create_dir_all(root.join("Tree/Sub")).unwrap();
    fs::write(root.join("Tree/Sub/deep.txt"), b"deep").unwrap();
    fs::remove_file(&doc).unwrap();
    fs::remove_dir_all(&dir).unwrap();
    assert!(!child.exists());

    let restarted = full_sync_engine(temp.path(), &server.uri());
    server.reset().await;
    accept_changes(&server).await;
    Mock::given(method("GET"))
        .and(path("/me/drive/items/dir/children"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"value": []})))
        .mount(&server)
        .await;

    assert_eq!(scan_and_drain(&restarted).await, ScanOutcome::Done);

    let mut sent = mutations(&server).await;
    sent.sort();
    assert_eq!(
        sent,
        [
            "DELETE /me/drive/items/a",
            "DELETE /me/drive/items/dir",
            "DELETE /me/drive/items/doc",
            "POST /me/drive/items/Tree/children",
            "POST /me/drive/items/root/children",
            "POST /me/drive/items/root/children",
            "PUT /me/drive/items/Sub:/deep.txt:/content",
            "PUT /me/drive/items/root:/new.txt:/content",
        ]
    );
    let requests = server.received_requests().await.unwrap();
    for id in ["doc", "a"] {
        let req = requests
            .iter()
            .find(|r| {
                r.method.as_str() == "DELETE" && r.url.path() == format!("/me/drive/items/{id}")
            })
            .unwrap();
        assert_eq!(req.headers.get("if-match").unwrap(), "e1");
    }
}

#[tokio::test]
async fn offline_delete_preserves_newer_remote_revision_and_unseen_folder_content() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let doc = synced_doc(&sync, &server).await;
    let (dir, _child) =
        sync_folder_with_file(&sync, &server, "dir", "Dir", "a", "a.txt", b"a").await;
    establish_marker(&sync).await;
    drop(sync);

    fs::remove_file(&doc).unwrap();
    fs::remove_dir_all(&dir).unwrap();

    let restarted = full_sync_engine(temp.path(), &server.uri());
    server.reset().await;
    Mock::given(method("DELETE"))
        .and(path("/me/drive/items/doc"))
        .and(header("If-Match", "e1"))
        .respond_with(ResponseTemplate::new(412))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/me/drive/items/a"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/me/drive/items/dir/children"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [{"id": "theirs", "name": "new.txt", "file": {}}]
        })))
        .mount(&server)
        .await;

    let mut changes = LocalChanges::default();
    let now = Instant::now();
    assert_eq!(
        restarted
            .scan_local_changes(&mut changes, now)
            .await
            .unwrap(),
        ScanOutcome::Done
    );
    restarted.send_local_changes(&mut changes, now).await;

    assert!(
        dir.is_dir(),
        "folder with unseen remote content is restored"
    );
    let row = restarted.db.get_item_by_id("doc").await.unwrap().unwrap();
    assert!(matches!(row.sync_state, SyncState::Error(_)));
    assert!(restarted.db.get_item_by_id("dir").await.unwrap().is_some());

    serve(&server, "doc", b"theirs").await;
    restarted
        .sync_item(&Remote::file("doc", "doc.txt", "e2", b"theirs").item())
        .await
        .unwrap();
    assert_eq!(fs::read(&doc).unwrap(), b"theirs");
}

#[tokio::test]
async fn offline_file_rename_and_move_into_new_folder_send_as_moves() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let doc = synced_doc(&sync, &server).await;
    serve(&server, "other", b"other").await;
    sync.sync_item(&Remote::file("other", "other.txt", "o1", b"other").item())
        .await
        .unwrap();
    let other = sync.config.sync_dir.join("other.txt");
    establish_marker(&sync).await;
    drop(sync);

    let renamed = doc.with_file_name("renamed.txt");
    let new_dir = doc.with_file_name("New");
    fs::create_dir(&new_dir).unwrap();
    let moved = new_dir.join("moved.txt");
    fs::rename(&doc, &renamed).unwrap();
    fs::rename(&other, &moved).unwrap();

    let restarted = full_sync_engine(temp.path(), &server.uri());
    server.reset().await;
    accept_changes(&server).await;
    accept_moves(&server).await;

    assert_eq!(scan_and_drain(&restarted).await, ScanOutcome::Done);

    let mut sent = mutations(&server).await;
    sent.sort();
    assert_eq!(
        sent,
        [
            "PATCH /me/drive/items/doc",
            "PATCH /me/drive/items/other",
            "POST /me/drive/items/root/children",
        ]
    );
    assert_eq!(
        restarted
            .db
            .get_item_by_id("doc")
            .await
            .unwrap()
            .unwrap()
            .local_path,
        renamed
    );
    assert_eq!(
        restarted
            .db
            .get_item_by_id("other")
            .await
            .unwrap()
            .unwrap()
            .local_path,
        moved
    );
}

#[tokio::test]
async fn kept_file_and_folder_after_remote_delete_survive_restart_without_reuploading() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let (dir, child) =
        sync_folder_with_file(&sync, &server, "dir", "Dir", "a", "a.txt", b"original").await;
    establish_marker(&sync).await;

    // Modify the local file before OneDrive deletes its folder.
    fs::write(&child, b"local unsent edit").unwrap();
    sync.handle_delta(vec![deleted("dir")]).await.unwrap();
    assert!(child.is_file());
    assert!(dir.is_dir());
    assert!(sync.db.get_item_by_id("dir").await.unwrap().is_none());
    assert!(sync.db.get_item_by_id("a").await.unwrap().is_none());
    drop(sync);

    let restarted = full_sync_engine(temp.path(), &server.uri());
    server.reset().await;
    accept_changes(&server).await;
    assert_eq!(scan_and_drain(&restarted).await, ScanOutcome::Done);
    assert!(mutations(&server).await.is_empty());
    assert_eq!(fs::read(&child).unwrap(), b"local unsent edit");
}

#[tokio::test]
async fn kept_file_touched_stays_local_but_edited_uploads_and_vanished_is_pruned() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let doc = synced_doc(&sync, &server).await;
    serve(&server, "gone", b"gone").await;
    sync.sync_item(&Remote::file("gone", "gone.txt", "g1", b"gone").item())
        .await
        .unwrap();
    let gone = sync.config.sync_dir.join("gone.txt");
    establish_marker(&sync).await;

    fs::write(&doc, b"mine").unwrap();
    fs::write(&gone, b"also mine").unwrap();
    sync.handle_delta(vec![deleted("doc"), deleted("gone")])
        .await
        .unwrap();
    assert_eq!(sync.db.all_kept_local().await.unwrap().len(), 2);

    // Touching without changing bytes updates the recorded fingerprint only.
    set_mtime(&doc, 1_500_000_000).await;
    // Deleting the other kept file locally prunes its marker on scan.
    fs::remove_file(&gone).unwrap();

    server.reset().await;
    accept_changes(&server).await;
    assert_eq!(scan_and_drain(&sync).await, ScanOutcome::Done);
    assert!(mutations(&server).await.is_empty());
    let kept = sync.db.all_kept_local().await.unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].path, doc);
    assert_eq!(kept[0].mtime_ns, Some(1_500_000_000_000_000_000));

    // Editing the kept file uploads it, and the insert trigger clears kept_local.
    fs::write(&doc, b"mine updated").unwrap();
    assert_eq!(scan_and_drain(&sync).await, ScanOutcome::Done);
    assert_eq!(
        mutations(&server).await,
        ["PUT /me/drive/items/root:/doc.txt:/content"]
    );
    assert!(sync.db.all_kept_local().await.unwrap().is_empty());
}

#[tokio::test]
async fn kept_old_copy_from_remote_move_survives_restart() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let old = synced_doc(&sync, &server).await;
    let new = sync.config.sync_dir.join("renamed.txt");
    fs::write(&old, b"edited old").unwrap();
    fs::write(&new, b"new content").unwrap();
    establish_marker(&sync).await;

    serve(&server, "doc", b"new content").await;
    sync.sync_item(&Remote::file("doc", "renamed.txt", "e2", b"new content").item())
        .await
        .unwrap();
    assert!(old.is_file());
    assert!(sync
        .db
        .all_kept_local()
        .await
        .unwrap()
        .iter()
        .any(|k| k.path == old));

    server.reset().await;
    accept_changes(&server).await;
    assert_eq!(scan_and_drain(&sync).await, ScanOutcome::Done);
    assert!(mutations(&server).await.is_empty());
    assert_eq!(fs::read(&old).unwrap(), b"edited old");
}

#[tokio::test]
async fn missing_or_mismatched_marker_blocks_offline_and_live_deletes_and_recovers() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let doc = synced_doc(&sync, &server).await;
    establish_marker(&sync).await;
    let marker = sync.config.sync_dir.join(SYNC_DIR_MARKER);
    let saved_token = fs::read_to_string(&marker).unwrap();
    fs::remove_file(&doc).unwrap();
    server.reset().await;
    accept_changes(&server).await;

    // Missing marker: both scan and live delete refuse.
    fs::remove_file(&marker).unwrap();
    assert_eq!(scan_and_drain(&sync).await, ScanOutcome::RootUnavailable);
    let mut changes = LocalChanges::default();
    changes.queue_deleted(doc.clone(), Instant::now());
    sync.send_local_changes(&mut changes, Instant::now()).await;
    assert!(mutations(&server).await.is_empty());
    assert!(sync.db.get_item_by_id("doc").await.unwrap().is_some());

    // Wrong token: still refused.
    fs::write(&marker, "wrong-token\n").unwrap();
    assert_eq!(scan_and_drain(&sync).await, ScanOutcome::RootUnavailable);
    assert!(mutations(&server).await.is_empty());

    // Changed sync_dir in config: still refused even with matching marker.
    let mut moved_cfg = full_sync_engine(temp.path(), &server.uri());
    let alt = temp.path().join("alt");
    fs::create_dir(&alt).unwrap();
    fs::write(alt.join(SYNC_DIR_MARKER), &saved_token).unwrap();
    Arc::make_mut(&mut moved_cfg.config).sync_dir = alt;
    assert_eq!(
        scan_and_drain(&moved_cfg).await,
        ScanOutcome::RootUnavailable
    );

    // Restoring the original marker lets the scan proceed and send the delete.
    fs::write(&marker, saved_token).unwrap();
    assert_eq!(scan_and_drain(&sync).await, ScanOutcome::Done);
    assert_eq!(mutations(&server).await, ["DELETE /me/drive/items/doc"]);
}

#[tokio::test]
async fn upgrade_without_marker_establishes_marker_only_when_tracked_files_exist() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let doc = synced_doc(&sync, &server).await;
    serve(&server, "gone", b"gone").await;
    sync.sync_item(&Remote::file("gone", "gone.txt", "g1", b"gone").item())
        .await
        .unwrap();
    let gone = sync.config.sync_dir.join("gone.txt");
    let marker = sync.config.sync_dir.join(SYNC_DIR_MARKER);
    server.reset().await;
    accept_changes(&server).await;

    // If every tracked file is missing on an upgrade boot (disk unmounted),
    // refuse to stamp the marker and do not delete anything.
    fs::remove_file(&doc).unwrap();
    fs::remove_file(&gone).unwrap();
    assert_eq!(scan_and_drain(&sync).await, ScanOutcome::RootUnavailable);
    assert!(!marker.exists());
    assert!(sync.db.local_sync_root().await.unwrap().is_none());
    assert!(mutations(&server).await.is_empty());

    // Once real files are present, upgrade boot stamps the marker and skips
    // offline deletes for that single transition boot.
    fs::write(&doc, b"old").unwrap();
    assert_eq!(scan_and_drain(&sync).await, ScanOutcome::Done);
    assert!(marker.is_file());
    assert!(sync.db.local_sync_root().await.unwrap().is_some());
    assert!(mutations(&server).await.is_empty());
    assert!(sync.db.get_item_by_id("gone").await.unwrap().is_some());

    // The next restart has a verified marker and deletes the missing file.
    assert_eq!(scan_and_drain(&sync).await, ScanOutcome::Done);
    assert_eq!(mutations(&server).await, ["DELETE /me/drive/items/gone"]);
}

#[tokio::test]
async fn startup_scan_skips_excluded_unselected_transient_and_symlink_paths() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let mut sync = full_sync_engine(temp.path(), &server.uri());
    let cfg = Arc::make_mut(&mut sync.config);
    cfg.sync_folders = vec!["Work".into()];
    cfg.excluded_patterns = vec!["build".into()];
    let root = cfg.sync_dir.clone();
    fs::create_dir_all(root.join("Work/build")).unwrap();
    fs::write(root.join("Work/build/out.bin"), b"ignored").unwrap();
    fs::write(root.join("Work/keep.part"), b"partial").unwrap();
    fs::create_dir_all(root.join("Personal")).unwrap();
    fs::write(root.join("Personal/private.txt"), b"unselected").unwrap();
    fs::write(root.join("Work/real.txt"), b"send me").unwrap();

    let outside = temp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("secret.txt"), b"secret").unwrap();
    std::os::unix::fs::symlink(&outside, root.join("Work/dirlink")).unwrap();
    std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("Work/filelink")).unwrap();

    server.reset().await;
    accept_changes(&server).await;
    assert_eq!(scan_and_drain(&sync).await, ScanOutcome::Done);

    let sent = mutations(&server).await;
    assert_eq!(
        sent,
        [
            "POST /me/drive/items/root/children",
            "PUT /me/drive/items/Work:/real.txt:/content",
        ]
    );
    assert!(root.join(SYNC_DIR_MARKER).is_file());
    // Give tokio time to flush nothing unexpected.
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(mutations(&server).await, sent);
}
