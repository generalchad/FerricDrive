//! Full local sync: local renames and moves keep their OneDrive item.
use super::{
    local_content_tests::{
        conflict_copies, folder, full_sync_engine, names, serve, set_mtime, Remote,
    },
    local_tests::{accept_changes, mutations, received, synced_doc, Watched},
    SyncEngine,
};
use crate::{
    db::DbItem,
    state::SyncState,
    watcher::{LocalChange, LocalChanges},
};
use graph_client::DriveItem;
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use wiremock::{
    matchers::{header, method, path, path_regex},
    Mock, MockServer, Request, ResponseTemplate,
};

const PATCH_DOC: &str = "PATCH /me/drive/items/doc";

/// A drive that accepts moves, on top of everything else.
async fn accept_moves(server: &MockServer) {
    Mock::given(method("PATCH"))
        .respond_with(|request: &Request| {
            let body: Value = request.body_json().unwrap();
            let id = request.url.path().rsplit('/').next().unwrap();
            ResponseTemplate::new(200).set_body_json(json!({
                "id": id, "name": body["name"], "eTag": "moved",
                "parentReference": body["parentReference"],
            }))
        })
        .mount(server)
        .await;
    // No folder holds anything this device does not know of.
    Mock::given(method("GET"))
        .and(path_regex("/children$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"value": []})))
        .mount(server)
        .await;
    accept_changes(server).await;
}

/// Name, new parent and expected revision of every move that was sent.
async fn moves(server: &MockServer) -> Vec<(String, String, String)> {
    let requests = server.received_requests().await.unwrap();
    requests
        .iter()
        .filter(|r| r.method.as_str() == "PATCH")
        .map(|r| {
            let body: Value = r.body_json().unwrap();
            let text = |value: &Value| value.as_str().unwrap().to_owned();
            (
                text(&body["name"]),
                text(&body["parentReference"]["id"]),
                r.headers["if-match"].to_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn sent_move(name: &str, parent: &str, etag: &str) -> (String, String, String) {
    (name.into(), parent.into(), etag.into())
}

/// Forget all mocks and requests, and answer only for the drive root.
async fn fresh_drive(server: &MockServer) {
    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/me/drive/root"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "root"})))
        .mount(server)
        .await;
}

/// Rename on disk and send it, returning what is still waiting.
async fn rename(sync: &SyncEngine, from: &Path, to: &Path) -> LocalChanges {
    tokio::fs::rename(from, to).await.unwrap();
    send_rename(sync, from, to).await
}

async fn send_rename(sync: &SyncEngine, from: &Path, to: &Path) -> LocalChanges {
    let mut changes = LocalChanges::default();
    let now = Instant::now();
    changes.defer(renamed(from, to), now);
    sync.send_local_changes(&mut changes, now).await;
    changes
}

fn renamed(from: &Path, to: &Path) -> LocalChange {
    LocalChange {
        path: to.to_owned(),
        moved_from: Some(from.to_owned()),
        ..Default::default()
    }
}

async fn row(sync: &SyncEngine, id: &str) -> DbItem {
    sync.db.get_item_by_id(id).await.unwrap().unwrap()
}

/// `Dir` holding `a.txt` and `Sub/b.txt`, all synced.
async fn synced_tree(sync: &SyncEngine, server: &MockServer) -> PathBuf {
    sync.sync_item(&folder("dir", "Dir", "")).await.unwrap();
    sync.sync_item(&folder("sub", "Sub", "Dir")).await.unwrap();
    for (id, name, parent) in [("a", "a.txt", "Dir"), ("b", "b.txt", "Dir/Sub")] {
        Mock::given(method("GET"))
            .and(path(format!("/me/drive/items/{id}/content")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(id))
            .mount(server)
            .await;
        let mut file = Remote::file(id, name, "e1", id.as_bytes());
        file.parent = parent;
        sync.sync_item(&file.item()).await.unwrap();
    }
    sync.config.sync_dir.join("Dir")
}

struct Setup {
    _temp: tempfile::TempDir,
    server: MockServer,
    sync: SyncEngine,
    doc: PathBuf,
}

/// An engine that has synced `doc.txt` ("old", revision e1).
async fn setup() -> Setup {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let doc = synced_doc(&sync, &server).await;
    Setup {
        _temp: temp,
        server,
        sync,
        doc,
    }
}

#[tokio::test]
async fn a_renamed_file_keeps_its_item() {
    let watched = Watched::start().await;
    accept_moves(&watched.server).await;
    fs::rename(watched.path("doc.txt"), watched.path("new.txt")).unwrap();

    received(&watched.server, PATCH_DOC).await;
    watched.settle("done").await;
    assert_eq!(watched.sent().await, [PATCH_DOC]);
    assert_eq!(
        moves(&watched.server).await,
        [sent_move("new.txt", "root", "e1")]
    );
    let row = row(&watched.sync, "doc").await;
    assert_eq!(row.local_path, watched.path("new.txt"));
    assert_eq!(row.name, "new.txt");
    assert_eq!(row.etag.as_deref(), Some("moved"));
}

#[tokio::test]
async fn an_unsent_edit_travels_with_its_renamed_file() {
    let watched = Watched::start().await;
    accept_moves(&watched.server).await;
    fs::write(watched.path("doc.txt"), b"edited").unwrap();
    fs::rename(watched.path("doc.txt"), watched.path("new.txt")).unwrap();

    let upload = "/me/drive/items/root:/new.txt:/content";
    received(&watched.server, &format!("PUT {upload}")).await;
    watched.settle("done").await;
    assert_eq!(
        watched.sent().await,
        [PATCH_DOC.to_string(), format!("PUT {upload}")]
    );
    let requests = watched.server.received_requests().await.unwrap();
    let upload = requests.iter().find(|r| r.url.path() == upload).unwrap();
    assert_eq!(upload.body, b"edited");
    assert_eq!(upload.headers["if-match"], "moved");
}

#[tokio::test]
async fn a_file_moved_into_a_new_folder_keeps_its_item() {
    let watched = Watched::start().await;
    accept_moves(&watched.server).await;
    fs::create_dir(watched.path("New")).unwrap();
    // The watch on the new folder has to be up to report both ends.
    tokio::time::sleep(Duration::from_millis(200)).await;
    fs::rename(watched.path("doc.txt"), watched.path("New/doc.txt")).unwrap();

    received(&watched.server, PATCH_DOC).await;
    watched.settle("done").await;
    assert_eq!(
        watched.sent().await,
        ["POST /me/drive/items/root/children", PATCH_DOC]
    );
    assert_eq!(
        moves(&watched.server).await,
        [sent_move("doc.txt", "New", "e1")]
    );
}

#[tokio::test]
async fn an_app_that_saves_by_renaming_does_not_move_the_original() {
    let watched = Watched::start().await;
    accept_moves(&watched.server).await;
    let doc = watched.path("doc.txt");
    fs::write(watched.path("doc.new"), b"saved").unwrap();
    fs::rename(&doc, watched.path("doc.txt~")).unwrap();
    fs::rename(watched.path("doc.new"), &doc).unwrap();

    received(
        &watched.server,
        "PUT /me/drive/items/root:/doc.txt:/content",
    )
    .await;
    watched.settle("done").await;
    let sent = watched.sent().await;
    assert!(!sent.iter().any(|m| m.starts_with("PATCH")), "{sent:?}");
    assert!(!sent.iter().any(|m| m.starts_with("DELETE")), "{sent:?}");
    assert_eq!(row(&watched.sync, "doc").await.local_path, doc);
}

#[tokio::test]
async fn a_renamed_folder_moves_once_with_everything_waiting_inside() {
    let watched = Watched::start().await;
    accept_moves(&watched.server).await;
    let sync = &watched.sync;
    let dir = synced_tree(sync, &watched.server).await;
    watched.settle("ready-tree").await;
    let new = watched.path("New");

    fs::write(dir.join("a.txt"), b"edited").unwrap();
    fs::write(dir.join("added.txt"), b"added").unwrap();
    fs::remove_file(dir.join("Sub/b.txt")).unwrap();
    fs::rename(&dir, &new).unwrap();

    received(&watched.server, "DELETE /me/drive/items/b").await;
    watched.settle("done").await;
    assert_eq!(
        watched.sent().await,
        [
            "PATCH /me/drive/items/dir",
            "PUT /me/drive/items/dir:/a.txt:/content",
            "PUT /me/drive/items/dir:/added.txt:/content",
            "DELETE /me/drive/items/b",
        ]
    );
    assert_eq!(row(sync, "sub").await.local_path, new.join("Sub"));
}

#[tokio::test]
async fn a_file_moved_out_of_a_renamed_folder_keeps_its_item() {
    let watched = Watched::start().await;
    accept_moves(&watched.server).await;
    let dir = synced_tree(&watched.sync, &watched.server).await;
    watched.settle("ready-tree").await;

    fs::rename(&dir, watched.path("New")).unwrap();
    // The folder's new watch has to be up to report the second rename.
    tokio::time::sleep(Duration::from_millis(200)).await;
    fs::rename(watched.path("New/a.txt"), watched.path("z.txt")).unwrap();

    received(&watched.server, "PATCH /me/drive/items/a").await;
    watched.settle("done").await;
    assert_eq!(
        watched.sent().await,
        ["PATCH /me/drive/items/dir", "PATCH /me/drive/items/a"]
    );
}

#[tokio::test]
async fn the_engines_own_moves_are_not_sent_back() {
    let watched = Watched::start().await;
    accept_moves(&watched.server).await;
    let sync = &watched.sync;
    synced_tree(sync, &watched.server).await;
    let doc = Remote::file("doc", "theirs.txt", "e2", b"old").item();
    sync.handle_delta(vec![folder("dir", "Theirs", ""), doc])
        .await
        .unwrap();
    assert!(watched.path("Theirs/Sub/b.txt").exists());
    assert!(watched.path("theirs.txt").exists());
    watched.settle("done").await;
    let sent = watched.sent().await;
    assert!(sent.is_empty(), "{sent:?}");
}

/// The item as OneDrive has it now, for a move refused with 412.
async fn newer(server: &MockServer, current: DriveItem) {
    Mock::given(method("PATCH"))
        .and(header("If-Match", "e1"))
        .respond_with(ResponseTemplate::new(412))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/me/drive/items/doc"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": current.id, "name": current.name, "eTag": current.e_tag,
            "file": {"hashes": {"quickXorHash": current.quick_xor_hash()}},
            "parentReference": {"id": "root", "path": "/drive/root:"},
        })))
        .mount(server)
        .await;
}

#[tokio::test]
async fn new_remote_content_moves_along_and_is_still_downloaded() {
    let Setup {
        server, sync, doc, ..
    } = &setup().await;
    fresh_drive(server).await;
    newer(
        server,
        Remote::file("doc", "doc.txt", "e2", b"theirs").item(),
    )
    .await;
    Mock::given(method("PATCH"))
        .and(header("If-Match", "e2"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                serde_json::to_value(json!({
                    "id": "doc", "name": "new.txt", "eTag": "e3",
                    "file": {"hashes": {
                        "quickXorHash": crate::quickxor::QuickXorHash::hash(b"theirs"),
                    }},
                }))
                .unwrap(),
            ),
        )
        .expect(1)
        .mount(server)
        .await;
    let new = doc.with_file_name("new.txt");

    assert!(rename(sync, doc, &new).await.waiting().is_empty());

    // The row must not claim the revision whose content was never seen.
    let moved = row(sync, "doc").await;
    assert_eq!(moved.local_path, new);
    assert_eq!(moved.etag.as_deref(), Some("e1"));
    assert_eq!(mutations(server).await, [PATCH_DOC, PATCH_DOC]);

    serve(server, "doc", b"theirs").await;
    sync.sync_item(&Remote::file("doc", "new.txt", "e3", b"theirs").item())
        .await
        .unwrap();
    assert_eq!(fs::read(&new).unwrap(), b"theirs");
    assert!(conflict_copies(&sync.config.sync_dir).await.is_empty());
}

#[tokio::test]
async fn a_move_made_on_onedrive_wins_and_the_local_file_is_sent_as_new() {
    let Setup {
        server, sync, doc, ..
    } = &setup().await;
    fresh_drive(server).await;
    newer(
        server,
        Remote::file("doc", "theirs.txt", "e2", b"old").item(),
    )
    .await;
    accept_changes(server).await;

    rename(sync, doc, &doc.with_file_name("mine.txt")).await;

    assert_eq!(
        mutations(server).await,
        [PATCH_DOC, "PUT /me/drive/items/root:/mine.txt:/content"]
    );
    assert_eq!(row(sync, "doc").await.local_path, *doc);
}

#[tokio::test]
async fn a_move_whose_answer_was_lost_is_recognised() {
    let Setup {
        server, sync, doc, ..
    } = &setup().await;
    fresh_drive(server).await;
    newer(server, Remote::file("doc", "new.txt", "e2", b"old").item()).await;
    let new = doc.with_file_name("new.txt");

    rename(sync, doc, &new).await;

    assert_eq!(mutations(server).await, [PATCH_DOC]);
    let moved = row(sync, "doc").await;
    assert_eq!(moved.local_path, new);
    assert_eq!(moved.etag.as_deref(), Some("e2"));
}

#[tokio::test]
async fn a_name_taken_on_onedrive_loses_neither_file() {
    let Setup {
        server, sync, doc, ..
    } = &setup().await;
    fresh_drive(server).await;
    for verb in ["PATCH", "PUT"] {
        Mock::given(method(verb))
            .respond_with(ResponseTemplate::new(409))
            .expect(1)
            .mount(server)
            .await;
    }
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "root"})))
        .mount(server)
        .await;
    fs::write(doc, b"mine").unwrap();
    let new = doc.with_file_name("new.txt");

    assert!(rename(sync, doc, &new).await.waiting().is_empty());
    assert_eq!(fs::read(&new).unwrap(), b"mine");

    // The delta that brings the other file keeps both.
    serve(server, "other", b"theirs").await;
    sync.sync_item(&Remote::file("other", "new.txt", "o1", b"theirs").item())
        .await
        .unwrap();
    assert_eq!(fs::read(&new).unwrap(), b"theirs");
    let copies = conflict_copies(&sync.config.sync_dir).await;
    assert_eq!(copies.len(), 1);
    assert_eq!(copies[0].1, b"mine");
}

