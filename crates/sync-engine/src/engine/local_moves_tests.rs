//! A rename or move on OneDrive must carry the local copy along, never leave a
//! stray clean copy behind, and never replace a file that is already there.
//! Crash points are tested by building the state each step would leave and
//! replaying the same delta.
use super::{
    local_content_tests::{
        conflict_copies, content_requests, deleted, folder, full_sync_engine, local_only_paths,
        names, Remote,
    },
    SyncEngine,
};
use graph_client::DriveItem;
use std::{
    path::{Path, PathBuf},
    sync::{atomic::Ordering, Arc},
};
use wiremock::{
    matchers::{method, path},
    Mock, MockServer, ResponseTemplate,
};

async fn serve_all(server: &MockServer, files: &[(&str, &[u8])]) {
    server.reset().await;
    for (id, body) in files {
        Mock::given(method("GET"))
            .and(path(format!("/me/drive/items/{id}/content")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body.to_vec()))
            .mount(server)
            .await;
    }
}

fn file_in<'a>(
    id: &'a str,
    name: &'a str,
    parent: &'a str,
    etag: &'a str,
    content: &'a [u8],
) -> DriveItem {
    let mut remote = Remote::file(id, name, etag, content);
    remote.parent = parent;
    remote.ctag = Some("c1");
    remote.item()
}

async fn row_path(sync: &SyncEngine, id: &str) -> Option<PathBuf> {
    sync.db
        .get_item_by_id(id)
        .await
        .unwrap()
        .map(|row| row.local_path)
}

/// `doc.txt` synced from OneDrive, ready to be renamed there.
async fn synced(server: &MockServer, sync: &SyncEngine) -> PathBuf {
    serve_all(server, &[("doc", b"v1")]).await;
    sync.sync_item(&file_in("doc", "doc.txt", "", "e1", b"v1"))
        .await
        .unwrap();
    sync.config.sync_dir.join("doc.txt")
}

#[tokio::test]
async fn a_renamed_file_moves_its_local_copy() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    synced(&server, &sync).await;

    sync.sync_item(&file_in("doc", "renamed.txt", "", "e2", b"v1"))
        .await
        .unwrap();

    let root = &sync.config.sync_dir;
    assert_eq!(names(root).await, ["renamed.txt"]);
    assert_eq!(
        tokio::fs::read(root.join("renamed.txt")).await.unwrap(),
        b"v1"
    );
    assert_eq!(row_path(&sync, "doc").await, Some(root.join("renamed.txt")));
    assert_eq!(content_requests(&server).await, 1);
}

#[tokio::test]
async fn a_renamed_file_keeps_its_unsent_edit_pending() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let old = synced(&server, &sync).await;
    tokio::fs::write(&old, b"mine").await.unwrap();

    sync.sync_item(&file_in("doc", "renamed.txt", "", "e2", b"v1"))
        .await
        .unwrap();

    let root = &sync.config.sync_dir;
    assert_eq!(names(root).await, ["renamed.txt"]);
    assert_eq!(
        tokio::fs::read(root.join("renamed.txt")).await.unwrap(),
        b"mine"
    );

    // Still unsent: the next content change keeps it as a conflict copy.
    serve_all(&server, &[("doc", b"v3")]).await;
    sync.sync_item(&file_in("doc", "renamed.txt", "", "e3", b"v3"))
        .await
        .unwrap();
    assert_eq!(
        tokio::fs::read(root.join("renamed.txt")).await.unwrap(),
        b"v3"
    );
    let copies = conflict_copies(root).await;
    assert_eq!(copies.len(), 1, "{copies:?}");
    assert_eq!(copies[0].1, b"mine");
}

