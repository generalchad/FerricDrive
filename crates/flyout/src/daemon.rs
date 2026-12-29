//! Blocking D-Bus client for the daemon, polled from the UI thread on a
//! short interval. All calls degrade gracefully when the daemon is away.

use zbus::{block_on, proxy, Connection};

#[proxy(
    interface = "com.onedrive.linux1",
    default_service = "com.onedrive.linux1",
    default_path = "/com/onedrive/linux1"
)]
pub trait OneDriveControl {
    async fn get_state_counts(&self) -> zbus::Result<Vec<(String, u32)>>;
    async fn is_paused(&self) -> zbus::Result<bool>;
    async fn get_quota(&self) -> zbus::Result<(u64, u64)>;
    async fn get_recent(&self) -> zbus::Result<Vec<(String, String, i64)>>;
    async fn pause(&self) -> zbus::Result<()>;
    async fn resume(&self) -> zbus::Result<()>;
    async fn needs_auth(&self) -> zbus::Result<bool>;
    async fn get_progress(&self) -> zbus::Result<String>;
    async fn pending_uploads(&self) -> zbus::Result<u32>;
    async fn top_level_folders(&self) -> zbus::Result<Vec<String>>;
    async fn get_conflicts(&self) -> zbus::Result<Vec<(String, String)>>;
    async fn get_conflict_details(
        &self,
        include_legacy: bool,
    ) -> zbus::Result<Vec<(i64, String, String)>>;
    async fn recover_upload(&self, id: i64, destination: String) -> zbus::Result<()>;
    async fn cache_usage(&self) -> zbus::Result<u64>;
    async fn free_up_space(&self) -> zbus::Result<u64>;
    async fn get_pinned(&self) -> zbus::Result<Vec<(String, u64)>>;
    async fn pin_item(&self, path: String) -> zbus::Result<()>;
    async fn unpin_item(&self, path: String) -> zbus::Result<()>;
    async fn start_auth(&self) -> zbus::Result<(String, String, String)>;
}

#[derive(Clone)]
pub struct Conflict {
    /// Older daemons and legacy cache copies have no addressable recovery ID.
    pub id: Option<i64>,
    pub path: String,
    pub kept: String,
}

impl Conflict {
    fn new((id, path, kept): (i64, String, String)) -> Self {
        Self {
            id: (id > 0).then_some(id),
            path,
            kept,
        }
    }
}

async fn conflicts(
    details: zbus::Result<Vec<(i64, String, String)>>,
    legacy: impl std::future::Future<Output = zbus::Result<Vec<(String, String)>>>,
) -> zbus::Result<Vec<Conflict>> {
    match details {
        Ok(rows) => Ok(rows.into_iter().map(Conflict::new).collect()),
        Err(zbus::Error::FDO(e)) if matches!(*e, zbus::fdo::Error::UnknownMethod(_)) => Ok(legacy
            .await?
            .into_iter()
            .map(|(path, kept)| Conflict::new((0, path, kept)))
            .collect()),
        Err(e) => Err(e),
    }
}

/// One UI-ready snapshot of everything the window shows.
#[derive(Default, Clone)]
pub struct Snapshot {
    pub reachable: bool,
    pub paused: bool,
    pub needs_auth: bool,
    pub total_items: usize,
    pub syncing: usize,
    pub errors: usize,
    pub quota_used: u64,
    pub quota_total: u64,
    /// Live progress line from the engine, empty when no pass is running.
    pub progress: String,
    /// Edits queued for upload that have not reached OneDrive yet.
    pub pending_uploads: u32,
    /// A failed query must not appear as an empty list.
    pub conflicts: Option<Vec<Conflict>>,
    /// Bytes the on-demand cache is using.
    pub cache_usage: u64,
    /// Items kept on this device: (path, size).
    pub pinned: Vec<(String, u64)>,
    /// (full path, file name, parent dir, state, unix seconds). The full path
    /// is kept so the UI can act on a row, not only describe it.
    pub recent: Vec<(String, String, String, String, i64)>,
}