#[tokio::test]
async fn a_failed_folder_move_holds_its_contents_and_is_retried() {
    let Setup { server, sync, .. } = &setup().await;
    let dir = synced_tree(sync, server).await;
    let new = dir.with_file_name("New");
    fresh_drive(server).await;
    Mock::given(method("PATCH"))
        .respond_with(ResponseTemplate::new(403))
        .mount(server)
        .await;

    fs::rename(&dir, &new).unwrap();
    fs::write(new.join("a.txt"), b"edited").unwrap();
    let now = Instant::now();
    let mut changes = LocalChanges::default();
    changes.defer(renamed(&dir, &new), now);
    changes.queue(new.join("a.txt"), now);
    for _ in 0..2 {
        sync.send_local_changes(&mut changes, now).await;
    }
    // Sending the file first would create a second folder.
    assert_eq!(mutations(server).await, ["PATCH /me/drive/items/dir"]);
    assert!(matches!(
        row(sync, "dir").await.sync_state,
        SyncState::Error(_)
    ));

    fresh_drive(server).await;
    accept_moves(server).await;
    // The second pass looks at the file the move queued again, and sends nothing.
    for hours in [1, 2] {
        let later = now + Duration::from_secs(hours * 3600);
        sync.send_local_changes(&mut changes, later).await;
    }
    assert!(changes.waiting().is_empty());
    assert_eq!(
        mutations(server).await,
        [
            "PATCH /me/drive/items/dir",
            "PUT /me/drive/items/dir:/a.txt:/content"
        ]
    );
    assert_eq!(row(sync, "dir").await.sync_state, SyncState::Synced);
}

