//! Full local sync: what local changes send to OneDrive. The watcher tests use
//! real filesystem events, because their order is what has gone wrong before.
use super::{
    local_content_tests::{folder, full_sync_engine, names, serve, Remote},
    SyncEngine,
};
use crate::{
    state::{SyncEvent, SyncState},
    watcher::{LocalChange, LocalChanges},
};
use serde_json::json;
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use wiremock::{
    matchers::{header, method, path, query_param},
    Mock, MockServer, Request, ResponseTemplate,
};

const DOC: &str = "/me/drive/items/doc";
const DOC_CONTENT: &str = "/me/drive/items/root:/doc.txt:/content";

/// A drive that accepts uploads, folder creates and deletes.
pub(super) async fn accept_changes(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/me/drive/root"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "root"})))
        .mount(server)
        .await;
    Mock::given(method("PUT"))
        .respond_with(|request: &Request| {
            let name = request
                .url
                .path()
                .rsplit('/')
                .nth(1)
                .unwrap()
                .trim_end_matches(':');
            let id = if name == "doc.txt" { "doc" } else { name };
            ResponseTemplate::new(200)
                .set_body_json(serde_json::to_value(sent(id, name, &request.body)).unwrap())
        })
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .respond_with(|request: &Request| {
            let body: serde_json::Value = request.body_json().unwrap();
            ResponseTemplate::new(201).set_body_json(json!({
                "id": body["name"], "name": body["name"], "eTag": "f1", "folder": {},
            }))
        })
        .mount(server)
        .await;
    Mock::given(method("DELETE"))
        .respond_with(ResponseTemplate::new(204))
        .mount(server)
        .await;
}

fn sent(id: &str, name: &str, body: &[u8]) -> serde_json::Value {
    json!({
        "id": id, "name": name, "eTag": "sent", "size": body.len(),
        "file": {"hashes": {"quickXorHash": crate::quickxor::QuickXorHash::hash(body)}},
        "parentReference": {"id": "root", "path": "/drive/root:"},
    })
}

/// Everything that changed OneDrive, as "METHOD path".
pub(super) async fn mutations(server: &MockServer) -> Vec<String> {
    let requests = server.received_requests().await.unwrap();
    requests
        .iter()
        .filter(|r| r.method.as_str() != "GET")
        .map(|r| format!("{} {}", r.method, r.url.path()))
        .collect()
}