#[tokio::test]
async fn a_rename_onto_a_different_file_keeps_that_file_and_retires_the_old_copy() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    synced(&server, &sync).await;
    let root = &sync.config.sync_dir;
    tokio::fs::write(root.join("renamed.txt"), b"unrelated")
        .await
        .unwrap();

    sync.sync_item(&file_in("doc", "renamed.txt", "", "e2", b"v1"))
        .await
        .unwrap();

    assert_eq!(
        tokio::fs::read(root.join("renamed.txt")).await.unwrap(),
        b"v1"
    );
    let copies = conflict_copies(root).await;
    assert_eq!(copies.len(), 1, "{copies:?}");
    assert_eq!(copies[0].1, b"unrelated");
    // The old name held only what OneDrive has, so it is gone.
    assert!(!tokio::fs::try_exists(root.join("doc.txt")).await.unwrap());
    assert_eq!(row_path(&sync, "doc").await, Some(root.join("renamed.txt")));
}

#[tokio::test]
async fn an_edited_old_copy_is_kept_when_the_new_name_is_taken() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let old = synced(&server, &sync).await;
    let root = &sync.config.sync_dir;
    tokio::fs::write(root.join("renamed.txt"), b"unrelated")
        .await
        .unwrap();
    tokio::fs::write(&old, b"mine").await.unwrap();
    let mut events = sync.subscribe();

    sync.sync_item(&file_in("doc", "renamed.txt", "", "e2", b"v1"))
        .await
        .unwrap();

    assert_eq!(tokio::fs::read(&old).await.unwrap(), b"mine");
    assert_eq!(
        tokio::fs::read(root.join("renamed.txt")).await.unwrap(),
        b"v1"
    );
    assert!(local_only_paths(&mut events).contains(&old));
    let copies = conflict_copies(root).await;
    assert_eq!(copies.len(), 1);
    assert_eq!(copies[0].1, b"unrelated");
}

#[tokio::test]
async fn a_file_moved_between_folders_follows_and_creates_missing_parents() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    serve_all(&server, &[("doc", b"v1")]).await;
    sync.handle_delta(vec![
        folder("a", "a", ""),
        folder("b", "b", ""),
        file_in("doc", "doc.txt", "a", "e1", b"v1"),
    ])
    .await
    .unwrap();
    let root = &sync.config.sync_dir;

    sync.sync_item(&file_in("doc", "doc.txt", "b", "e2", b"v1"))
        .await
        .unwrap();
    assert_eq!(
        tokio::fs::read(root.join("b/doc.txt")).await.unwrap(),
        b"v1"
    );
    assert!(names(&root.join("a")).await.is_empty());

    // The destination folder is not here yet, e.g. its own entry comes later.
    sync.sync_item(&file_in("doc", "doc.txt", "c/deep", "e3", b"v1"))
        .await
        .unwrap();
    assert_eq!(
        tokio::fs::read(root.join("c/deep/doc.txt")).await.unwrap(),
        b"v1"
    );
    assert!(names(&root.join("b")).await.is_empty());
    assert_eq!(
        row_path(&sync, "doc").await,
        Some(root.join("c/deep/doc.txt"))
    );
}

#[tokio::test]
async fn a_case_only_rename_moves_the_file() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    synced(&server, &sync).await;

    sync.sync_item(&file_in("doc", "Doc.txt", "", "e2", b"v1"))
        .await
        .unwrap();

    assert_eq!(names(&sync.config.sync_dir).await, ["Doc.txt"]);
    assert_eq!(
        row_path(&sync, "doc").await,
        Some(sync.config.sync_dir.join("Doc.txt"))
    );
}

#[tokio::test]
async fn a_file_renamed_and_changed_at_once_is_replaced_at_the_new_name() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    synced(&server, &sync).await;
    serve_all(&server, &[("doc", b"v2")]).await;

    sync.sync_item(&file_in("doc", "renamed.txt", "", "e2", b"v2"))
        .await
        .unwrap();

    let root = &sync.config.sync_dir;
    assert_eq!(names(root).await, ["renamed.txt"]);
    assert_eq!(
        tokio::fs::read(root.join("renamed.txt")).await.unwrap(),
        b"v2"
    );
}