#[tokio::test]
async fn an_edit_nothing_reported_is_found_when_its_folder_moves() {
    let Setup { server, sync, .. } = &setup().await;
    let dir = synced_tree(sync, server).await;
    fresh_drive(server).await;
    accept_moves(server).await;
    fs::write(dir.join("Sub/b.txt"), b"edited").unwrap();
    set_mtime(&dir.join("Sub/b.txt"), 1_500_000_000).await;
    let new = dir.with_file_name("New");

    let mut changes = rename(sync, &dir, &new).await;
    assert_eq!(
        changes.waiting(),
        [(new.join("Sub/b.txt").as_path(), 0)],
        "unchanged files are not read"
    );
    sync.send_local_changes(&mut changes, Instant::now()).await;
    assert_eq!(
        mutations(server).await,
        [
            "PATCH /me/drive/items/dir",
            "PUT /me/drive/items/sub:/b.txt:/content"
        ]
    );
}

#[tokio::test]
async fn an_upload_that_fails_after_the_move_is_marked_and_retried() {
    let Setup {
        server, sync, doc, ..
    } = &setup().await;
    fresh_drive(server).await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(403))
        .up_to_n_times(1)
        .mount(server)
        .await;
    accept_moves(server).await;
    fs::write(doc, b"edited").unwrap();

    let mut changes = rename(sync, doc, &doc.with_file_name("new.txt")).await;
    assert!(matches!(
        row(sync, "doc").await.sync_state,
        SyncState::Error(_)
    ));

    let later = Instant::now() + Duration::from_secs(3600);
    sync.send_local_changes(&mut changes, later).await;
    let upload = "PUT /me/drive/items/root:/new.txt:/content";
    assert_eq!(mutations(server).await, [PATCH_DOC, upload, upload]);
    assert!(changes.waiting().is_empty());
}