/// Wait until OneDrive has received `wanted`, however slow the machine is.
pub(super) async fn received(server: &MockServer, wanted: &str) {
    for _ in 0..200 {
        if mutations(server).await.iter().any(|m| m == wanted) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("never saw {wanted}: {:?}", mutations(server).await);
}

pub(super) struct Watched {
    pub(super) temp: tempfile::TempDir,
    pub(super) server: MockServer,
    pub(super) sync: Arc<SyncEngine>,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Drop for Watched {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Watched {
    /// An engine that has synced `doc.txt` ("old") and is watching its folder.
    pub(super) async fn start() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let server = MockServer::start().await;
        let sync = Arc::new(full_sync_engine(temp.path(), &server.uri()));
        synced_doc(&sync, &server).await;
        accept_changes(&server).await;
        let task = tokio::spawn(Arc::clone(&sync).local_watcher_loop());
        let this = Watched {
            temp,
            server,
            sync,
            task,
        };
        // The watch is up once a new file is noticed.
        this.settle("ready").await;
        this
    }

    pub(super) fn path(&self, name: &str) -> PathBuf {
        self.sync.config.sync_dir.join(name)
    }

    /// Wait until everything done so far has been handled. Changes settle in
    /// order and are sent one at a time, so once a second marker written after
    /// the first arrives, the pass that held the first is over.
    pub(super) async fn settle(&self, tag: &str) {
        for step in ["1", "2"] {
            let name = format!("{tag}{step}");
            let wanted = format!("PUT /me/drive/items/root:/{name}:/content");
            // Written again if missed: the watch may not be up yet.
            while !mutations(&self.server).await.contains(&wanted) {
                tokio::fs::write(self.path(&name), b"marker").await.unwrap();
                for _ in 0..40 {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    if mutations(&self.server).await.contains(&wanted) {
                        break;
                    }
                }
            }
        }
    }

    /// Changes sent to OneDrive, without the markers.
    pub(super) async fn sent(&self) -> Vec<String> {
        let mut all = mutations(&self.server).await;
        all.retain(|m| !m.contains("ready") && !m.contains("done"));
        all
    }
}

pub(super) async fn synced_doc(sync: &SyncEngine, server: &MockServer) -> PathBuf {
    serve(server, "doc", b"old").await;
    sync.sync_item(&Remote::file("doc", "doc.txt", "e1", b"old").item())
        .await
        .unwrap();
    sync.config.sync_dir.join("doc.txt")
}

/// Send one settled change and return what is still waiting afterwards.
async fn send(sync: &SyncEngine, path: &Path, removed: bool) -> LocalChanges {
    let mut changes = LocalChanges::default();
    let now = Instant::now();
    let change = LocalChange {
        path: path.to_owned(),
        removed,
        ..Default::default()
    };
    changes.defer(change, now);
    sync.send_local_changes(&mut changes, now).await;
    changes
}

async fn delete(sync: &SyncEngine, path: &Path) -> LocalChanges {
    send(sync, path, true).await
}

async fn change(sync: &SyncEngine, path: &Path) -> LocalChanges {
    send(sync, path, false).await
}

#[tokio::test]
async fn an_edit_made_in_place_is_uploaded() {
    let watched = Watched::start().await;
    let mut doc = fs::OpenOptions::new()
        .append(true)
        .open(watched.path("doc.txt"))
        .unwrap();
    doc.write_all(b"+more").unwrap();
    drop(doc);

    received(&watched.server, &format!("PUT {DOC_CONTENT}")).await;
    let requests = watched.server.received_requests().await.unwrap();
    let upload = requests
        .iter()
        .find(|r| r.url.path() == DOC_CONTENT)
        .unwrap();
    assert_eq!(upload.body, b"old+more");
    assert_eq!(upload.headers.get("if-match").unwrap(), "e1");
}

#[tokio::test]
async fn a_file_deleted_and_recreated_is_uploaded_not_deleted() {
    let watched = Watched::start().await;
    let doc = watched.path("doc.txt");
    fs::remove_file(&doc).unwrap();
    fs::write(&doc, b"new").unwrap();

    received(&watched.server, &format!("PUT {DOC_CONTENT}")).await;
    watched.settle("done").await;
    assert_eq!(watched.sent().await, [format!("PUT {DOC_CONTENT}")]);
    assert_eq!(fs::read(doc).unwrap(), b"new");
}

#[tokio::test]
async fn deleting_a_file_deletes_the_revision_this_device_had() {
    let watched = Watched::start().await;
    fs::remove_file(watched.path("doc.txt")).unwrap();

    received(&watched.server, &format!("DELETE {DOC}")).await;
    let requests = watched.server.received_requests().await.unwrap();
    let delete = requests
        .iter()
        .find(|r| r.method.as_str() == "DELETE")
        .unwrap();
    assert_eq!(delete.headers.get("if-match").unwrap(), "e1");
}

#[tokio::test]
async fn moving_a_file_out_deletes_the_revision_this_device_had() {
    let watched = Watched::start().await;
    let outside = watched.temp.path().join("doc.txt");
    fs::rename(watched.path("doc.txt"), &outside).unwrap();

    received(&watched.server, &format!("DELETE {DOC}")).await;
    watched.settle("done").await;
    assert_eq!(watched.sent().await, [format!("DELETE {DOC}")]);
    let requests = watched.server.received_requests().await.unwrap();
    let delete = requests
        .iter()
        .find(|r| r.method.as_str() == "DELETE")
        .unwrap();
    assert_eq!(delete.headers.get("if-match").unwrap(), "e1");
    assert_eq!(fs::read(outside).unwrap(), b"old");
}

#[tokio::test]
async fn a_newer_remote_revision_survives_a_local_delete_and_comes_back() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let doc = synced_doc(&sync, &server).await;
    fs::remove_file(&doc).unwrap();
    Mock::given(method("DELETE"))
        .respond_with(ResponseTemplate::new(412))
        .expect(1)
        .mount(&server)
        .await;
    let mut events = sync.subscribe();

    delete(&sync, &doc).await;

    assert!(matches!(events.try_recv(), Ok(SyncEvent::Error(_))));
    let row = sync.db.get_item_by_id("doc").await.unwrap().unwrap();
    assert!(matches!(row.sync_state, SyncState::Error(_)));
    serve(&server, "doc", b"theirs").await;
    sync.sync_item(&Remote::file("doc", "doc.txt", "e2", b"theirs").item())
        .await
        .unwrap();
    assert_eq!(fs::read(&doc).unwrap(), b"theirs");
}

#[tokio::test]
async fn a_refused_delete_keeps_the_row_and_an_already_deleted_one_drops_it() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let doc = synced_doc(&sync, &server).await;
    fs::remove_file(&doc).unwrap();
    for (status, kept) in [(403, true), (404, false)] {
        server.reset().await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(status))
            .expect(1)
            .mount(&server)
            .await;
        delete(&sync, &doc).await;
        let row = sync.db.get_item_by_id("doc").await.unwrap();
        assert_eq!(row.is_some(), kept, "{status}");
    }
}

