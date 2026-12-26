//! Full local sync must never replace or delete bytes OneDrive has not seen.
//! Each test starts from a real first sync so the tracked row (and, once it
//! exists, the local fingerprint) is whatever the engine itself recorded.
use super::{
    local_content::{set_aside, staging_path},
    test_support::engine,
    SyncEngine,
};
use crate::{
    db::PendingUpload,
    quickxor::QuickXorHash,
    state::{SyncEvent, SyncState},
    watcher::LocalChanges,
};
use chrono::Utc;
use graph_client::DriveItem;
use serde_json::json;
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};
use tokio::sync::broadcast;
use wiremock::{
    matchers::{method, path},
    Mock, MockServer, ResponseTemplate,
};

const OLD: &str = "2020-01-01T00:00:00Z";
const NEWER: &str = "2099-01-01T00:00:00Z";

pub(super) fn full_sync_engine(dir: &Path, uri: &str) -> SyncEngine {
    let mut engine = engine(dir, uri);
    Arc::make_mut(&mut engine.config).on_demand = false;
    engine
}

pub(super) struct Remote<'a> {
    pub(super) id: &'a str,
    pub(super) name: &'a str,
    pub(super) parent: &'a str,
    pub(super) etag: &'a str,
    pub(super) ctag: Option<&'a str>,
    pub(super) content: Option<&'a [u8]>,
    pub(super) modified: &'a str,
}

impl<'a> Remote<'a> {
    pub(super) fn file(id: &'a str, name: &'a str, etag: &'a str, content: &'a [u8]) -> Self {
        Remote {
            id,
            name,
            parent: "",
            etag,
            ctag: None,
            content: Some(content),
            modified: OLD,
        }
    }

    pub(super) fn item(&self) -> DriveItem {
        let parent_path = if self.parent.is_empty() {
            "/drive/root:".to_string()
        } else {
            format!("/drive/root:/{}", self.parent)
        };
        let file = match self.content {
            Some(bytes) => json!({"hashes": {"quickXorHash": QuickXorHash::hash(bytes)}}),
            None => json!({}),
        };
        serde_json::from_value(json!({
            "id": self.id, "name": self.name, "eTag": self.etag, "cTag": self.ctag,
            "size": self.content.map_or(0, |c| c.len()),
            "lastModifiedDateTime": self.modified,
            "file": file,
            "parentReference": {"id": "root", "path": parent_path},
        }))
        .unwrap()
    }
}

pub(super) fn folder(id: &str, name: &str, parent: &str) -> DriveItem {
    let parent_path = if parent.is_empty() {
        "/drive/root:".to_string()
    } else {
        format!("/drive/root:/{parent}")
    };
    serde_json::from_value(json!({
        "id": id, "name": name, "eTag": "f1", "folder": {"childCount": 0},
        "parentReference": {"id": "root", "path": parent_path},
    }))
    .unwrap()
}

pub(super) fn deleted(id: &str) -> DriveItem {
    serde_json::from_value(json!({"id": id, "deleted": {}})).unwrap()
}

/// Replace whatever the mock drive served before, so a test can move a file
/// from one remote version to the next.
pub(super) async fn serve(server: &MockServer, id: &str, body: &[u8]) {
    server.reset().await;
    Mock::given(method("GET"))
        .and(path(format!("/me/drive/items/{id}/content")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(body.to_vec()))
        .mount(server)
        .await;
}

pub(super) async fn content_requests(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path().ends_with("/content"))
        .count()
}

pub(super) async fn names(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut entries = tokio::fs::read_dir(dir).await.unwrap();
    while let Some(entry) = entries.next_entry().await.unwrap() {
        found.push(entry.file_name().to_string_lossy().into_owned());
    }
    found.sort();
    found
}

pub(super) async fn conflict_copies(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut copies = Vec::new();
    for name in names(dir).await {
        if name.contains("_conflict_") {
            let bytes = tokio::fs::read(dir.join(&name)).await.unwrap();
            copies.push((name, bytes));
        }
    }
    copies
}

pub(super) async fn set_mtime(path: &Path, secs_since_epoch: u64) {
    let file = tokio::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .await
        .unwrap();
    let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs_since_epoch);
    file.set_modified(time).await.unwrap();
}

/// First sync of `doc.txt`, leaving the engine as it is after a normal download.
async fn synced_doc(sync: &SyncEngine, server: &MockServer, content: &[u8]) -> PathBuf {
    serve(server, "doc", content).await;
    sync.sync_item(&Remote::file("doc", "doc.txt", "e1", content).item())
        .await
        .unwrap();
    let path = sync.config.sync_dir.join("doc.txt");
    assert_eq!(tokio::fs::read(&path).await.unwrap(), content);
    path
}