#[tokio::test]
async fn replaying_a_file_move_converges_from_every_crash_point() {
    let remote = || file_in("doc", "renamed.txt", "", "e2", b"v1");

    // 1. The file was renamed, the row still names the old path.
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let old = synced(&server, &sync).await;
    let root = sync.config.sync_dir.clone();
    tokio::fs::rename(&old, root.join("renamed.txt"))
        .await
        .unwrap();
    sync.sync_item(&remote()).await.unwrap();
    assert_eq!(names(&root).await, ["renamed.txt"]);
    assert_eq!(row_path(&sync, "doc").await, Some(root.join("renamed.txt")));
    assert!(conflict_copies(&root).await.is_empty());

    // 2. Same, with an unsent edit that travelled before the crash.
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let old = synced(&server, &sync).await;
    let root = sync.config.sync_dir.clone();
    tokio::fs::write(&old, b"mine").await.unwrap();
    tokio::fs::rename(&old, root.join("renamed.txt"))
        .await
        .unwrap();
    sync.sync_item(&remote()).await.unwrap();
    // Not downloaded over: the edit is kept, in place or as a conflict copy.
    let kept = tokio::fs::read(root.join("renamed.txt")).await.unwrap();
    let copies = conflict_copies(&root).await;
    assert!(kept == b"mine" || copies.iter().any(|(_, bytes)| bytes == b"mine"));

    // 3. The row already moved; nothing else happened.
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let old = synced(&server, &sync).await;
    let root = sync.config.sync_dir.clone();
    tokio::fs::rename(&old, root.join("renamed.txt"))
        .await
        .unwrap();
    sync.db
        .move_item_path("doc", &root.join("renamed.txt"), "renamed.txt")
        .await
        .unwrap();
    sync.sync_item(&remote()).await.unwrap();
    assert_eq!(names(&root).await, ["renamed.txt"]);
    assert_eq!(content_requests(&server).await, 1);

    // 4. Both names exist: the new one was written, the old one not yet removed.
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    synced(&server, &sync).await;
    let root = sync.config.sync_dir.clone();
    tokio::fs::write(root.join("renamed.txt"), b"v1")
        .await
        .unwrap();
    sync.sync_item(&remote()).await.unwrap();
    assert_eq!(names(&root).await, ["renamed.txt"]);
    assert_eq!(row_path(&sync, "doc").await, Some(root.join("renamed.txt")));
    // A second replay changes nothing.
    sync.sync_item(&remote()).await.unwrap();
    assert_eq!(names(&root).await, ["renamed.txt"]);
}

async fn synced_tree(server: &MockServer, sync: &SyncEngine) {
    serve_all(
        server,
        &[("clean", b"c1"), ("deep", b"c2"), ("edited", b"c3")],
    )
    .await;
    sync.handle_delta(vec![
        folder("dir", "dir", ""),
        folder("sub", "sub", "dir"),
        file_in("clean", "clean.txt", "dir", "e1", b"c1"),
        file_in("deep", "deep.txt", "dir/sub", "e1", b"c2"),
        file_in("edited", "edited.txt", "dir", "e1", b"c3"),
    ])
    .await
    .unwrap();
    let dir = sync.config.sync_dir.join("dir");
    tokio::fs::write(dir.join("edited.txt"), b"my edit")
        .await
        .unwrap();
    tokio::fs::write(dir.join("new.txt"), b"untracked")
        .await
        .unwrap();
}