#[tokio::test]
async fn a_folder_that_cannot_move_is_sent_as_new_with_its_contents() {
    let Setup { server, sync, .. } = &setup().await;
    let dir = synced_tree(sync, server).await;
    fresh_drive(server).await;
    Mock::given(method("PATCH"))
        .respond_with(ResponseTemplate::new(409))
        .mount(server)
        .await;
    accept_changes(server).await;
    let new = dir.with_file_name("New");

    let mut changes = rename(sync, &dir, &new).await;
    for _ in 0..3 {
        sync.send_local_changes(&mut changes, Instant::now()).await;
    }

    assert!(changes.waiting().is_empty());
    let sent = mutations(server).await;
    assert!(sent.contains(&"PUT /me/drive/items/New:/a.txt:/content".into()));
    assert!(sent.contains(&"PUT /me/drive/items/Sub:/b.txt:/content".into()));
    assert!(!sent.iter().any(|m| m.starts_with("DELETE")), "{sent:?}");
    assert_eq!(names(&new).await, ["Sub", "a.txt"]);
}

#[tokio::test]
async fn a_folder_renamed_over_a_tracked_one_still_sends_its_contents() {
    let Setup { server, sync, .. } = &setup().await;
    let dir = synced_tree(sync, server).await;
    sync.sync_item(&folder("empty", "Empty", "")).await.unwrap();
    server.reset().await;
    accept_moves(server).await;

    // Replaces the empty folder, whose item is still on OneDrive.
    let mut changes = rename(sync, &dir, &dir.with_file_name("Empty")).await;
    drain(sync, &mut changes).await;

    // The files keep their items, and the old folders go once they are empty.
    let mut sent = mutations(server).await;
    sent.sort();
    assert_eq!(
        sent,
        [
            "DELETE /me/drive/items/dir",
            "DELETE /me/drive/items/sub",
            "PATCH /me/drive/items/a",
            "PATCH /me/drive/items/b",
            "POST /me/drive/items/empty/children",
        ]
    );
}