#[tokio::test]
async fn a_missing_sync_folder_deletes_nothing() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let doc = synced_doc(&sync, &server).await;
    server.reset().await;
    fs::remove_dir_all(&sync.config.sync_dir).unwrap();

    delete(&sync, &doc).await;

    assert!(server.received_requests().await.unwrap().is_empty());
    assert!(sync.db.get_item_by_id("doc").await.unwrap().is_some());
}

/// The engine removes a local copy before its row when an item leaves the
/// selected folders. The item is still on OneDrive and must stay there.
#[tokio::test]
async fn a_copy_the_engine_is_removing_is_not_deleted_from_onedrive() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = Arc::new(full_sync_engine(temp.path(), &server.uri()));
    let doc = synced_doc(&sync, &server).await;
    server.reset().await;

    let layout = sync.local_layout.lock().await;
    fs::remove_file(&doc).unwrap();
    let watcher = tokio::spawn({
        let (sync, doc) = (Arc::clone(&sync), doc.clone());
        async move { delete(&sync, &doc).await }
    });
    tokio::task::yield_now().await;
    sync.db.delete_item("doc").await.unwrap();
    drop(layout);
    watcher.await.unwrap();

    assert!(server.received_requests().await.unwrap().is_empty());
}

/// `Dir` with `a.txt` tracked in it, then deleted locally.
async fn deleted_folder(sync: &SyncEngine, server: &MockServer) -> PathBuf {
    serve(server, "a", b"a").await;
    sync.sync_item(&folder("dir", "Dir", "")).await.unwrap();
    let mut file = Remote::file("a", "a.txt", "e1", b"a");
    file.parent = "Dir";
    sync.sync_item(&file.item()).await.unwrap();
    let dir = sync.config.sync_dir.join("Dir");
    tokio::fs::remove_dir_all(&dir).await.unwrap();
    server.reset().await;
    dir
}

async fn children(server: &MockServer, items: serde_json::Value) {
    Mock::given(method("GET"))
        .and(path("/me/drive/items/dir/children"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"value": items})))
        .mount(server)
        .await;
}

#[tokio::test]
async fn a_deleted_folder_goes_once_onedrive_says_it_is_empty() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let dir = deleted_folder(&sync, &server).await;
    accept_changes(&server).await;
    children(&server, json!([])).await;

    // Out of order: the folder waits for what is tracked inside it.
    delete(&sync, &dir).await;
    assert!(mutations(&server).await.is_empty());
    assert!(!dir.exists());

    delete(&sync, &dir.join("a.txt")).await;
    delete(&sync, &dir).await;
    assert_eq!(
        mutations(&server).await,
        ["DELETE /me/drive/items/a", "DELETE /me/drive/items/dir"]
    );
    assert!(sync.db.get_item_by_id("dir").await.unwrap().is_none());
}