async fn assert_tree_at(sync: &SyncEngine, dir: &Path, edited_tracked: bool) {
    assert_eq!(
        names(dir).await,
        ["clean.txt", "edited.txt", "new.txt", "sub"]
    );
    assert_eq!(tokio::fs::read(dir.join("clean.txt")).await.unwrap(), b"c1");
    assert_eq!(
        tokio::fs::read(dir.join("edited.txt")).await.unwrap(),
        b"my edit"
    );
    assert_eq!(
        tokio::fs::read(dir.join("new.txt")).await.unwrap(),
        b"untracked"
    );
    assert_eq!(
        tokio::fs::read(dir.join("sub/deep.txt")).await.unwrap(),
        b"c2"
    );
    assert_eq!(row_path(sync, "dir").await, Some(dir.to_path_buf()));
    assert_eq!(row_path(sync, "sub").await, Some(dir.join("sub")));
    assert_eq!(row_path(sync, "clean").await, Some(dir.join("clean.txt")));
    assert_eq!(row_path(sync, "deep").await, Some(dir.join("sub/deep.txt")));
    // After a crash the edited file cannot be told from an unrelated one, so
    // its row may have been dropped: it is then simply untracked, still there.
    if edited_tracked {
        assert_eq!(row_path(sync, "edited").await, Some(dir.join("edited.txt")));
    }
}

#[tokio::test]
async fn a_renamed_folder_takes_its_children_with_it() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    synced_tree(&server, &sync).await;

    sync.handle_delta(vec![folder("dir", "renamed", "")])
        .await
        .unwrap();

    assert_eq!(names(&sync.config.sync_dir).await, ["renamed"]);
    assert_tree_at(&sync, &sync.config.sync_dir.join("renamed"), true).await;
    // The edit travelled with its folder and is still unsent.
    serve_all(&server, &[("edited", b"c4")]).await;
    sync.sync_item(&file_in("edited", "edited.txt", "renamed", "e2", b"c4"))
        .await
        .unwrap();
    let copies = conflict_copies(&sync.config.sync_dir.join("renamed")).await;
    assert_eq!(copies.len(), 1, "{copies:?}");
    assert_eq!(copies[0].1, b"my edit");
}

#[tokio::test]
async fn replaying_a_folder_rename_converges_from_every_crash_point() {
    let renamed = || vec![folder("dir", "renamed", "")];

    // The directory was renamed and no row changed.
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    synced_tree(&server, &sync).await;
    let root = sync.config.sync_dir.clone();
    tokio::fs::rename(root.join("dir"), root.join("renamed"))
        .await
        .unwrap();
    sync.handle_delta(renamed()).await.unwrap();
    assert_eq!(names(&root).await, ["renamed"]);
    assert_tree_at(&sync, &root.join("renamed"), false).await;

    // Everything finished once; a replay changes nothing.
    sync.handle_delta(renamed()).await.unwrap();
    assert_eq!(names(&root).await, ["renamed"]);
    assert_tree_at(&sync, &root.join("renamed"), false).await;
}

#[tokio::test]
async fn replaying_a_half_finished_folder_move_completes_it() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    synced_tree(&server, &sync).await;
    let root = sync.config.sync_dir.clone();
    // The crash came after one entry moved: both folders exist, rows unchanged.
    tokio::fs::create_dir(root.join("renamed")).await.unwrap();
    tokio::fs::rename(root.join("dir/clean.txt"), root.join("renamed/clean.txt"))
        .await
        .unwrap();

    sync.handle_delta(vec![folder("dir", "renamed", "")])
        .await
        .unwrap();

    assert_eq!(names(&root).await, ["renamed"]);
    assert_tree_at(&sync, &root.join("renamed"), true).await;
}