/// systemd user unit installed by install.sh.
const SERVICE: &str = "onedrive-linux.service";

pub struct DaemonClient {
    proxy: Option<OneDriveControlProxy<'static>>,
}

impl DaemonClient {
    pub fn connect() -> Self {
        let proxy = block_on(async {
            let conn = Connection::session().await.ok()?;
            OneDriveControlProxy::new(&conn).await.ok()
        });
        Self { proxy }
    }

    /// Ask systemd to start the background service.
    ///
    /// Launching the app from the desktop menu must not require the user to
    /// have opened a terminal first, so the window brings its own daemon up.
    /// The unit is `Type=simple`, so this returns as soon as the process is
    /// forked; the D-Bus name lands a moment later and the UI's normal refresh
    /// picks it up.
    pub fn start_daemon(&self) -> bool {
        std::process::Command::new("systemctl")
            .args(["--user", "start", SERVICE])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    /// Whether the daemon is currently answering on D-Bus.
    pub fn reachable(&self) -> bool {
        self.proxy
            .as_ref()
            .is_some_and(|proxy| block_on(proxy.is_paused()).is_ok())
    }

    pub fn fetch(&self) -> Snapshot {
        let Some(proxy) = &self.proxy else {
            return Snapshot::default();
        };
        block_on(Self::fetch_async(proxy))
    }

    async fn fetch_async(proxy: &OneDriveControlProxy<'_>) -> Snapshot {
        // Counts, not the item table: this runs every couple of seconds, and a
        // large drive has hundreds of thousands of items.
        let Ok(counts) = proxy.get_state_counts().await else {
            return Snapshot::default();
        };

        let mut snap = Snapshot {
            reachable: true,
            paused: proxy.is_paused().await.unwrap_or(false),
            needs_auth: proxy.needs_auth().await.unwrap_or(false),
            progress: proxy.get_progress().await.unwrap_or_default(),
            pending_uploads: proxy.pending_uploads().await.unwrap_or(0),
            ..Default::default()
        };
        for (state, count) in &counts {
            let count = *count as usize;
            snap.total_items += count;
            // Keyed on the stored state name, which is stable, rather than on
            // the human-readable text, which is not.
            match state.as_str() {
                "syncing" => snap.syncing += count,
                "error" | "conflict" => snap.errors += count,
                _ => {}
            }
        }
        // A delta can clear an item's error state while its saved edit still needs review.
        let include_legacy = counts
            .iter()
            .any(|(state, count)| state == "conflict" && *count > 0);
        snap.conflicts = conflicts(
            proxy.get_conflict_details(include_legacy).await,
            proxy.get_conflicts(),
        )
        .await
        .ok();
        snap.cache_usage = proxy.cache_usage().await.unwrap_or(0);
        snap.pinned = proxy.get_pinned().await.unwrap_or_default();
        if let Ok((used, total)) = proxy.get_quota().await {
            snap.quota_used = used;
            snap.quota_total = total;
        }
        if let Ok(recent) = proxy.get_recent().await {
            snap.recent = recent
                .into_iter()
                .map(|(path, state, ts)| {
                    let p = std::path::Path::new(&path);
                    let name = p
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| path.clone());
                    let parent = p
                        .parent()
                        .and_then(|d| d.file_name())
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default();
                    (path, name, parent, state, ts)
                })
                .collect();
        }
        snap
    }

    /// The daemon replies after copying and syncing the file, which can take
    /// much longer than an ordinary status poll. Keep that wait off the UI.
    pub fn recover_upload(&self, id: i64, destination: String) -> std::sync::mpsc::Receiver<bool> {
        let (tx, rx) = std::sync::mpsc::channel();
        if let Some(proxy) = self.proxy.clone() {
            let _ = std::thread::Builder::new().spawn(move || {
                let _ = tx.send(block_on(proxy.recover_upload(id, destination)).is_ok());
            });
        }
        rx
    }