/// Send until nothing is waiting.
async fn drain(sync: &SyncEngine, changes: &mut LocalChanges) {
    for _ in 0..10 {
        sync.send_local_changes(changes, Instant::now()).await;
    }
    assert!(changes.waiting().is_empty(), "{:?}", changes.waiting());
}

fn moved_out(path: &Path) -> LocalChange {
    LocalChange {
        path: path.to_owned(),
        moved_out: true,
        ..Default::default()
    }
}

#[tokio::test]
async fn a_folder_moved_out_is_deleted_item_by_item() {
    let Setup { server, sync, .. } = &setup().await;
    let dir = synced_tree(sync, server).await;
    server.reset().await;
    accept_moves(server).await;
    fs::rename(&dir, dir.parent().unwrap().with_file_name("Outside")).unwrap();

    let mut changes = LocalChanges::default();
    changes.defer(moved_out(&dir), Instant::now());
    drain(sync, &mut changes).await;

    assert_eq!(
        mutations(server).await,
        [
            "DELETE /me/drive/items/a",
            "DELETE /me/drive/items/b",
            "DELETE /me/drive/items/sub",
            "DELETE /me/drive/items/dir",
        ]
    );
    let requests = server.received_requests().await.unwrap();
    let revisions = requests
        .iter()
        .filter(|r| r.headers.contains_key("if-match"));
    assert_eq!(revisions.count(), 2, "both files, against their revision");
}