#[tokio::test]
async fn a_folder_rename_with_both_folders_present_moves_entries_without_replacing() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    synced_tree(&server, &sync).await;
    let root = sync.config.sync_dir.clone();
    // A different file already sits where `clean.txt` would land, and a
    // folder of the same name as `sub` holds a clashing file too.
    tokio::fs::create_dir_all(root.join("renamed/sub"))
        .await
        .unwrap();
    tokio::fs::write(root.join("renamed/clean.txt"), b"theirs")
        .await
        .unwrap();
    tokio::fs::write(root.join("renamed/sub/deep.txt"), b"theirs deep")
        .await
        .unwrap();

    sync.handle_delta(vec![folder("dir", "renamed", "")])
        .await
        .unwrap();

    let new = root.join("renamed");
    // Nothing was replaced.
    assert_eq!(
        tokio::fs::read(new.join("clean.txt")).await.unwrap(),
        b"theirs"
    );
    assert_eq!(
        tokio::fs::read(new.join("sub/deep.txt")).await.unwrap(),
        b"theirs deep"
    );
    // What could move did.
    assert_eq!(
        tokio::fs::read(new.join("edited.txt")).await.unwrap(),
        b"my edit"
    );
    assert_eq!(
        tokio::fs::read(new.join("new.txt")).await.unwrap(),
        b"untracked"
    );
    // What could not stays under the old folder, untracked.
    let old = root.join("dir");
    assert_eq!(tokio::fs::read(old.join("clean.txt")).await.unwrap(), b"c1");
    assert_eq!(
        tokio::fs::read(old.join("sub/deep.txt")).await.unwrap(),
        b"c2"
    );
    assert!(sync.db.get_item_by_id("clean").await.unwrap().is_none());
    assert!(sync.db.get_item_by_id("deep").await.unwrap().is_none());
    assert_eq!(
        row_path(&sync, "edited").await,
        Some(new.join("edited.txt"))
    );
    assert_eq!(row_path(&sync, "dir").await, Some(new));
}

#[tokio::test]
async fn glob_characters_in_folder_names_do_not_reach_siblings_when_moving() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    serve_all(&server, &[("in-star", b"1"), ("in-sibling", b"2")]).await;
    sync.handle_delta(vec![
        folder("star", "a*", ""),
        folder("sibling", "abc", ""),
        folder("bracket", "a[b]", ""),
        file_in("in-star", "f.txt", "a*", "e1", b"1"),
        file_in("in-sibling", "f.txt", "abc", "e1", b"2"),
    ])
    .await
    .unwrap();

    sync.handle_delta(vec![folder("star", "z*", "")])
        .await
        .unwrap();

    let root = &sync.config.sync_dir;
    assert_eq!(names(root).await, ["a[b]", "abc", "z*"]);
    assert_eq!(
        row_path(&sync, "in-star").await,
        Some(root.join("z*/f.txt"))
    );
    assert_eq!(
        row_path(&sync, "in-sibling").await,
        Some(root.join("abc/f.txt"))
    );
    assert_eq!(tokio::fs::read(root.join("abc/f.txt")).await.unwrap(), b"2");
}

fn selecting(sync: &mut SyncEngine, folders: &[&str]) {
    Arc::make_mut(&mut sync.config).sync_folders =
        folders.iter().map(ToString::to_string).collect();
}

#[tokio::test]
async fn moving_out_of_the_selection_keeps_edited_files_and_removes_clean_ones() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let mut sync = full_sync_engine(temp.path(), &server.uri());
    selecting(&mut sync, &["keep"]);
    serve_all(
        &server,
        &[("clean", b"c1"), ("edited", b"c2"), ("deep", b"c3")],
    )
    .await;
    sync.handle_delta(vec![
        folder("keep", "keep", ""),
        folder("tree", "tree", "keep"),
        file_in("clean", "clean.txt", "keep", "e1", b"c1"),
        file_in("edited", "edited.txt", "keep", "e1", b"c2"),
        file_in("deep", "deep.txt", "keep/tree", "e1", b"c3"),
    ])
    .await
    .unwrap();
    let keep = sync.config.sync_dir.join("keep");
    tokio::fs::write(keep.join("edited.txt"), b"my edit")
        .await
        .unwrap();
    let mut events = sync.subscribe();

    sync.handle_delta(vec![
        file_in("clean", "clean.txt", "elsewhere", "e2", b"c1"),
        file_in("edited", "edited.txt", "elsewhere", "e2", b"c2"),
        folder("tree", "tree", "elsewhere"),
    ])
    .await
    .unwrap();

    assert_eq!(names(&keep).await, ["edited.txt"]);
    assert_eq!(
        tokio::fs::read(keep.join("edited.txt")).await.unwrap(),
        b"my edit"
    );
    assert_eq!(local_only_paths(&mut events), [keep.join("edited.txt")]);
    for id in ["clean", "edited", "tree", "deep"] {
        assert!(sync.db.get_item_by_id(id).await.unwrap().is_none(), "{id}");
    }
}

