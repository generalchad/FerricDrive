//! Replay real polling and SQLite recovery against a disposable drive.
use super::{test_support::engine, *};
use crate::db::tests::test_item;
use crate::db::PendingUpload;
use serde_json::json;
use wiremock::{
    matchers::{header, method, path},
    Mock, MockServer, ResponseTemplate,
};

async fn get(server: &MockServer, url: &str, body: serde_json::Value) {
    Mock::given(method("GET"))
        .and(path(url))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

#[tokio::test]
async fn offline_poll_preserves_cursor_then_resumes_on_the_same_endpoint() {
    // Reserve the port without listening until the real HTTP retry budget runs out.
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let uri = format!("http://{}", socket.local_addr().unwrap());
    let temp = tempfile::tempdir().unwrap();
    let mut sync = engine(temp.path(), &uri);
    Arc::make_mut(&mut sync.config).delta_poll_interval_secs = 1;
    let cursor = format!("{uri}/saved");
    sync.db.set_delta_link("root", &cursor).await.unwrap();
    let sync = Arc::new(sync);
    let mut events = sync.subscribe();
    let worker = tokio::spawn(Arc::clone(&sync).remote_watcher_loop());
    tokio::time::timeout(std::time::Duration::from_secs(90), async {
        assert!(matches!(events.recv().await.unwrap(), SyncEvent::Offline));
        assert_eq!(sync.db.get_delta_link("root").await.unwrap(), Some(cursor));
        sync.pause().await;
        let listener = socket.listen(32).unwrap().into_std().unwrap();
        let server = MockServer::builder().listener(listener).start().await;
        get(&server, "/me/drive/root", json!({"id":"root"})).await;
        let next = format!("{uri}/next");
        get(
            &server,
            "/saved",
            json!({"value":[], "@odata.deltaLink":next}),
        )
        .await;
        sync.resume().await;
        loop {
            match events.recv().await.unwrap() {
                SyncEvent::BackOnline => break,
                SyncEvent::Offline | SyncEvent::Error(_) => panic!("unexpected connectivity event"),
                _ => (),
            }
        }
        assert_eq!(sync.db.get_delta_link("root").await.unwrap(), Some(next));
        worker.abort();
        assert_eq!(sync.delta_polls(), 2);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn expired_cursor_and_incomplete_last_page_cannot_reconcile_away_local_data() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let mut sync = engine(temp.path(), &server.uri());
    Arc::make_mut(&mut sync.config).sync_folders = vec!["keep".into()];
    let file = sync.config.sync_dir.join("keep/original");
    sync.db
        .upsert_item(&test_item("original", file.to_str().unwrap()))
        .await
        .unwrap();
    sync.db
        .set_delta_link("root", &format!("{}/expired", server.uri()))
        .await
        .unwrap();
    get(&server, "/me/drive/root", json!({"id":"root"})).await;
    Mock::given(path("/expired"))
        .respond_with(
            ResponseTemplate::new(410).set_body_json(json!({"error":{"code":"resyncRequired"}})),
        )
        .expect(1)
        .mount(&server)
        .await;
    get(
        &server,
        "/me/drive/items/root/delta",
        json!({
            "value":[{"id":"original","deleted":{}}],
            "@odata.nextLink":format!("{}/last",server.uri())
        }),
    )
    .await;
    for invalid in [
        json!({"value":[]}),
        json!({"value":[], "@odata.deltaLink":"invalid"}),
        json!({"value":[], "@odata.nextLink":format!("{}/last", server.uri())}),
        json!({"@odata.deltaLink":"invalid"}),
        json!({"value":[{}],"@odata.deltaLink":"invalid"}),
    ] {
        Mock::given(path("/last"))
            .respond_with(ResponseTemplate::new(200).set_body_json(invalid))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        assert!(matches!(
            sync.sync_once()
                .await
                .unwrap_err()
                .downcast_ref::<GraphError>(),
            Some(GraphError::InvalidDelta)
        ));
        assert!(sync.db.get_delta_link("root").await.unwrap().is_none());
        assert!(sync.db.get_item_by_id("original").await.unwrap().is_some());
    }
    get(
        &server,
        "/last",
        json!({"value":[], "@odata.deltaLink":format!("{}/new",server.uri())}),
    )
    .await;
    sync.sync_once().await.unwrap();
    assert!(sync.db.get_item_by_id("original").await.unwrap().is_none());
}

#[tokio::test]
async fn large_drive_replays_after_sqlite_failure_without_skipping_a_batch() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let sync = engine(temp.path(), &server.uri());
    get(&server, "/me/drive/root", json!({"id":"root"})).await;
    for page in 0..10 {
        let start = page * 1000;
        let items: Vec<_> = (start..start + 1000)
            .map(|n| {
                json!({
                    "id":format!("id{n}"), "name":format!("file{n}"), "file":{},
                    "parentReference":{"id":"root","path":"/drive/root:"}
                })
            })
            .collect();
        let mut body = json!({"value":items});
        body[if page == 9 {
            "@odata.deltaLink"
        } else {
            "@odata.nextLink"
        }] = json!(format!("{}/page{}", server.uri(), page + 1));
        let url = if page == 0 {
            "/me/drive/items/root/delta".into()
        } else {
            format!("/page{page}")
        };
        get(&server, &url, body).await;
    }
    let conn = rusqlite::Connection::open(temp.path().join("sync.db")).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER fail_insert BEFORE INSERT ON items
        WHEN NEW.id='id600' BEGIN SELECT RAISE(ABORT,'fixture failure'); END;",
    )
    .unwrap();
    assert!(sync.sync_once().await.is_err());
    assert_eq!(
        sync.db.state_counts().await.unwrap(),
        [("cloud_only".into(), super::delta::PLACEHOLDER_BATCH as u64)]
    );
    assert!(sync.db.get_delta_link("root").await.unwrap().is_none());
    conn.execute_batch("DROP TRIGGER fail_insert").unwrap();
    drop(sync);
    let sync = engine(temp.path(), &server.uri());
    sync.sync_once().await.unwrap();
    assert_eq!(
        sync.db.state_counts().await.unwrap(),
        [("cloud_only".into(), 10_000)]
    );
    assert_eq!(
        sync.db.get_delta_link("root").await.unwrap(),
        Some(format!("{}/page10", server.uri()))
    );
}

#[tokio::test]
async fn restart_drains_large_mixed_backlog_in_bounded_passes() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let first = engine(temp.path(), &server.uri());
    const COUNT: usize = 513;
    for n in 0..COUNT {
        let id = format!("edit{n}");
        let mut item = test_item(&id, first.config.sync_dir.join(&id).to_str().unwrap());
        item.parent_id = Some("root".into());
        first.db.upsert_item(&item).await.unwrap();
        let source = first.cache_dir.as_ref().unwrap().join(&id);
        std::fs::write(&source, &id).unwrap();
        first.db.begin_edit(&id, &source).await.unwrap();
        if n % 64 != 0 {
            assert!(first.db.close_edit(&id).await.unwrap());
        }
    }
    assert_eq!(first.item_and_queue_counts().await.unwrap(), (513, 513));
    assert_eq!(first.cache_counts().await.unwrap().0, 513);
    assert!(first.db.due_uploads(COUNT).await.unwrap().is_empty());
    drop(first);
    let sync = engine(temp.path(), &server.uri());
    sync.db.restart_edits().await.unwrap();
    assert_eq!(sync.free_up_space().await, 0);
    Mock::given(method("PUT"))
        .and(header("if-match", "etag1"))
        .respond_with(|request: &wiremock::Request| {
            let id = std::str::from_utf8(&request.body).unwrap();
            assert_eq!(
                request.url.path(),
                format!("/me/drive/items/root:/{id}:/content")
            );
            ResponseTemplate::new(200).set_body_json(json!({"id":id,"eTag":"accepted"}))
        })
        .expect(504)
        .mount(&server)
        .await;
    let mut remaining = COUNT;
    while remaining > 0 {
        let _ = sync.drain_upload_queue().await;
        remaining = remaining.saturating_sub(super::uploads::BATCH);
        assert_eq!(sync.pending_uploads().await, remaining);
    }
    let _ = sync.drain_upload_queue().await;
    sync.cleanup_cache().await;
    assert!(sync.item_locks.is_empty());
    assert_eq!(sync.item_and_queue_counts().await.unwrap(), (513, 0));
    let stopped = sync.failed_uploads(0).await.unwrap();
    assert_eq!(stopped.len(), 9);
    for (id, name, _) in stopped {
        let export = temp.path().join(format!("copy{id}"));
        sync.recover_upload(id, export.clone()).await.unwrap();
        let saved = std::fs::read_to_string(export).unwrap();
        assert!(name.ends_with(&saved));
        assert_eq!(saved[4..].parse::<usize>().unwrap() % 64, 0);
    }
}