#[tokio::test]
async fn a_newer_revision_survives_moving_the_file_out() {
    let Setup {
        server, sync, doc, ..
    } = &setup().await;
    server.reset().await;
    Mock::given(method("DELETE"))
        .and(header("If-Match", "e1"))
        .respond_with(ResponseTemplate::new(412))
        .expect(1)
        .mount(server)
        .await;
    fs::remove_file(doc).unwrap();
    let mut changes = LocalChanges::default();
    changes.defer(moved_out(doc), Instant::now());
    drain(sync, &mut changes).await;

    serve(server, "doc", b"theirs").await;
    sync.sync_item(&Remote::file("doc", "doc.txt", "e2", b"theirs").item())
        .await
        .unwrap();
    assert_eq!(fs::read(doc).unwrap(), b"theirs");
}

/// The watch on a folder made a moment earlier may not be up, and then nothing
/// says that the file went there.
#[tokio::test]
async fn a_file_moved_into_a_folder_too_new_to_watch_keeps_its_item() {
    let Setup {
        server, sync, doc, ..
    } = &setup().await;
    server.reset().await;
    accept_moves(server).await;
    let deep = doc.with_file_name("New").join("Deep");
    fs::create_dir_all(&deep).unwrap();
    fs::rename(doc, deep.join("renamed.txt")).unwrap();

    let now = Instant::now();
    let mut changes = LocalChanges::default();
    changes.queue(doc.with_file_name("New"), now);
    changes.defer(moved_out(doc), now);
    drain(sync, &mut changes).await;

    assert_eq!(
        mutations(server).await,
        [
            "POST /me/drive/items/root/children",
            "POST /me/drive/items/New/children",
            PATCH_DOC,
        ]
    );
}