#[tokio::test]
async fn an_item_moved_out_and_back_within_one_delta_is_left_alone() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let mut sync = full_sync_engine(temp.path(), &server.uri());
    selecting(&mut sync, &["keep"]);
    serve_all(&server, &[("doc", b"v1")]).await;
    sync.handle_delta(vec![
        folder("keep", "keep", ""),
        file_in("doc", "doc.txt", "keep", "e1", b"v1"),
    ])
    .await
    .unwrap();
    let doc = sync.config.sync_dir.join("keep/doc.txt");

    sync.handle_delta(vec![
        file_in("doc", "doc.txt", "elsewhere", "e2", b"v1"),
        file_in("doc", "doc.txt", "keep", "e3", b"v1"),
    ])
    .await
    .unwrap();

    assert_eq!(tokio::fs::read(&doc).await.unwrap(), b"v1");
    assert_eq!(row_path(&sync, "doc").await, Some(doc));
}

#[tokio::test]
async fn deleting_after_a_move_still_obeys_the_remote_delete_rule() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    synced(&server, &sync).await;
    sync.sync_item(&file_in("doc", "renamed.txt", "", "e2", b"v1"))
        .await
        .unwrap();

    sync.handle_delta(vec![deleted("doc")]).await.unwrap();

    assert!(names(&sync.config.sync_dir).await.is_empty());
}

#[tokio::test]
async fn on_demand_moves_touch_only_the_database() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    // The test engine is on-demand by default.
    let sync = super::test_support::engine(temp.path(), &server.uri());
    assert!(sync.config.on_demand);
    sync.handle_delta(vec![
        folder("dir", "dir", ""),
        file_in("doc", "doc.txt", "dir", "e1", b"v1"),
    ])
    .await
    .unwrap();

    sync.handle_delta(vec![
        folder("dir", "renamed", ""),
        file_in("doc", "doc.txt", "renamed", "e2", b"v1"),
    ])
    .await
    .unwrap();

    assert!(names(&sync.config.sync_dir).await.is_empty());
    assert_eq!(
        row_path(&sync, "doc").await,
        Some(sync.config.sync_dir.join("renamed/doc.txt"))
    );
}

#[tokio::test]
async fn a_new_folder_taking_a_renamed_folders_name_does_not_strand_its_children() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    synced_tree(&server, &sync).await;
    let root = sync.config.sync_dir.clone();

    // Graph lists the new "dir" before the old one's rename.
    sync.handle_delta(vec![
        folder("fresh", "dir", ""),
        folder("dir", "dir old", ""),
    ])
    .await
    .unwrap();

    assert_eq!(names(&root).await, ["dir", "dir old"]);
    assert!(names(&root.join("dir")).await.is_empty());
    assert_tree_at(&sync, &root.join("dir old"), true).await;
    assert_eq!(row_path(&sync, "fresh").await, Some(root.join("dir")));
    assert!(!sync.relist.load(Ordering::Relaxed));
}