#[tokio::test]
async fn older_local_mtime_with_unsent_edit_survives_a_remote_change() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let doc = synced_doc(&sync, &server, b"v1").await;

    // An edit whose timestamp is older than the remote change: the old mtime
    // comparison read this as "remote is newer" and overwrote the edit.
    tokio::fs::write(&doc, b"mine").await.unwrap();
    set_mtime(&doc, 1_500_000_000).await;

    serve(&server, "doc", b"v2").await;
    let mut v2 = Remote::file("doc", "doc.txt", "e2", b"v2");
    v2.modified = NEWER;
    sync.sync_item(&v2.item()).await.unwrap();

    assert_eq!(tokio::fs::read(&doc).await.unwrap(), b"v2");
    let copies = conflict_copies(&sync.config.sync_dir).await;
    assert_eq!(copies.len(), 1, "the edit must be set aside: {copies:?}");
    assert_eq!(copies[0].1, b"mine");
}

#[tokio::test]
async fn untracked_local_file_at_a_new_remote_path_survives() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let doc = sync.config.sync_dir.join("doc.txt");
    tokio::fs::write(&doc, b"mine").await.unwrap();

    serve(&server, "doc", b"theirs").await;
    sync.sync_item(&Remote::file("doc", "doc.txt", "e1", b"theirs").item())
        .await
        .unwrap();

    assert_eq!(tokio::fs::read(&doc).await.unwrap(), b"theirs");
    let copies = conflict_copies(&sync.config.sync_dir).await;
    assert_eq!(copies.len(), 1, "{copies:?}");
    assert_eq!(copies[0].1, b"mine");
}

#[tokio::test]
async fn identical_untracked_file_is_adopted_without_a_download() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let doc = sync.config.sync_dir.join("doc.txt");
    tokio::fs::write(&doc, b"same").await.unwrap();

    serve(&server, "doc", b"same").await;
    sync.sync_item(&Remote::file("doc", "doc.txt", "e1", b"same").item())
        .await
        .unwrap();

    assert_eq!(content_requests(&server).await, 0);
    assert_eq!(tokio::fs::read(&doc).await.unwrap(), b"same");
    assert!(conflict_copies(&sync.config.sync_dir).await.is_empty());
    let row = sync.db.get_item_by_id("doc").await.unwrap().unwrap();
    assert!(!row.is_placeholder);
    assert_eq!(row.etag.as_deref(), Some("e1"));
}

#[tokio::test]
async fn metadata_only_remote_change_keeps_the_local_edit_in_place() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let mut first = Remote::file("doc", "doc.txt", "e1", b"v1");
    first.ctag = Some("c1");
    serve(&server, "doc", b"v1").await;
    sync.sync_item(&first.item()).await.unwrap();
    let doc = sync.config.sync_dir.join("doc.txt");
    tokio::fs::write(&doc, b"mine").await.unwrap();

    // A rename, share or metadata touch: new ETag, same content.
    let mut touched = Remote::file("doc", "doc.txt", "e2", b"v1");
    touched.ctag = Some("c1");
    sync.sync_item(&touched.item()).await.unwrap();

    assert_eq!(tokio::fs::read(&doc).await.unwrap(), b"mine");
    assert!(conflict_copies(&sync.config.sync_dir).await.is_empty());
    assert_eq!(
        content_requests(&server).await,
        1,
        "only the first download"
    );
    let row = sync.db.get_item_by_id("doc").await.unwrap().unwrap();
    assert_eq!(row.etag.as_deref(), Some("e2"));

    // The edit is still unsent, so a later content change must set it aside.
    serve(&server, "doc", b"v3").await;
    sync.sync_item(&Remote::file("doc", "doc.txt", "e3", b"v3").item())
        .await
        .unwrap();
    assert_eq!(tokio::fs::read(&doc).await.unwrap(), b"v3");
    let copies = conflict_copies(&sync.config.sync_dir).await;
    assert_eq!(copies.len(), 1, "{copies:?}");
    assert_eq!(copies[0].1, b"mine");
}

#[tokio::test]
async fn unmodified_file_is_replaced_without_a_conflict_copy() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let doc = synced_doc(&sync, &server, b"v1").await;

    // The local file is newer than the remote timestamp but is the bytes we
    // downloaded, so replacing it loses nothing.
    serve(&server, "doc", b"v2").await;
    sync.sync_item(&Remote::file("doc", "doc.txt", "e2", b"v2").item())
        .await
        .unwrap();

    assert_eq!(tokio::fs::read(&doc).await.unwrap(), b"v2");
    assert!(conflict_copies(&sync.config.sync_dir).await.is_empty());
    assert_eq!(names(&sync.config.sync_dir).await, ["doc.txt"]);
}