#[tokio::test]
async fn a_deleted_folder_with_unseen_remote_content_is_kept_and_restored() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let dir = deleted_folder(&sync, &server).await;
    accept_changes(&server).await;
    children(
        &server,
        json!([{"id": "theirs", "name": "new.txt", "file": {}}]),
    )
    .await;

    delete(&sync, &dir.join("a.txt")).await;
    delete(&sync, &dir).await;

    assert_eq!(mutations(&server).await, ["DELETE /me/drive/items/a"]);
    assert!(names(&dir).await.is_empty());
    assert!(sync.db.get_item_by_id("dir").await.unwrap().is_some());
}

#[tokio::test]
async fn what_arrives_from_onedrive_is_not_sent_back() {
    let watched = Watched::start().await;
    let sync = &watched.sync;
    Mock::given(method("GET"))
        .and(path("/me/drive/items/a/content"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"a"))
        .mount(&watched.server)
        .await;
    sync.sync_item(&folder("dir", "Dir", "")).await.unwrap();
    let mut file = Remote::file("a", "a.txt", "e1", b"a");
    file.parent = "Dir";
    sync.sync_item(&file.item()).await.unwrap();
    watched.settle("done").await;

    // A remote rename moves local files, which is no local change either.
    sync.handle_delta(vec![folder("dir", "Renamed", "")])
        .await
        .unwrap();
    assert!(watched.path("Renamed/a.txt").exists());
    watched.settle("done-again").await;

    assert!(
        watched.sent().await.is_empty(),
        "{:?}",
        watched.sent().await
    );
}

#[tokio::test]
async fn a_folder_moved_in_is_uploaded_with_its_contents() {
    let watched = Watched::start().await;
    let tree = watched.temp.path().join("Tree");
    fs::create_dir_all(tree.join("Sub")).unwrap();
    fs::write(tree.join("Sub/deep.txt"), b"deep").unwrap();
    fs::write(tree.join("top.txt"), b"top").unwrap();
    fs::rename(tree, watched.path("Tree")).unwrap();

    received(
        &watched.server,
        "PUT /me/drive/items/Sub:/deep.txt:/content",
    )
    .await;
    received(
        &watched.server,
        "PUT /me/drive/items/Tree:/top.txt:/content",
    )
    .await;
    watched.settle("done").await;
    let mut sent = watched.sent().await;
    sent.sort();
    assert_eq!(
        sent,
        [
            "POST /me/drive/items/Tree/children",
            "POST /me/drive/items/root/children",
            "PUT /me/drive/items/Sub:/deep.txt:/content",
            "PUT /me/drive/items/Tree:/top.txt:/content",
        ]
    );
}

#[tokio::test]
async fn a_file_in_an_unknown_folder_never_lands_in_the_drive_root() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    accept_changes(&server).await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let dir = sync.config.sync_dir.join("New");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("a.txt"), b"a").unwrap();

    assert!(sync.upload_item(&dir.join("a.txt")).await.is_err());
    assert!(mutations(&server).await.is_empty());

    // The watcher creates the folder first and then looks at all of it.
    let further = change(&sync, &dir.join("a.txt")).await;
    assert_eq!(further.waiting(), [(dir.join("a.txt").as_path(), 0)]);
    assert_eq!(
        mutations(&server).await,
        [
            "POST /me/drive/items/root/children",
            "PUT /me/drive/items/New:/a.txt:/content"
        ]
    );
}

#[tokio::test]
async fn a_new_file_never_replaces_one_onedrive_already_has() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "root"})))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(DOC_CONTENT))
        .and(header("If-None-Match", "*"))
        .and(query_param("@microsoft.graph.conflictBehavior", "fail"))
        .respond_with(ResponseTemplate::new(409))
        .expect(1)
        .mount(&server)
        .await;
    let doc = sync.config.sync_dir.join("doc.txt");
    fs::write(&doc, b"mine").unwrap();

    // Repeating it cannot help; the next delta settles both files.
    assert!(change(&sync, &doc).await.waiting().is_empty());

    assert_eq!(fs::read(&doc).unwrap(), b"mine");
    assert!(sync.db.get_item_by_path(&doc).await.unwrap().is_none());
}