#[tokio::test]
async fn a_row_is_not_pointed_at_an_unrelated_file_sitting_at_its_destination() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    synced_tree(&server, &sync).await;
    let root = sync.config.sync_dir.clone();
    // The tracked file was removed locally, and a stranger's file already
    // sits where it would land.
    tokio::fs::remove_file(root.join("dir/clean.txt"))
        .await
        .unwrap();
    tokio::fs::create_dir(root.join("renamed")).await.unwrap();
    tokio::fs::write(root.join("renamed/clean.txt"), b"unrelated")
        .await
        .unwrap();

    sync.handle_delta(vec![folder("dir", "renamed", "")])
        .await
        .unwrap();

    assert_eq!(
        tokio::fs::read(root.join("renamed/clean.txt"))
            .await
            .unwrap(),
        b"unrelated"
    );
    // Untracked, so nothing can later upload it over the remote file.
    assert!(sync.db.get_item_by_id("clean").await.unwrap().is_none());
    assert_eq!(
        row_path(&sync, "edited").await,
        Some(root.join("renamed/edited.txt"))
    );
}

#[tokio::test]
async fn swapped_folder_names_are_healed_by_a_full_listing_without_losing_an_edit() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = full_sync_engine(temp.path(), &server.uri());
    let uri = server.uri();
    serve_all(&server, &[("fa", b"a"), ("fb", b"b")]).await;
    sync.handle_delta(vec![
        folder("x", "A", ""),
        folder("y", "B", ""),
        file_in("fa", "a.txt", "A", "e1", b"a"),
        file_in("fb", "b.txt", "B", "e1", b"b"),
    ])
    .await
    .unwrap();
    let root = sync.config.sync_dir.clone();
    tokio::fs::write(root.join("A/a.txt"), b"my edit")
        .await
        .unwrap();
    sync.db
        .set_delta_link("root", &format!("{uri}/cursor1"))
        .await
        .unwrap();

    let list = |items: Vec<DriveItem>, link: &str| serde_json::json!({"value": items, "@odata.deltaLink": format!("{uri}/{link}")});
    let get = |url: &'static str, body: serde_json::Value| {
        let mock = Mock::given(method("GET"))
            .and(path(url))
            .respond_with(ResponseTemplate::new(200).set_body_json(body));
        (mock, url)
    };
    let swapped = vec![folder("x", "B", ""), folder("y", "A", "")];
    let everything = vec![
        folder("x", "B", ""),
        folder("y", "A", ""),
        file_in("fa", "a.txt", "B", "e1", b"a"),
        file_in("fb", "b.txt", "A", "e1", b"b"),
    ];
    for (mock, _) in [
        get("/me/drive/root", serde_json::json!({"id": "root"})),
        get("/cursor1", list(swapped, "cursor2")),
        get("/me/drive/items/root/delta", list(everything, "cursor3")),
        get("/cursor3", list(vec![], "cursor4")),
    ] {
        mock.mount(&server).await;
    }

    // First poll: the swap cannot be applied cleanly, so no cursor is kept.
    sync.sync_once().await.unwrap();
    assert_eq!(sync.db.get_delta_link("root").await.unwrap(), None);

    // Second poll lists everything and the file rules put each file right.
    sync.sync_once().await.unwrap();
    assert_eq!(names(&root).await, ["A", "B"]);
    assert_eq!(names(&root.join("A")).await, ["b.txt"]);
    assert_eq!(names(&root.join("B")).await, ["a.txt"]);
    assert_eq!(tokio::fs::read(root.join("A/b.txt")).await.unwrap(), b"b");
    assert_eq!(
        tokio::fs::read(root.join("B/a.txt")).await.unwrap(),
        b"my edit"
    );
    assert!(conflict_copies(&root).await.is_empty());
    assert_eq!(
        sync.db.get_delta_link("root").await.unwrap(),
        Some(format!("{uri}/cursor3"))
    );

    // Third poll uses the stored cursor.
    sync.sync_once().await.unwrap();
    let cursor_requests = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/cursor3")
        .count();
    assert_eq!(cursor_requests, 1);
    assert_eq!(
        sync.db.get_delta_link("root").await.unwrap(),
        Some(format!("{uri}/cursor4"))
    );
}