#[tokio::test]
async fn item_without_a_hash_is_preserved_then_clean_on_the_next_change() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let doc = sync.config.sync_dir.join("doc.txt");
    tokio::fs::write(&doc, b"mine").await.unwrap();
    let remote = |etag, ctag, bytes: &'static [u8]| {
        let mut item = Remote::file("doc", "doc.txt", etag, bytes);
        item.content = None;
        item.ctag = Some(ctag);
        item.item()
    };

    // Nothing proves the local bytes are on OneDrive, so they are kept.
    serve(&server, "doc", b"v1").await;
    sync.sync_item(&remote("e1", "c1", b"v1")).await.unwrap();
    assert_eq!(tokio::fs::read(&doc).await.unwrap(), b"v1");
    assert_eq!(conflict_copies(&sync.config.sync_dir).await.len(), 1);

    // We downloaded v1 ourselves, so the next change replaces it quietly.
    serve(&server, "doc", b"v2").await;
    sync.sync_item(&remote("e2", "c2", b"v2")).await.unwrap();
    assert_eq!(tokio::fs::read(&doc).await.unwrap(), b"v2");
    assert_eq!(conflict_copies(&sync.config.sync_dir).await.len(), 1);

    // An edit on top of that is unsent again.
    tokio::fs::write(&doc, b"mine2").await.unwrap();
    serve(&server, "doc", b"v3").await;
    sync.sync_item(&remote("e3", "c3", b"v3")).await.unwrap();
    assert_eq!(tokio::fs::read(&doc).await.unwrap(), b"v3");
    let copies = conflict_copies(&sync.config.sync_dir).await;
    assert_eq!(copies.len(), 2, "{copies:?}");
    assert!(copies.iter().any(|(_, bytes)| bytes == b"mine"));
    assert!(copies.iter().any(|(_, bytes)| bytes == b"mine2"));
}

#[tokio::test]
async fn hash_mismatch_leaves_the_old_local_file_intact() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let doc = synced_doc(&sync, &server, b"v1").await;

    serve(&server, "doc", b"corrupted in transit").await;
    let claimed = Remote::file("doc", "doc.txt", "e2", b"v2").item();
    assert!(sync.sync_item(&claimed).await.is_err());

    assert_eq!(tokio::fs::read(&doc).await.unwrap(), b"v1");
    assert_eq!(
        names(&sync.config.sync_dir).await,
        ["doc.txt"],
        "no staging file or conflict copy may be left behind"
    );
    let row = sync.db.get_item_by_id("doc").await.unwrap().unwrap();
    assert_eq!(row.etag.as_deref(), Some("e1"));
}

#[tokio::test]
async fn failed_download_leaves_the_local_file_where_it_was() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let doc = synced_doc(&sync, &server, b"v1").await;
    tokio::fs::write(&doc, b"mine").await.unwrap();

    server.reset().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&server)
        .await;
    let result = sync
        .sync_item(&Remote::file("doc", "doc.txt", "e2", b"v2").item())
        .await;
    assert!(result.is_err());
    assert_eq!(tokio::fs::read(&doc).await.unwrap(), b"mine");
    assert!(conflict_copies(&sync.config.sync_dir).await.is_empty());
}

#[tokio::test]
async fn two_conflicts_in_one_second_keep_both_copies() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let doc = sync.config.sync_dir.join("doc.txt");
    tokio::fs::write(&doc, b"first edit").await.unwrap();
    serve(&server, "doc", b"v1").await;
    sync.sync_item(&Remote::file("doc", "doc.txt", "e1", b"v1").item())
        .await
        .unwrap();

    tokio::fs::write(&doc, b"second edit").await.unwrap();
    serve(&server, "doc", b"v2").await;
    sync.sync_item(&Remote::file("doc", "doc.txt", "e2", b"v2").item())
        .await
        .unwrap();

    let copies = conflict_copies(&sync.config.sync_dir).await;
    assert_eq!(copies.len(), 2, "{copies:?}");
    assert!(copies.iter().any(|(_, bytes)| bytes == b"first edit"));
    assert!(copies.iter().any(|(_, bytes)| bytes == b"second edit"));
}

async fn synced_pair(sync: &SyncEngine, server: &MockServer) -> (PathBuf, PathBuf) {
    server.reset().await;
    for (id, body) in [("a", b"aaa"), ("b", b"bbb")] {
        Mock::given(method("GET"))
            .and(path(format!("/me/drive/items/{id}/content")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body.to_vec()))
            .mount(server)
            .await;
    }
    let a = Remote::file("a", "a.txt", "e1", b"aaa").item();
    let b = Remote::file("b", "b.txt", "e1", b"bbb").item();
    sync.handle_delta(vec![a, b]).await.unwrap();
    (
        sync.config.sync_dir.join("a.txt"),
        sync.config.sync_dir.join("b.txt"),
    )
}

pub(super) fn local_only_paths(events: &mut broadcast::Receiver<SyncEvent>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let SyncEvent::ItemStateChanged {
            path,
            state: SyncState::LocalOnly,
        } = event
        {
            paths.push(path);
        }
    }
    paths
}

