//! A private D-Bus peer keeps the test away from the user's session daemon.
use super::*;
use graph_client::auth::TokenSet;
use serde_json::json;
use std::{io::Write, os::unix::fs::PermissionsExt, time::Duration};
use wiremock::matchers::path;
use wiremock::{
    matchers::{header, method},
    Mock, MockServer, ResponseTemplate,
};
use zbus::connection::Builder;

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn fuse_conflict_can_be_exported_over_dbus_after_delta_and_eviction() {
    if !std::path::Path::new("/dev/fuse").exists()
        && std::env::var_os("ONEDRIVE_REQUIRE_FUSE").is_none()
    {
        eprintln!("SKIPPED: no /dev/fuse");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let mount = tmp.path().join("mount");
    let cache = tmp.path().join("cache");
    std::fs::create_dir(&mount).unwrap();
    let mut config: Config = toml::from_str("client_id='test'").unwrap();
    config.sync_dir = mount.clone();
    let db = Arc::new(Database::open(&tmp.path().join("db")).unwrap());
    let auth = Arc::new(AuthManager::for_tests(
        TokenSet {
            access_token: "test".into(),
            refresh_token: None,
            expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
            token_type: "Bearer".into(),
            scope: String::new(),
        },
        tmp.path().join("mock"),
    ));
    let server = MockServer::start().await;
    let graph = Arc::new(GraphClient::with_base_url(auth.clone(), server.uri()));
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
    let change = |etag: &str| {
        serde_json::from_value(json!({
            "id":"doc","name":"doc.txt","size":5,"eTag":etag,"file":{},
            "parentReference":{"id":"root","path":"/drive/root:"}
        }))
        .unwrap()
    };
    engine.handle_delta(vec![change("original")]).await.unwrap();
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(cache.join("doc"), b"start").unwrap();
    db.set_placeholder("doc", false).await.unwrap();
    Mock::given(method("PUT"))
        .and(header("If-Match", "original"))
        .respond_with(ResponseTemplate::new(412))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/me/drive/items/doc"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id":"doc","name":"doc.txt","size":5,"eTag":"remote","file":{}
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/me/drive/items/doc/content"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"cloud"))
        .mount(&server)
        .await;
    let fs = vfs::OneDriveFS::new(
        db.clone(),
        graph.clone(),
        mount.clone(),
        cache,
        vec![],
        Duration::from_secs(900),
    )
    .await
    .unwrap();
    let pending = fs.pending_uploads();
    let inodes = Some(fs.inode_counts());
    let handle = Session::new(vfs::mount_options())
        .mount_with_unprivileged(fs, &mount)
        .await
        .unwrap();
    let doc = mount.join("doc.txt");
    let path = doc.clone();
    tokio::task::spawn_blocking(move || {
        let mut file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.write_all(b"local").unwrap();
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while pending.count().await == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    // Delta has seen the competing change before the conditional PUT.
    engine.handle_delta(vec![change("remote")]).await.unwrap();
    pending.flush_now().await;
    assert!(pending.wait_idle(Duration::from_secs(10)).await);
    assert_eq!(engine.pending_uploads().await, 0);
    engine.free_up_space().await;
    engine.cleanup_cache().await;
    let remote = tokio::fs::read(&doc).await;
    handle.unmount().await.unwrap();
    assert_eq!(remote.unwrap(), b"cloud");
    assert_eq!(
        db.get_item_by_id("doc")
            .await
            .unwrap()
            .unwrap()
            .etag
            .as_deref(),
        Some("remote")
    );
    engine.handle_delta(vec![change("remote")]).await.unwrap();

    let api = dbus::OneDriveInterface {
        inodes,
        engine: engine.clone(),
        recent: Default::default(),
        needs_auth: Default::default(),
        progress: Default::default(),
        quota: quota::QuotaCache::new(graph),
    };
    let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
    let service = Builder::unix_stream(a)
        .server(zbus::Guid::generate())
        .p2p()
        .serve_at("/com/onedrive/linux1", api)
        .build();
    let client = Builder::unix_stream(b).p2p().build();
    let (_service, client) = tokio::try_join!(service, client).unwrap();
    let proxy = zbus::Proxy::new(
        &client,
        "com.onedrive.linux1",
        "/com/onedrive/linux1",
        "com.onedrive.linux1",
    )
    .await
    .unwrap();
    let metrics: (u64, u64, u64, u64, u64, u64) = proxy.call("GetMetrics", &()).await.unwrap();
    assert_eq!(metrics.0, 1);
    assert_eq!(metrics.4, 0);
    let conflicts: Vec<(String, String)> = proxy.call("GetConflicts", &()).await.unwrap();
    assert_eq!(conflicts.len(), 1);
    assert_eq!(PathBuf::from(&conflicts[0].0), doc);
    let kept = PathBuf::from(&conflicts[0].1);
    assert!(kept.starts_with(tmp.path().join("recovery")));
    assert_eq!(
        std::fs::metadata(&kept).unwrap().permissions().mode() & 0o077,
        0
    );
    let stopped: Vec<(i64, String, String)> = proxy.call("FailedUploads", &(0_i64,)).await.unwrap();
    assert_eq!(stopped.len(), 1);
    let details: Vec<(i64, String, String)> =
        proxy.call("GetConflictDetails", &(false,)).await.unwrap();
    assert_eq!(
        details,
        vec![(stopped[0].0, conflicts[0].0.clone(), conflicts[0].1.clone())]
    );
    let dest = tmp.path().join("copy");
    let args = (stopped[0].0, dest.to_str().unwrap());
    let _: () = proxy.call("RecoverUpload", &args).await.unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), b"local");
    assert_eq!(std::fs::read(&kept).unwrap(), b"local");
    assert!(proxy.call_method("RecoverUpload", &args).await.is_err());
    assert!(engine.conflicts(50).await.is_empty());
    let details: Vec<(i64, String, String)> =
        proxy.call("GetConflictDetails", &(false,)).await.unwrap();
    assert!(details.is_empty());
    assert_eq!(engine.failed_uploads(0).await.unwrap(), stopped);
}