async fn queue_entry(
    engine: &SyncEngine,
    id: &str,
    attempts: u32,
    due_offset_secs: i64,
    bytes: &[u8],
) -> PendingUpload {
    let mut item = test_item(id, engine.config.sync_dir.join(id).to_str().unwrap());
    item.parent_id = Some("parent".into());
    engine.db.upsert_item(&item).await.unwrap();
    let source = engine.cache_dir.as_ref().unwrap().join(id);
    tokio::fs::write(&source, bytes).await.unwrap();
    let entry = PendingUpload {
        item_id: id.into(),
        parent_id: "parent".into(),
        name: item.name,
        source_path: source,
        attempts,
        next_attempt: chrono::Utc::now() + chrono::Duration::seconds(due_offset_secs),
        last_error: None,
    };
    engine.db.enqueue_upload(&entry).await.unwrap();
    entry
}

#[tokio::test]
async fn throttled_upload_pass_stops_after_one_entry() {
    let tmp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "3600"))
        .expect(1)
        .mount(&server)
        .await;
    let sync = engine(tmp.path(), &server.uri());
    let first = queue_entry(&sync, "item1", 0, -2, b"first").await;
    let second = queue_entry(&sync, "item2", 0, -1, b"second").await;

    let before = chrono::Utc::now();
    let delay = sync
        .drain_upload_queue()
        .await
        .expect("throttled pass reports the server delay");
    assert_eq!(delay, std::time::Duration::from_secs(3600));
    assert_eq!(sync.pending_uploads().await, 2);

    let due = sync.db.due_uploads(8).await.unwrap();
    assert_eq!(due.len(), 1, "only the untouched entry should still be due");
    assert_eq!(due[0].item_id, second.item_id);
    assert_eq!(due[0].attempts, second.attempts);

    let conn = rusqlite::Connection::open(tmp.path().join("sync.db")).unwrap();
    let (attempts, next): (i64, String) = conn
        .query_row(
            "SELECT attempts, next_attempt FROM upload_queue WHERE item_id=?1",
            [&first.item_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(attempts, first.attempts as i64 + 1);
    let next: chrono::DateTime<chrono::Utc> = next.parse().unwrap();
    assert!(next >= before + chrono::Duration::seconds(3600));
    assert_eq!(std::fs::read(&first.source_path).unwrap(), b"first");
    assert_eq!(std::fs::read(&second.source_path).unwrap(), b"second");
}

#[tokio::test]
async fn throttled_session_probe_keeps_saved_session() {
    let tmp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/session/saved"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
        .expect(1)
        .mount(&server)
        .await;
    let sync = engine(tmp.path(), &server.uri());
    let size = GraphClient::large_file_threshold() as usize + 1;
    let _entry = queue_entry(&sync, "item", 0, -1, &vec![b'x'; size]).await;
    let url = format!("{}/session/saved", server.uri());
    sync.db.save_upload_session("item", &url).await.unwrap();

    let delay = sync
        .drain_upload_queue()
        .await
        .expect("throttled probe reports the server delay");
    assert_eq!(delay, std::time::Duration::ZERO);
    assert_eq!(sync.db.get_upload_session("item").await.unwrap(), Some(url));
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method.as_str(), "GET");
    assert_eq!(requests[0].url.path(), "/session/saved");
}