#[tokio::test]
async fn remote_delete_keeps_a_modified_file_and_removes_an_unmodified_one() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let (a, b) = synced_pair(&sync, &server).await;
    tokio::fs::write(&b, b"my edit").await.unwrap();
    let mut events = sync.subscribe();

    sync.handle_delta(vec![deleted("a"), deleted("b")])
        .await
        .unwrap();

    assert!(!tokio::fs::try_exists(&a).await.unwrap());
    assert_eq!(tokio::fs::read(&b).await.unwrap(), b"my edit");
    assert!(sync.db.get_item_by_id("a").await.unwrap().is_none());
    assert!(sync.db.get_item_by_id("b").await.unwrap().is_none());
    assert_eq!(local_only_paths(&mut events), [b]);
}

#[tokio::test]
async fn reconcile_deleted_items_follows_the_same_rule() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let (a, b) = synced_pair(&sync, &server).await;
    tokio::fs::write(&b, b"my edit").await.unwrap();
    let mut events = sync.subscribe();

    sync.reconcile_deleted_items(&HashSet::new()).await.unwrap();

    assert!(!tokio::fs::try_exists(&a).await.unwrap());
    assert_eq!(tokio::fs::read(&b).await.unwrap(), b"my edit");
    assert!(sync.db.get_item_by_id("b").await.unwrap().is_none());
    assert_eq!(local_only_paths(&mut events), [b]);
}

#[tokio::test]
async fn remote_folder_delete_keeps_new_and_modified_files_and_removes_clean_ones() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    server.reset().await;
    for (id, body) in [("clean", b"c1"), ("deep", b"c2"), ("edited", b"c3")] {
        Mock::given(method("GET"))
            .and(path(format!("/me/drive/items/{id}/content")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body.to_vec()))
            .mount(&server)
            .await;
    }
    let mut clean = Remote::file("clean", "clean.txt", "e1", b"c1");
    clean.parent = "dir";
    let mut deep = Remote::file("deep", "deep.txt", "e1", b"c2");
    deep.parent = "dir/sub";
    let mut edited = Remote::file("edited", "edited.txt", "e1", b"c3");
    edited.parent = "dir";
    sync.handle_delta(vec![
        folder("dir", "dir", ""),
        folder("sub", "sub", "dir"),
        folder("hollow", "hollow", "dir"),
        clean.item(),
        deep.item(),
        edited.item(),
    ])
    .await
    .unwrap();
    let dir = sync.config.sync_dir.join("dir");
    tokio::fs::write(dir.join("edited.txt"), b"my edit")
        .await
        .unwrap();
    tokio::fs::write(dir.join("new.txt"), b"never uploaded")
        .await
        .unwrap();

    sync.handle_delta(vec![deleted("dir")]).await.unwrap();

    assert_eq!(names(&dir).await, ["edited.txt", "new.txt"]);
    assert_eq!(
        tokio::fs::read(dir.join("edited.txt")).await.unwrap(),
        b"my edit"
    );
    assert_eq!(
        tokio::fs::read(dir.join("new.txt")).await.unwrap(),
        b"never uploaded"
    );
    for id in ["dir", "sub", "hollow", "clean", "deep", "edited"] {
        assert!(sync.db.get_item_by_id(id).await.unwrap().is_none(), "{id}");
    }
}

#[tokio::test]
async fn remote_folder_delete_removes_a_fully_clean_tree() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    serve(&server, "clean", b"c1").await;
    let mut clean = Remote::file("clean", "clean.txt", "e1", b"c1");
    clean.parent = "dir/sub";
    sync.handle_delta(vec![
        folder("dir", "dir", ""),
        folder("sub", "sub", "dir"),
        clean.item(),
    ])
    .await
    .unwrap();

    sync.handle_delta(vec![deleted("dir")]).await.unwrap();

    assert!(names(&sync.config.sync_dir).await.is_empty());
}

#[tokio::test]
async fn folder_names_with_glob_characters_do_not_affect_siblings() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    server.reset().await;
    let mut items = vec![folder("star", "a*", ""), folder("sibling", "abc", "")];
    for (id, parent) in [("in-star", "a*"), ("in-sibling", "abc")] {
        Mock::given(method("GET"))
            .and(path(format!("/me/drive/items/{id}/content")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"data".to_vec()))
            .mount(&server)
            .await;
        let mut file = Remote::file(id, "f.txt", "e1", b"data");
        file.parent = parent;
        items.push(file.item());
    }
    sync.handle_delta(items).await.unwrap();

    sync.handle_delta(vec![deleted("star")]).await.unwrap();

    let root = &sync.config.sync_dir;
    assert_eq!(names(root).await, ["abc"]);
    assert_eq!(names(&root.join("abc")).await, ["f.txt"]);
    assert!(sync.db.get_item_by_id("in-star").await.unwrap().is_none());
    assert!(sync.db.get_item_by_id("sibling").await.unwrap().is_some());
    assert!(sync
        .db
        .get_item_by_id("in-sibling")
        .await
        .unwrap()
        .is_some());
}