#[tokio::test]
async fn only_bytes_onedrive_lacks_are_uploaded() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let doc = synced_doc(&sync, &server).await;
    accept_changes(&server).await;

    // Touched: same bytes, new time. The record follows the file.
    super::local_content_tests::set_mtime(&doc, 1_500_000_000).await;
    change(&sync, &doc).await;
    assert!(mutations(&server).await.is_empty());
    let record = sync.db.local_file("doc").await.unwrap().unwrap();
    assert_eq!(record.mtime_ns, 1_500_000_000_000_000_000);
    assert!(record.verified);

    // Same size and time but other bytes: only the hash can tell.
    fs::write(&doc, b"new").unwrap();
    super::local_content_tests::set_mtime(&doc, 1_500_000_000).await;
    change(&sync, &doc).await;
    assert_eq!(mutations(&server).await, [format!("PUT {DOC_CONTENT}")]);

    // An explicit request is always sent.
    sync.upload_item(&doc).await.unwrap();
    assert_eq!(mutations(&server).await.len(), 2);
}

#[tokio::test]
async fn excluded_folders_and_symlinked_folders_send_nothing() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let mut sync = full_sync_engine(temp.path(), &server.uri());
    Arc::make_mut(&mut sync.config).excluded_patterns = vec!["build".into()];
    let excluded = sync.config.sync_dir.join("build/out.bin");
    fs::create_dir_all(excluded.parent().unwrap()).unwrap();
    fs::write(&excluded, b"out").unwrap();
    let outside = temp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("private"), b"private").unwrap();
    let link = sync.config.sync_dir.join("link");
    std::os::unix::fs::symlink(&outside, &link).unwrap();

    for path in [&excluded, &link, &link.join("private")] {
        change(&sync, path).await;
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn touching_a_tracked_folder_does_not_create_it_again() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    sync.sync_item(&folder("dir", "Dir", "")).await.unwrap();
    let waiting = change(&sync, &sync.config.sync_dir.join("Dir")).await;
    assert!(waiting.waiting().is_empty());
    assert!(mutations(&server).await.is_empty());
}

#[tokio::test]
async fn changes_made_while_paused_are_sent_on_resume() {
    let watched = Watched::start().await;
    let gone = watched.path("ready1");
    watched.sync.pause().await;
    fs::write(watched.path("doc.txt"), b"edited").unwrap();
    fs::remove_file(gone).unwrap();
    // Well past the debounce window: nothing may leave while paused.
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert!(watched.sent().await.is_empty());

    watched.sync.resume().await;
    received(&watched.server, &format!("PUT {DOC_CONTENT}")).await;
    received(&watched.server, "DELETE /me/drive/items/ready1").await;
}

async fn refuse_uploads(server: &MockServer, response: ResponseTemplate) {
    server.reset().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "root"})))
        .mount(server)
        .await;
    Mock::given(method("PUT"))
        .respond_with(response)
        .mount(server)
        .await;
}

async fn state(sync: &SyncEngine) -> SyncState {
    let row = sync.db.get_item_by_id("doc").await.unwrap().unwrap();
    row.sync_state
}

#[tokio::test]
async fn a_failed_upload_is_retried_until_it_succeeds() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let doc = synced_doc(&sync, &server).await;
    refuse_uploads(&server, ResponseTemplate::new(403)).await;
    fs::write(&doc, b"edited").unwrap();

    let mut changes = change(&sync, &doc).await;
    assert_eq!(changes.waiting(), [(doc.as_path(), 1)]);
    assert!(matches!(state(&sync).await, SyncState::Error(_)));

    // Not due yet, then due.
    let now = Instant::now();
    sync.send_local_changes(&mut changes, now).await;
    assert_eq!(mutations(&server).await.len(), 1);
    server.reset().await;
    accept_changes(&server).await;
    sync.send_local_changes(&mut changes, now + Duration::from_secs(3600))
        .await;
    assert!(changes.waiting().is_empty());
    assert_eq!(mutations(&server).await, [format!("PUT {DOC_CONTENT}")]);
    assert_eq!(state(&sync).await, SyncState::Synced);
}