#[tokio::test]
async fn a_deletion_waits_for_a_move_that_has_not_succeeded() {
    let Setup { server, sync, .. } = &setup().await;
    let dir = synced_tree(sync, server).await;
    fresh_drive(server).await;
    Mock::given(method("PATCH"))
        .respond_with(ResponseTemplate::new(403))
        .up_to_n_times(1)
        .mount(server)
        .await;
    accept_moves(server).await;
    // One file is kept in a new folder, the rest is moved out.
    let new = dir.with_file_name("New");
    fs::create_dir(&new).unwrap();
    fs::rename(dir.join("a.txt"), new.join("a.txt")).unwrap();
    fs::rename(&dir, dir.parent().unwrap().with_file_name("Outside")).unwrap();

    let now = Instant::now();
    let mut changes = LocalChanges::default();
    changes.queue(new, now);
    changes.defer(moved_out(&dir), now);
    for _ in 0..5 {
        sync.send_local_changes(&mut changes, now).await;
    }
    let create = "POST /me/drive/items/root/children";
    let keep = "PATCH /me/drive/items/a";
    assert_eq!(mutations(server).await, [create, keep]);

    for _ in 0..5 {
        let later = now + Duration::from_secs(3600);
        sync.send_local_changes(&mut changes, later).await;
    }
    assert!(changes.waiting().is_empty());
    assert_eq!(
        mutations(server).await,
        [
            create,
            keep,
            keep,
            "DELETE /me/drive/items/b",
            "DELETE /me/drive/items/sub",
            "DELETE /me/drive/items/dir",
        ]
    );
}

#[tokio::test]
async fn a_new_folder_and_a_move_into_it_at_once_never_delete() {
    let watched = Watched::start().await;
    accept_moves(&watched.server).await;
    fs::create_dir(watched.path("New")).unwrap();
    fs::rename(watched.path("doc.txt"), watched.path("New/doc.txt")).unwrap();

    received(&watched.server, PATCH_DOC).await;
    watched.settle("done").await;
    assert_eq!(
        watched.sent().await,
        ["POST /me/drive/items/root/children", PATCH_DOC]
    );
}

#[tokio::test]
async fn a_file_renamed_and_then_moved_out_or_deleted_is_deleted() {
    for deleted in [false, true] {
        let watched = Watched::start().await;
        accept_moves(&watched.server).await;
        let renamed = watched.path("new.txt");
        fs::rename(watched.path("doc.txt"), &renamed).unwrap();
        if deleted {
            fs::remove_file(renamed).unwrap();
        } else {
            fs::rename(renamed, watched.temp.path().join("new.txt")).unwrap();
        }
        received(&watched.server, "DELETE /me/drive/items/doc").await;
        watched.settle("done").await;
        assert_eq!(watched.sent().await, ["DELETE /me/drive/items/doc"]);
    }
}

#[tokio::test]
async fn a_file_renamed_over_another_is_deleted_once_its_content_is_sent() {
    let Setup {
        server, sync, doc, ..
    } = &setup().await;
    serve(server, "b", b"b").await;
    sync.sync_item(&Remote::file("b", "b.txt", "b1", b"b").item())
        .await
        .unwrap();
    fresh_drive(server).await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(403))
        .up_to_n_times(1)
        .mount(server)
        .await;
    accept_moves(server).await;
    let upload = "PUT /me/drive/items/root:/b.txt:/content";

    let mut changes = rename(sync, doc, &doc.with_file_name("b.txt")).await;
    sync.send_local_changes(&mut changes, Instant::now()).await;
    assert_eq!(mutations(server).await, [upload]);

    let later = Instant::now() + Duration::from_secs(3600);
    sync.send_local_changes(&mut changes, later).await;
    sync.send_local_changes(&mut changes, later).await;
    assert!(changes.waiting().is_empty());
    assert_eq!(
        mutations(server).await,
        [upload, upload, "DELETE /me/drive/items/doc"]
    );
}

#[tokio::test]
async fn a_rename_to_an_excluded_or_vanished_name_sends_nothing() {
    let mut setup = setup().await;
    Arc::make_mut(&mut setup.sync.config).excluded_patterns = vec!["*.bak".into()];
    let Setup {
        server, sync, doc, ..
    } = &setup;
    fresh_drive(server).await;
    let backup = doc.with_file_name("doc.bak");
    rename(sync, doc, &backup).await;
    send_rename(sync, doc, &doc.with_file_name("vanished")).await;
    assert!(server.received_requests().await.unwrap().is_empty());
    assert_eq!(row(sync, "doc").await.local_path, *doc);
}