#[test]
fn staging_names_are_per_item_beside_the_destination_and_ignored_by_the_watcher() {
    let dest = Path::new("/sync/Docs/report.docx");
    let staging = staging_path(dest, "01ABC!123");
    assert_eq!(staging.parent(), dest.parent());
    assert_eq!(staging, staging_path(dest, "01ABC!123"));
    assert_ne!(staging, staging_path(dest, "01ABC!124"));
    // Moving the item must not change what an interrupted download resumes.
    assert_eq!(
        staging.file_name(),
        staging_path(Path::new("/elsewhere/x"), "01ABC!123").file_name()
    );
    let name = staging.file_name().unwrap().to_str().unwrap();
    assert!(name.starts_with('.') && name.ends_with(".part"));
    assert!(crate::watcher::is_transient_name(name));
    // download_file_resumable keeps its partial copy at <staging>.tmp.
    assert!(crate::watcher::is_transient_name(&format!("{name}.tmp")));
}

#[tokio::test]
async fn set_aside_never_overwrites_an_existing_conflict_copy() {
    let temp = tempfile::tempdir().unwrap();
    let doc = temp.path().join("doc.txt");
    let taken = temp.path().join("doc_conflict_20200101_000000.txt");
    tokio::fs::write(&taken, b"older copy").await.unwrap();
    tokio::fs::write(&doc, b"newer copy").await.unwrap();

    let first = set_aside(&doc, "20200101_000000").await.unwrap();
    assert_eq!(
        first,
        temp.path().join("doc_conflict_20200101_000000_1.txt")
    );
    tokio::fs::write(&doc, b"newest copy").await.unwrap();
    let second = set_aside(&doc, "20200101_000000").await.unwrap();
    assert_eq!(
        second,
        temp.path().join("doc_conflict_20200101_000000_2.txt")
    );

    assert!(!tokio::fs::try_exists(&doc).await.unwrap());
    assert_eq!(tokio::fs::read(&taken).await.unwrap(), b"older copy");
    assert_eq!(tokio::fs::read(&first).await.unwrap(), b"newer copy");
    assert_eq!(tokio::fs::read(&second).await.unwrap(), b"newest copy");

    // A name without an extension gets the counter at the end.
    let plain = temp.path().join("README");
    tokio::fs::write(&plain, b"x").await.unwrap();
    let moved = set_aside(&plain, "20200101_000000").await.unwrap();
    assert_eq!(moved, temp.path().join("README_conflict_20200101_000000"));
}

async fn stage(sync: &SyncEngine, bytes: &[u8]) -> (PathBuf, PathBuf) {
    let dest = sync.config.sync_dir.join("doc.txt");
    let staging = staging_path(&dest, "doc");
    tokio::fs::write(&staging, bytes).await.unwrap();
    (staging, dest)
}

#[tokio::test]
async fn commit_replaces_only_bytes_it_may_replace() {
    let temp = tempfile::tempdir().unwrap();
    let sync = full_sync_engine(temp.path(), "unused");
    let known = vec![QuickXorHash::hash(b"known")];

    // Missing destination: just place it.
    let (staging, dest) = stage(&sync, b"remote").await;
    sync.commit_staged(&staging, &dest, &known).await.unwrap();
    assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"remote");
    assert!(conflict_copies(&sync.config.sync_dir).await.is_empty());

    // Bytes OneDrive has (the last synced version, or the incoming one).
    for recoverable in [b"known".as_slice(), b"remote".as_slice()] {
        let mut accepted = known.clone();
        accepted.push(QuickXorHash::hash(b"remote"));
        tokio::fs::write(&dest, recoverable).await.unwrap();
        let (staging, _) = stage(&sync, b"remote").await;
        sync.commit_staged(&staging, &dest, &accepted)
            .await
            .unwrap();
        assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"remote");
        assert!(conflict_copies(&sync.config.sync_dir).await.is_empty());
    }

    // Anything else is kept, and the user is told.
    let mut events = sync.subscribe();
    tokio::fs::write(&dest, b"unsent").await.unwrap();
    let (staging, _) = stage(&sync, b"remote").await;
    sync.commit_staged(&staging, &dest, &known).await.unwrap();
    assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"remote");
    let copies = conflict_copies(&sync.config.sync_dir).await;
    assert_eq!(copies.len(), 1);
    assert_eq!(copies[0].1, b"unsent");
    assert!(matches!(
        events.try_recv(),
        Ok(SyncEvent::ItemStateChanged {
            state: SyncState::Conflict,
            ..
        })
    ));
}