#[tokio::test]
async fn throttled_entry_at_last_attempt_stops_with_recoverable_snapshot() {
    let tmp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "3600"))
        .expect(1)
        .mount(&server)
        .await;
    let sync = engine(tmp.path(), &server.uri());
    let _entry = queue_entry(&sync, "item", 7, -1, b"unsent").await;

    let delay = sync
        .drain_upload_queue()
        .await
        .expect("throttled pass reports the server delay");
    assert_eq!(delay, std::time::Duration::from_secs(3600));
    assert_eq!(sync.pending_uploads().await, 0);
    let failures = sync.failed_uploads(0).await.unwrap();
    assert_eq!(failures.len(), 1);
    let (id, _, reason) = &failures[0];
    assert_eq!(reason, "OneDrive is limiting requests");
    let copy = tmp.path().join("copy");
    sync.recover_upload(*id, copy.clone()).await.unwrap();
    assert_eq!(std::fs::read(copy).unwrap(), b"unsent");
}

#[test]
fn poll_delay_respects_retry_after_but_keeps_base_interval() {
    let poll = 30;
    let throttled = anyhow::Error::new(GraphError::RateLimited {
        retry_after_secs: 3600,
    });
    assert_eq!(
        SyncEngine::poll_delay_after_error(poll, &throttled),
        std::time::Duration::from_secs(3600)
    );
    let short = anyhow::Error::new(GraphError::RateLimited {
        retry_after_secs: 5,
    });
    assert_eq!(
        SyncEngine::poll_delay_after_error(poll, &short),
        std::time::Duration::from_secs(30)
    );
    let api = anyhow::Error::new(GraphError::Api {
        status: 500,
        message: "server error".into(),
    });
    assert_eq!(
        SyncEngine::poll_delay_after_error(poll, &api),
        std::time::Duration::from_secs(30)
    );
    let other = anyhow::anyhow!("plain error");
    assert_eq!(
        SyncEngine::poll_delay_after_error(poll, &other),
        std::time::Duration::from_secs(30)
    );
}

#[tokio::test]
async fn full_sync_releases_idle_item_locks_but_keeps_active_ones() {
    let temp = tempfile::tempdir().unwrap();
    let mut sync = engine(temp.path(), "unused");
    sync.cache_dir = None;
    let active = sync.item_lock("active");
    for n in 0..10_000 {
        sync.item_lock(&n.to_string());
    }
    sync.cleanup_cache().await;
    assert_eq!(sync.item_locks.len(), 1);
    assert!(Arc::ptr_eq(&active, &sync.item_lock("active")));
    drop(active);
    sync.cleanup_cache().await;
    assert!(sync.item_locks.is_empty());
}