    /// Folder names at the top of the drive, for the settings view. Empty when
    /// the daemon is unreachable or the first sync has not listed them yet.
    pub fn top_level_folders(&self) -> Vec<String> {
        self.proxy
            .as_ref()
            .and_then(|p| block_on(p.top_level_folders()).ok())
            .unwrap_or_default()
    }

    /// Kick off the device-code flow. Returns (message, user code, url).
    pub fn start_auth(&self) -> Option<(String, String, String)> {
        self.proxy
            .as_ref()
            .and_then(|p| block_on(p.start_auth()).ok())
    }

    /// Keep an item on this device, or stop keeping it.
    pub fn set_pinned(&self, path: &str, pinned: bool) {
        if let Some(proxy) = &self.proxy {
            let _ = block_on(async {
                if pinned {
                    proxy.pin_item(path.to_string()).await
                } else {
                    proxy.unpin_item(path.to_string()).await
                }
            });
        }
    }

    /// Drop cached copies that are safe to drop. Returns bytes freed.
    pub fn free_up_space(&self) -> u64 {
        self.proxy
            .as_ref()
            .and_then(|p| block_on(p.free_up_space()).ok())
            .unwrap_or(0)
    }

    pub fn set_paused(&self, pause: bool) {
        if let Some(proxy) = &self.proxy {
            let _ = block_on(async {
                if pause {
                    proxy.pause().await
                } else {
                    proxy.resume().await
                }
            });
        }
    }
}

/// "just now", "12:40", "yesterday" — the shortest honest label.
pub fn relative_time(ts: i64) -> String {
    let now = chrono::Utc::now().timestamp();
    let age = now - ts;
    if age < 60 {
        "just now".into()
    } else if age < 24 * 3600 {
        chrono::DateTime::from_timestamp(ts, 0)
            .map(|t| t.with_timezone(&chrono::Local).format("%H:%M").to_string())
            .unwrap_or_default()
    } else {
        format!("{}d ago", age / (24 * 3600))
    }
}

pub fn human_bytes(b: u64) -> String {
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = b as f64;
    if b >= 1000.0 * GB {
        format!("{:.1} TB", b / (1024.0 * GB))
    } else if b >= GB {
        format!("{:.0} GB", b / GB)
    } else {
        format!("{:.0} MB", b / (1024.0 * 1024.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_older_daemon_triggers_the_legacy_conflict_lookup() {
        let legacy = async { Ok(vec![("doc".to_owned(), "copy".to_owned())]) };
        let missing = zbus::fdo::Error::UnknownMethod("GetConflictDetails".into());
        let rows = block_on(conflicts(Err(missing.into()), legacy)).unwrap();
        assert_eq!(rows[0].id, None);
        assert_eq!(rows[0].kept, "copy");

        let unavailable = zbus::fdo::Error::Failed("Cannot read conflicts".into());
        assert!(block_on(conflicts(Err(unavailable.into()), async { panic!() })).is_err());
        let details = vec![
            (42, "doc".to_owned(), String::new()),
            (0, "old".to_owned(), "copy".to_owned()),
        ];
        let rows = block_on(conflicts(Ok(details), async { panic!() })).unwrap();
        assert_eq!(rows[0].id, Some(42));
        assert!(rows[0].kept.is_empty());
        assert_eq!(rows[1].id, None);
    }

    #[test]
    fn human_bytes_units() {
        assert_eq!(human_bytes(500 * 1024 * 1024), "500 MB");
        assert_eq!(human_bytes(340 * 1024 * 1024 * 1024), "340 GB");
        assert_eq!(human_bytes(1024_u64.pow(4)), "1.0 TB");
    }

    #[test]
    fn relative_time_recent_is_just_now() {
        assert_eq!(relative_time(chrono::Utc::now().timestamp()), "just now");
    }
}