#[tokio::test]
async fn commit_keeps_a_symlink_or_directory_where_a_file_is_expected() {
    let temp = tempfile::tempdir().unwrap();
    let sync = full_sync_engine(temp.path(), "unused");
    let accepted = vec![QuickXorHash::hash(b"remote")];
    let outside = temp.path().join("outside.txt");
    tokio::fs::write(&outside, b"remote").await.unwrap();

    // Even a link to bytes that match is not a file we may replace.
    let (staging, dest) = stage(&sync, b"remote").await;
    tokio::fs::symlink(&outside, &dest).await.unwrap();
    sync.commit_staged(&staging, &dest, &accepted)
        .await
        .unwrap();
    assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"remote");
    assert!(!tokio::fs::symlink_metadata(&dest)
        .await
        .unwrap()
        .is_symlink());
    let links: Vec<_> = names(&sync.config.sync_dir)
        .await
        .into_iter()
        .filter(|name| name.contains("_conflict_"))
        .collect();
    assert_eq!(links.len(), 1);
    let kept = sync.config.sync_dir.join(&links[0]);
    assert_eq!(tokio::fs::read_link(&kept).await.unwrap(), outside);
    assert_eq!(tokio::fs::read(&outside).await.unwrap(), b"remote");

    let (staging, dest) = stage(&sync, b"remote").await;
    tokio::fs::remove_file(&dest).await.unwrap();
    tokio::fs::create_dir(&dest).await.unwrap();
    tokio::fs::write(dest.join("inside.txt"), b"mine")
        .await
        .unwrap();
    sync.commit_staged(&staging, &dest, &accepted)
        .await
        .unwrap();
    assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"remote");
    let moved: Vec<_> = names(&sync.config.sync_dir)
        .await
        .into_iter()
        .filter(|name| name.contains("_conflict_") && name != &links[0])
        .collect();
    assert_eq!(moved.len(), 1);
    assert_eq!(
        tokio::fs::read(sync.config.sync_dir.join(&moved[0]).join("inside.txt"))
            .await
            .unwrap(),
        b"mine"
    );
}

#[tokio::test]
async fn a_file_recreated_under_a_new_id_replaces_the_old_synced_copy_quietly() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let doc = synced_doc(&sync, &server, b"v1").await;

    // Delete and recreate on OneDrive: same path, new id, new content.
    serve(&server, "doc2", b"v2").await;
    sync.sync_item(&Remote::file("doc2", "doc.txt", "e1", b"v2").item())
        .await
        .unwrap();
    assert_eq!(tokio::fs::read(&doc).await.unwrap(), b"v2");
    assert!(conflict_copies(&sync.config.sync_dir).await.is_empty());
    assert!(sync.db.get_item_by_id("doc").await.unwrap().is_none());

    // The same, with an unsent edit on the old copy.
    tokio::fs::write(&doc, b"mine").await.unwrap();
    serve(&server, "doc3", b"v3").await;
    sync.sync_item(&Remote::file("doc3", "doc.txt", "e1", b"v3").item())
        .await
        .unwrap();
    assert_eq!(tokio::fs::read(&doc).await.unwrap(), b"v3");
    let copies = conflict_copies(&sync.config.sync_dir).await;
    assert_eq!(copies.len(), 1, "{copies:?}");
    assert_eq!(copies[0].1, b"mine");
}

#[tokio::test]
async fn an_interrupted_staged_download_resumes() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let doc = sync.config.sync_dir.join("doc.txt");
    let partial = staging_path(&doc, "doc").with_extension("part.tmp");
    tokio::fs::write(&partial, b"AAAA").await.unwrap();
    Mock::given(method("GET"))
        .and(path("/me/drive/items/doc/content"))
        .and(wiremock::matchers::header("Range", "bytes=4-"))
        .and(wiremock::matchers::header("If-Range", "e1"))
        .respond_with(ResponseTemplate::new(206).set_body_bytes(b"BBBB".to_vec()))
        .mount(&server)
        .await;

    sync.sync_item(&Remote::file("doc", "doc.txt", "e1", b"AAAABBBB").item())
        .await
        .unwrap();

    assert_eq!(tokio::fs::read(&doc).await.unwrap(), b"AAAABBBB");
    assert_eq!(names(&sync.config.sync_dir).await, ["doc.txt"]);
}

#[tokio::test]
async fn staging_files_are_never_uploaded() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let doc = sync.config.sync_dir.join("doc.txt");
    let staging = staging_path(&doc, "doc");
    tokio::fs::write(&staging, b"half a download")
        .await
        .unwrap();

    // notify reports a rename as one event naming both ends.
    let rename = notify::Event::new(notify::EventKind::Modify(notify::event::ModifyKind::Name(
        notify::event::RenameMode::Both,
    )))
    .add_path(staging)
    .add_path(sync.config.sync_dir.join("gone.txt"));
    let mut changes = LocalChanges::default();
    changes.feed(&rename, Instant::now());
    let later = Instant::now() + std::time::Duration::from_secs(5);
    assert_eq!(changes.waiting().len(), 2);
    sync.send_local_changes(&mut changes, later).await;
    assert!(changes.waiting().is_empty());

    assert!(server.received_requests().await.unwrap().is_empty());
}

