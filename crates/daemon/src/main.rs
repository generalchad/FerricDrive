mod dbus;
mod instance;
mod notify;
mod quota;

use anyhow::{Context, Result};
use fuse3::raw::Session;
use futures::StreamExt;
use graph_client::{AuthManager, GraphClient};
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook_tokio::Signals;
use std::{path::PathBuf, sync::Arc};
use sync_engine::{Config, Database, SyncEngine};
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

/// How long shutdown waits for queued edits to reach OneDrive. Long enough for
/// a slow link to finish a reasonable file, short enough not to hang a reboot.
const FLUSH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// The release this binary was built from — see the same constant in odctl.
const VERSION: &str = match option_env!("ONEDRIVE_RELEASE_VERSION") {
    Some(v) => v,
    None => concat!(env!("CARGO_PKG_VERSION"), " (development build)"),
};

#[tokio::main]
async fn main() -> Result<()> {
    // ── Tracing ────────────────────────────────────────────────────────────────
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .with_target(true)
        .init();

    info!("OneDrive for Linux daemon starting — {VERSION}");

    // ── Single-instance lock ───────────────────────────────────────────────────
    let pid_dir = dirs::runtime_dir()
        .or_else(dirs::cache_dir)
        .context("cannot locate a user directory for the daemon lock")?;
    let _instance = tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&pid_dir).context("create daemon lock directory")?;
        instance::Instance::acquire(&pid_dir.join("onedrive-linux.pid"))
    })
    .await
    .context("daemon lock task failed")??;

    // ── First-run setup ────────────────────────────────────────────────────────
    // If no config file exists yet, run the automatic admin setup flow.
    // This opens a browser for a Global Admin to log in, creates an Azure app
    // registration via Graph API, and writes config.toml before continuing.
    let config_path = sync_engine::config::config_path();
    if !config_path.exists() {
        println!("First run: no config found at {}.", config_path.display());
        println!("Starting automatic setup — a browser window will open.");
        graph_client::setup::AdminSetup::run(&config_path)
            .await
            .context("first-run admin setup")?;
        println!("Setup complete. Starting sync…");
    }

    // ── Config ─────────────────────────────────────────────────────────────────
    let config = tokio::task::spawn_blocking(|| -> Result<_> {
        let config = Config::load().context("load config")?;
        vfs::recover_stale_mount(&config.sync_dir).context("check previous mount")?;
        Ok(Arc::new(config))
    })
    .await
    .context("mount recovery task failed")??;
    tokio::fs::create_dir_all(&config.sync_dir)
        .await
        .context("create sync_dir")?;

    // ── Auth ───────────────────────────────────────────────────────────────────
    let auth = Arc::new(
        AuthManager::new(config.client_id.clone(), config.tenant_id.clone())
            .context("init auth manager")?,
    );

    if !auth.is_authenticated().await {
        info!("No saved tokens — starting interactive sign-in");
        auth.authenticate_interactive(config.auth_preference())
            .await
            .context("interactive authentication")?;
    }

    // ── Database ───────────────────────────────────────────────────────────────
    let db_path = db_path();
    let db = Arc::new(Database::open(&db_path).context("open database")?);
    info!("Database: {:?}", db_path);

    // ── Graph client ───────────────────────────────────────────────────────────
    let graph = Arc::new(GraphClient::new(Arc::clone(&auth)));

    // ── Sync engine ────────────────────────────────────────────────────────────
    let engine_cache_dir = config.on_demand.then(cache_dir);

    let (engine, event_rx) = SyncEngine::new(
        Arc::clone(&config),
        Arc::clone(&db),
        Arc::clone(&graph),
        Arc::clone(&auth),
        engine_cache_dir,
    );
    let engine = Arc::new(engine);

    // ── Recent-activity collector ──────────────────────────────────────────────
    // Feed a rolling buffer from sync events so the flyout can show activity
    // without the engine knowing anything about UIs.
    let recent: dbus::RecentBuffer = Arc::new(parking_lot::Mutex::new(Default::default()));
    let needs_auth = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let progress: dbus::ProgressText = Arc::new(parking_lot::Mutex::new(String::new()));
    tokio::spawn(collect_activity(
        engine.subscribe(),
        recent.clone(),
        needs_auth.clone(),
        progress.clone(),
    ));

    Arc::clone(&engine)
        .start()
        .await
        .context("start sync engine")?;

    // ── FUSE VFS ───────────────────────────────────────────────────────────────
    // Taken before the session consumes the filesystem, so shutdown can flush
    // whatever is still waiting out its debounce.
    let mut pending_uploads = None;
    let mut inodes = None;
    let mount_handle = if config.on_demand {
        let target = config.sync_dir.clone();
        tokio::task::spawn_blocking(move || vfs::prepare_mountpoint(&target))
            .await
            .context("mount preparation task failed")?
            .context("prepare mountpoint")?;
        let mountpoint = &config.sync_dir;

        let fs = vfs::OneDriveFS::new(
            Arc::clone(&db),
            Arc::clone(&graph),
            mountpoint.clone(),
            cache_dir(),
            config.excluded_patterns.clone(),
            std::time::Duration::from_secs(config.upload_debounce_secs),
        )
        .await
        .context("create FUSE filesystem")?
        .with_sync_folders(config.sync_folders.clone());
        inodes = Some(fs.inode_counts());
        pending_uploads = Some(fs.pending_uploads());
        if config.upload_debounce_secs > 0 {
            info!(
                "Edits upload after {}s of quiet — flushed on shutdown",
                config.upload_debounce_secs
            );
        }

        let mount_options = vfs::mount_options();
        let handle = Session::new(mount_options)
            .mount_with_unprivileged(fs, mountpoint)
            .await
            .context("mount FUSE filesystem")?;

        info!("FUSE filesystem mounted");
        Some(handle)
    } else {
        None
    };

    // ── System tray ────────────────────────────────────────────────────────────
    let config_path = sync_engine::config::config_path();
    if let Err(e) = tray::spawn_tray(config.sync_dir.clone(), config_path, event_rx) {
        error!("Tray failed to start (OK in headless environments): {e}");
    }

    // ── D-Bus ──────────────────────────────────────────────────────────────────
    let _dbus_conn = match dbus::export_dbus(
        Arc::clone(&engine),
        Arc::clone(&graph),
        Arc::clone(&recent),
        Arc::clone(&needs_auth),
        Arc::clone(&progress),
        inodes,
    )
    .await
    {
        Ok(conn) => Some(conn),
        Err(e) => {
            error!("D-Bus interface unavailable (odctl won't work): {e}");
            None
        }
    };

    // ── Desktop notifications ──────────────────────────────────────────────────
    // Reuses the session bus connection we already hold.
    if let Some(conn) = &_dbus_conn {
        notify::spawn(conn.clone(), engine.subscribe());
    }

    // ── Signal handling ────────────────────────────────────────────────────────
    let mut signals = Signals::new([SIGTERM, SIGINT]).context("register signals")?;
    info!("Daemon running — waiting for signals");

    while let Some(signal) = signals.next().await {
        match signal {
            SIGTERM | SIGINT => {
                info!("Received signal {signal} — shutting down");
                break;
            }
            _ => {}
        }
    }

    // ── Graceful shutdown ──────────────────────────────────────────────────────
    // Before anything else: an edit still waiting out its debounce exists only
    // on this machine. Shutting down without sending it would make the wait a
    // way to lose work rather than a way to avoid races.
    if let Some(pending) = &pending_uploads {
        let waiting = pending.count().await;
        if waiting > 0 {
            info!("Sending {waiting} edit(s) still waiting to upload…");
            pending.flush_now().await;
            if pending.wait_idle(FLUSH_TIMEOUT).await {
                info!(
                    "Finished flushing edits, {} pending",
                    engine.pending_uploads().await
                );
            } else {
                // Not lost: they are in the cache and the queue, and the next
                // start picks them up. Worth saying out loud all the same.
                error!(
                    "Gave up waiting after {}s with {} edit(s) unsent — they are \
                     retained for recovery on next start",
                    FLUSH_TIMEOUT.as_secs(),
                    pending.count().await
                );
            }
        }
    }

    if let Some(handle) = mount_handle {
        info!("Unmounting FUSE...");
        if let Err(e) = handle.unmount().await {
            error!("Unmount error: {e}");
        }
    }

    info!("Daemon stopped");
    Ok(())
}