#[tokio::test]
async fn retries_end_with_the_edit_in_place_and_a_message() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let doc = synced_doc(&sync, &server).await;
    refuse_uploads(
        &server,
        ResponseTemplate::new(403).set_body_string("private"),
    )
    .await;
    fs::write(&doc, b"edited").unwrap();
    let mut events = sync.subscribe();

    let mut changes = change(&sync, &doc).await;
    let mut now = Instant::now();
    for _ in 0..20 {
        now += Duration::from_secs(3600);
        sync.send_local_changes(&mut changes, now).await;
    }

    assert!(changes.waiting().is_empty());
    let limit = super::uploads::MAX_ATTEMPTS as usize;
    assert_eq!(mutations(&server).await.len(), limit);
    let mut messages = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let SyncEvent::Error(message) = event {
            messages.push(message);
        }
    }
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert!(messages[1].starts_with("Gave up"));
    assert!(messages.iter().all(|m| !m.contains("private")));
    assert_eq!(fs::read(&doc).unwrap(), b"edited");
    assert!(matches!(state(&sync).await, SyncState::Error(_)));
}

#[tokio::test]
async fn throttling_holds_the_whole_pass_without_costing_attempts() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let throttled = ResponseTemplate::new(429).insert_header("Retry-After", "600");
    refuse_uploads(&server, throttled).await;
    let now = Instant::now();
    let mut changes = LocalChanges::default();
    for name in ["a", "b", "c"] {
        let path = sync.config.sync_dir.join(name);
        fs::write(&path, name).unwrap();
        changes.queue(path, now);
    }

    sync.send_local_changes(&mut changes, now).await;
    sync.send_local_changes(&mut changes, now + Duration::from_secs(599))
        .await;

    assert_eq!(mutations(&server).await.len(), 1);
    let waiting = changes.waiting();
    assert_eq!(waiting.len(), 3);
    assert!(waiting.iter().all(|(_, attempts)| *attempts == 0));
}

#[tokio::test]
async fn upgrading_without_a_marker_syncs_edits_and_new_files_but_skips_deletes_once() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let doc = synced_doc(&sync, &server).await;
    let gone = sync.config.sync_dir.join("gone.txt");
    serve(&server, "gone", b"gone").await;
    sync.sync_item(&Remote::file("gone", "gone.txt", "e1", b"gone").item())
        .await
        .unwrap();
    let now = Instant::now();
    let mut changes = LocalChanges::default();
    sync.queue_unsent_edits(&mut changes, None, now)
        .await
        .unwrap();
    assert!(changes.waiting().is_empty(), "unchanged files are not read");
    drop(sync);

    fs::write(&doc, b"edited offline").unwrap();
    fs::remove_file(&gone).unwrap();
    let restarted = Arc::new(full_sync_engine(temp.path(), &server.uri()));
    fs::write(restarted.config.sync_dir.join("new.txt"), b"created").unwrap();
    server.reset().await;
    accept_changes(&server).await;
    let task = tokio::spawn(Arc::clone(&restarted).local_watcher_loop());

    received(&server, &format!("PUT {DOC_CONTENT}")).await;
    received(&server, "PUT /me/drive/items/root:/new.txt:/content").await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    task.abort();
    let mut sent = mutations(&server).await;
    sent.sort();
    assert_eq!(
        sent,
        [
            format!("PUT {DOC_CONTENT}"),
            "PUT /me/drive/items/root:/new.txt:/content".into(),
        ]
    );
    assert!(restarted.db.local_sync_root().await.unwrap().is_some());
    assert!(restarted
        .config
        .sync_dir
        .join(".ferricdrive-sync")
        .is_file());
    assert!(restarted.db.get_item_by_id("gone").await.unwrap().is_some());
}

#[tokio::test]
async fn a_database_without_records_compares_hashes_once() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let doc = synced_doc(&sync, &server).await;
    // As left by a version that kept no records.
    let row = sync.db.get_item_by_id("doc").await.unwrap().unwrap();
    sync.db
        .upsert_item_with_local_file(&row, None)
        .await
        .unwrap();
    server.reset().await;
    let now = Instant::now();
    let mut changes = LocalChanges::default();

    sync.queue_unsent_edits(&mut changes, None, now)
        .await
        .unwrap();
    assert_eq!(changes.waiting(), [(doc.as_path(), 0)]);
    sync.send_local_changes(&mut changes, now).await;
    sync.queue_unsent_edits(&mut changes, None, now)
        .await
        .unwrap();

    assert!(changes.waiting().is_empty());
    assert!(server.received_requests().await.unwrap().is_empty());
}