async fn mock_upload(server: &MockServer, content: &[u8], reported: &[u8]) {
    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/me/drive/root"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "root"})))
        .mount(server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/me/drive/items/root:/doc.txt:/content"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "doc", "name": "doc.txt", "eTag": "e1", "size": content.len(),
            "file": {"hashes": {"quickXorHash": QuickXorHash::hash(reported)}},
            "parentReference": {"id": "root", "path": "/drive/root:"},
        })))
        .mount(server)
        .await;
}

#[tokio::test]
async fn upload_records_what_was_sent_so_a_later_edit_is_never_clean() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let doc = sync.config.sync_dir.join("doc.txt");
    tokio::fs::write(&doc, b"sent").await.unwrap();
    mock_upload(&server, b"sent", b"sent").await;

    sync.upload_item(&doc).await.unwrap();

    let recorded = sync.db.local_file("doc").await.unwrap().unwrap();
    assert_eq!(recorded.hash, QuickXorHash::hash(b"sent"));
    assert_eq!(recorded.size, 4);
    assert!(recorded.verified);

    // Untouched since the upload: the next remote version replaces it quietly.
    serve(&server, "doc", b"v2").await;
    sync.sync_item(&Remote::file("doc", "doc.txt", "e2", b"v2").item())
        .await
        .unwrap();
    assert_eq!(tokio::fs::read(&doc).await.unwrap(), b"v2");
    assert!(conflict_copies(&sync.config.sync_dir).await.is_empty());

    // An edit made after the upload is unsent, however recent the upload was.
    mock_upload(&server, b"v2", b"v2").await;
    sync.upload_item(&doc).await.unwrap();
    tokio::fs::write(&doc, b"edited after").await.unwrap();
    serve(&server, "doc", b"v3").await;
    sync.sync_item(&Remote::file("doc", "doc.txt", "e3", b"v3").item())
        .await
        .unwrap();
    assert_eq!(tokio::fs::read(&doc).await.unwrap(), b"v3");
    let copies = conflict_copies(&sync.config.sync_dir).await;
    assert_eq!(copies.len(), 1, "{copies:?}");
    assert_eq!(copies[0].1, b"edited after");
}

#[tokio::test]
async fn upload_that_graph_stored_differently_is_sent_but_not_recoverable() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let doc = sync.config.sync_dir.join("doc.txt");
    tokio::fs::write(&doc, b"what we sent").await.unwrap();
    // Some accounts rewrite Office files on upload, so Graph's hash differs.
    mock_upload(&server, b"what we sent", b"what graph stored").await;

    sync.upload_item(&doc).await.unwrap();

    // Recorded, so a scan for unsent edits sees these bytes as sent...
    let recorded = sync.db.local_file("doc").await.unwrap().unwrap();
    assert_eq!(recorded.hash, QuickXorHash::hash(b"what we sent"));
    assert!(!recorded.verified);
    let row = sync.db.get_item_by_id("doc").await.unwrap().unwrap();
    assert_eq!(
        row.quick_xor_hash,
        Some(QuickXorHash::hash(b"what graph stored"))
    );

    // ...but never as bytes OneDrive can give back: the next remote change
    // keeps them as a conflict copy.
    serve(&server, "doc", b"v2").await;
    sync.sync_item(&Remote::file("doc", "doc.txt", "e2", b"v2").item())
        .await
        .unwrap();
    assert_eq!(tokio::fs::read(&doc).await.unwrap(), b"v2");
    let copies = conflict_copies(&sync.config.sync_dir).await;
    assert_eq!(copies.len(), 1, "{copies:?}");
    assert_eq!(copies[0].1, b"what we sent");
}

#[tokio::test]
async fn upload_of_a_file_that_moved_during_the_upload_records_nothing() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let doc = sync.config.sync_dir.join("doc.txt");
    tokio::fs::write(&doc, b"sent").await.unwrap();
    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/me/drive/root"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "root"})))
        .mount(&server)
        .await;
    // The file is touched while the server is answering, i.e. after the
    // fingerprint was taken and before the upload is over.
    let touched = doc.clone();
    Mock::given(method("PUT"))
        .respond_with(move |_: &wiremock::Request| {
            let file = std::fs::File::options().write(true).open(&touched).unwrap();
            let later = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_500_000_000);
            file.set_modified(later).unwrap();
            ResponseTemplate::new(200).set_body_json(json!({
                "id": "doc", "name": "doc.txt", "eTag": "e1",
                "parentReference": {"id": "root", "path": "/drive/root:"},
            }))
        })
        .mount(&server)
        .await;
    sync.upload_item(&doc).await.unwrap();

    assert!(sync.db.local_file("doc").await.unwrap().is_none());
}