fn cache_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("onedrive-linux")
        .join("files")
}

fn db_path() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("/root/.local/share"))
        .join("onedrive-linux")
        .join("sync.db")
}

#[cfg(test)]
mod conflict_test;

async fn collect_activity(
    mut rx: tokio::sync::broadcast::Receiver<sync_engine::SyncEvent>,
    recent: dbus::RecentBuffer,
    needs_auth: Arc<std::sync::atomic::AtomicBool>,
    progress: dbus::ProgressText,
) {
    use std::sync::atomic::Ordering;
    use tokio::sync::broadcast::error::RecvError;
    loop {
        let event = match rx.recv().await {
            Ok(event) => event,
            Err(RecvError::Lagged(_)) => {
                progress.lock().clear();
                continue;
            }
            Err(RecvError::Closed) => break,
        };
        match event {
            sync_engine::SyncEvent::SyncProgress(msg) => {
                *progress.lock() = msg;
            }
            sync_engine::SyncEvent::SyncCompleted
            | sync_engine::SyncEvent::Error(_)
            | sync_engine::SyncEvent::Offline
            | sync_engine::SyncEvent::AuthRequired => {
                progress.lock().clear();
                if matches!(event, sync_engine::SyncEvent::AuthRequired) {
                    needs_auth.store(true, Ordering::Relaxed);
                }
            }
            sync_engine::SyncEvent::ItemStateChanged { path, state } => {
                let mut buf = recent.lock();
                let entry = (
                    path.to_string_lossy().to_string(),
                    state.to_string(),
                    chrono::Utc::now().timestamp(),
                );
                buf.retain(|(p, _, _)| p != &entry.0);
                buf.push_back(entry);
                while buf.len() > 20 {
                    buf.pop_front();
                }
            }
            // A successful re-auth resumes sync.
            sync_engine::SyncEvent::Resumed | sync_engine::SyncEvent::SyncStarted => {
                needs_auth.store(false, Ordering::Relaxed);
                progress.lock().clear();
            }
            _ => {}
        }
    }
}

#[tokio::test]
async fn activity_recovers_from_a_burst_and_remains_bounded() {
    use sync_engine::{SyncEvent, SyncState};
    let (tx, rx) = tokio::sync::broadcast::channel(32);
    for n in 0..1000 {
        tx.send(SyncEvent::ItemStateChanged {
            path: PathBuf::from(n.to_string()),
            state: SyncState::CloudOnly,
        })
        .unwrap();
    }
    tx.send(SyncEvent::SyncProgress("fetching".into())).unwrap();
    tx.send(SyncEvent::AuthRequired).unwrap();
    drop(tx);
    let recent = dbus::RecentBuffer::default();
    let progress = dbus::ProgressText::default();
    let auth = Arc::new(std::sync::atomic::AtomicBool::new(false));
    collect_activity(rx, recent.clone(), auth.clone(), progress.clone()).await;
    assert!(auth.load(std::sync::atomic::Ordering::Relaxed));
    assert!(progress.lock().is_empty());
    assert_eq!(recent.lock().len(), 20);
    assert_eq!(recent.lock().back().unwrap().0, "999");
}