#[tokio::test]
async fn on_demand_upload_records_no_local_file() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    // The test engine is on-demand by default.
    let sync = engine(temp.path(), &server.uri());
    assert!(sync.config.on_demand);
    let doc = sync.config.sync_dir.join("doc.txt");
    tokio::fs::write(&doc, b"sent").await.unwrap();
    mock_upload(&server, b"sent", b"sent").await;

    sync.upload_item(&doc).await.unwrap();

    assert!(sync.db.get_item_by_id("doc").await.unwrap().is_some());
    assert!(sync.db.local_file("doc").await.unwrap().is_none());
}

#[tokio::test]
async fn remote_rename_onto_an_unrelated_untracked_file_keeps_that_file() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let mut first = Remote::file("doc", "doc.txt", "e1", b"v1");
    first.ctag = Some("c1");
    serve(&server, "doc", b"v1").await;
    sync.sync_item(&first.item()).await.unwrap();
    let renamed = sync.config.sync_dir.join("renamed.txt");
    tokio::fs::write(&renamed, b"unrelated").await.unwrap();

    // Renamed on OneDrive, same content, onto a name a user file already has.
    let mut moved = Remote::file("doc", "renamed.txt", "e2", b"v1");
    moved.ctag = Some("c1");
    sync.sync_item(&moved.item()).await.unwrap();

    assert_eq!(tokio::fs::read(&renamed).await.unwrap(), b"v1");
    let copies = conflict_copies(&sync.config.sync_dir).await;
    assert_eq!(copies.len(), 1, "{copies:?}");
    assert_eq!(copies[0].1, b"unrelated");
    let row = sync.db.get_item_by_id("doc").await.unwrap().unwrap();
    assert_eq!(row.local_path, renamed);
}

#[tokio::test]
async fn remote_delete_keeps_a_file_that_is_no_longer_a_regular_file() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let (a, b) = synced_pair(&sync, &server).await;
    let target = temp.path().join("precious.txt");
    tokio::fs::write(&target, b"aaa").await.unwrap();
    tokio::fs::remove_file(&a).await.unwrap();
    tokio::fs::symlink(&target, &a).await.unwrap();

    sync.handle_delta(vec![deleted("a"), deleted("b")])
        .await
        .unwrap();

    // The link is not the bytes OneDrive had, whatever it points at.
    assert!(tokio::fs::symlink_metadata(&a).await.unwrap().is_symlink());
    assert_eq!(tokio::fs::read(&target).await.unwrap(), b"aaa");
    assert!(!tokio::fs::try_exists(&b).await.unwrap());
}

#[tokio::test]
async fn remote_folder_delete_leaves_a_symlinked_folder_and_its_target_alone() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    sync.handle_delta(vec![folder("dir", "dir", ""), folder("sub", "sub", "dir")])
        .await
        .unwrap();
    let elsewhere = temp.path().join("elsewhere");
    tokio::fs::create_dir(&elsewhere).await.unwrap();
    tokio::fs::write(elsewhere.join("keep.txt"), b"keep")
        .await
        .unwrap();
    let sub = sync.config.sync_dir.join("dir/sub");
    tokio::fs::remove_dir(&sub).await.unwrap();
    tokio::fs::symlink(&elsewhere, &sub).await.unwrap();

    sync.handle_delta(vec![deleted("dir")]).await.unwrap();

    assert_eq!(
        tokio::fs::read(elsewhere.join("keep.txt")).await.unwrap(),
        b"keep"
    );
    assert!(tokio::fs::symlink_metadata(&sub)
        .await
        .unwrap()
        .is_symlink());
}

#[tokio::test]
async fn remote_folder_delete_spares_files_with_a_queued_upload() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    serve(&server, "queued", b"q").await;
    let mut queued = Remote::file("queued", "queued.txt", "e1", b"q");
    queued.parent = "dir";
    sync.handle_delta(vec![folder("dir", "dir", ""), queued.item()])
        .await
        .unwrap();
    let file = sync.config.sync_dir.join("dir/queued.txt");
    let cache = sync.cache_dir.clone().unwrap().join("queued");
    tokio::fs::write(&cache, b"q").await.unwrap();
    sync.db
        .enqueue_upload(&PendingUpload {
            item_id: "queued".into(),
            parent_id: "root".into(),
            name: "queued.txt".into(),
            source_path: cache,
            attempts: 0,
            next_attempt: Utc::now(),
            last_error: None,
        })
        .await
        .unwrap();

    sync.handle_delta(vec![deleted("dir")]).await.unwrap();

    assert!(tokio::fs::try_exists(&file).await.unwrap());
    assert!(sync.db.get_item_by_id("queued").await.unwrap().is_some());
}

#[tokio::test]
async fn remote_delete_clears_a_leftover_staging_file() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let (a, _) = synced_pair(&sync, &server).await;
    let staging = staging_path(&a, "a");
    tokio::fs::write(&staging, b"stale").await.unwrap();

    sync.handle_delta(vec![deleted("a")]).await.unwrap();

    assert_eq!(names(&sync.config.sync_dir).await, ["b.txt"]);
}
