use anyhow::Result;
use notify::{
    event::{AccessKind, AccessMode},
    Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use tracing::warn;

/// Patterns for temp/lock files that should never be synced.
const IGNORED_SUFFIXES: &[&str] = &[".tmp", ".part", ".crdownload", ".swp", ".swo", ".kate-swp"];
const IGNORED_PREFIXES: &[&str] = &["~$", ".~lock.", ".nfs"];

/// Debounce window — events within this window for the same path are coalesced.
const DEBOUNCE_MS: u64 = 500;

pub struct LocalWatcher {
    _watcher: RecommendedWatcher,
    pub events: mpsc::Receiver<Event>,
}

impl LocalWatcher {
    pub fn new(root: &Path) -> Result<Self> {
        let (tx, rx) = mpsc::channel::<Event>(512);

        let mut watcher =
            notify::recommended_watcher(move |result: notify::Result<Event>| match result {
                Ok(event) => {
                    if should_ignore_event(&event) {
                        return;
                    }
                    if let Err(e) = tx.blocking_send(event) {
                        warn!("Watcher channel send error: {e}");
                    }
                }
                Err(e) => warn!("Watcher error: {e}"),
            })?;

        watcher.watch(root, RecursiveMode::Recursive)?;
        tracing::info!("Local watcher started: watching {:?}", root);

        Ok(Self {
            _watcher: watcher,
            events: rx,
        })
    }
}

fn should_ignore_event(event: &Event) -> bool {
    if event.paths.is_empty() {
        return false;
    }
    // On Linux, notify coalesces IN_MOVED_FROM + IN_MOVED_TO into a single
    // Modify(Name(Both)) event with event.paths = [source, destination].
    // We must only ignore the event if ALL paths are ignorable — otherwise a
    // rename from "file.tmp" → "document.docx" would be silently dropped
    // because the source path matches the .tmp suffix filter.
    event.paths.iter().all(|path| {
        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n,
            None => return false,
        };
        is_transient_name(name)
    })
}

/// Editor, lock and download-staging names that are never uploaded.
pub fn is_transient_name(name: &str) -> bool {
    IGNORED_SUFFIXES.iter().any(|s| name.ends_with(s))
        || IGNORED_PREFIXES.iter().any(|p| name.starts_with(p))
}

/// A path that settled after one or more filesystem events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalChange {
    pub path: PathBuf,
    /// The path was deleted at some point. Only this makes a missing file a
    /// deletion: a path can also be missing because it was renamed.
    pub removed: bool,
    /// How often sending it has failed.
    pub attempts: u32,
}

struct Pending {
    removed: bool,
    attempts: u32,
    due: Instant,
}

/// Paths waiting for their burst of events to settle.
///
/// Events only say that something happened to a path. A save can arrive as
/// open, modify, close or as delete, create, so no single event of a burst may
/// decide the outcome. Whoever takes a path looks at the disk instead.
#[derive(Default)]
pub struct LocalChanges {
    pending: HashMap<PathBuf, Pending>,
}

impl LocalChanges {
    /// Queue the paths of an event, restarting their debounce window.
    pub fn feed(&mut self, event: &Event, now: Instant) {
        // Reading a file reports open and close too. Only a close after
        // writing says anything about the content.
        if matches!(event.kind, EventKind::Access(kind)
            if kind != AccessKind::Close(AccessMode::Write))
        {
            return;
        }
        for path in &event.paths {
            let due = now + Duration::from_millis(DEBOUNCE_MS);
            let entry = self.pending.entry(path.clone()).or_insert(Pending {
                removed: false,
                attempts: 0,
                due,
            });
            entry.removed |= event.kind.is_remove();
            entry.attempts = 0;
            entry.due = due;
        }
    }

    /// Queue a path nothing reported, such as the contents of a folder that
    /// arrived complete. An event already waiting for it is left alone.
    pub fn queue(&mut self, path: PathBuf, now: Instant) {
        self.pending.entry(path).or_insert(Pending {
            removed: false,
            attempts: 0,
            due: now,
        });
    }

    /// Put a change back that could not be sent. A newer event for the path
    /// keeps its own timing, but a deletion is not forgotten.
    pub fn defer(&mut self, change: LocalChange, due: Instant) {
        let entry = self.pending.entry(change.path).or_insert(Pending {
            removed: false,
            attempts: change.attempts,
            due,
        });
        entry.removed |= change.removed;
    }

    #[cfg(test)]
    pub(crate) fn waiting(&self) -> Vec<(&Path, u32)> {
        let mut all: Vec<_> = self
            .pending
            .iter()
            .map(|(path, entry)| (path.as_path(), entry.attempts))
            .collect();
        all.sort();
        all
    }

    /// Take every settled path: first those to create or update, parents
    /// before their contents, then deletions, contents before their parents.
    pub fn take_ready(&mut self, now: Instant) -> Vec<LocalChange> {
        let mut ready = Vec::new();
        self.pending.retain(|path, entry| {
            let settled = entry.due <= now;
            if settled {
                ready.push(LocalChange {
                    path: path.clone(),
                    removed: entry.removed,
                    attempts: entry.attempts,
                });
            }
            !settled
        });
        ready.sort_by(|a, b| match (a.removed, b.removed) {
            (true, true) => b.path.cmp(&a.path),
            (false, false) => a.path.cmp(&b.path),
            (a, b) => a.cmp(&b),
        });
        ready
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{CreateKind, DataChange, ModifyKind, RemoveKind};

    const MODIFY: EventKind = EventKind::Modify(ModifyKind::Data(DataChange::Any));
    const CREATE: EventKind = EventKind::Create(CreateKind::File);
    const REMOVE: EventKind = EventKind::Remove(RemoveKind::File);
    const OPEN: EventKind = EventKind::Access(AccessKind::Open(AccessMode::Any));

    fn event(kind: EventKind, path: &str) -> Event {
        Event::new(kind).add_path(PathBuf::from(path))
    }

    /// Feed a burst at one instant and take what settles afterwards.
    fn settle(events: &[Event]) -> Vec<(String, bool)> {
        let mut changes = LocalChanges::default();
        let now = Instant::now();
        for event in events {
            changes.feed(event, now);
        }
        assert!(
            changes.take_ready(now).is_empty(),
            "still inside the window"
        );
        let ready = changes.take_ready(now + Duration::from_millis(DEBOUNCE_MS));
        assert!(changes.pending.is_empty());
        ready
            .into_iter()
            .map(|c| (c.path.to_str().unwrap().to_owned(), c.removed))
            .collect()
    }

    #[test]
    fn an_open_before_the_write_does_not_hide_it() {
        assert_eq!(
            settle(&[event(OPEN, "/a"), event(MODIFY, "/a")]),
            [("/a".into(), false)]
        );
    }

    #[test]
    fn reading_a_file_is_not_a_change() {
        let close = EventKind::Access(AccessKind::Close(AccessMode::Read));
        assert!(settle(&[event(OPEN, "/a"), event(close, "/a")]).is_empty());
    }

    #[test]
    fn a_removal_is_remembered_whatever_surrounds_it() {
        for burst in [[REMOVE, CREATE], [CREATE, REMOVE]] {
            let events = burst.map(|kind| event(kind, "/a"));
            assert_eq!(settle(&events), [("/a".into(), true)]);
        }
    }

    #[test]
    fn a_new_event_extends_the_window() {
        let mut changes = LocalChanges::default();
        let start = Instant::now();
        let window = Duration::from_millis(DEBOUNCE_MS);
        changes.feed(&event(MODIFY, "/a"), start);
        changes.feed(&event(MODIFY, "/a"), start + window / 2);
        assert!(changes.take_ready(start + window).is_empty());
        assert_eq!(changes.take_ready(start + window * 3 / 2).len(), 1);
    }

    #[test]
    fn parents_are_created_first_and_deleted_last() {
        let paths = settle(&[
            event(REMOVE, "/old"),
            event(CREATE, "/new/file"),
            event(REMOVE, "/old/file"),
            event(CREATE, "/new"),
        ]);
        let order: Vec<&str> = paths.iter().map(|(path, _)| path.as_str()).collect();
        assert_eq!(order, ["/new", "/new/file", "/old/file", "/old"]);
    }

    #[test]
    fn rename_from_ignored_name_is_not_dropped() {
        // notify coalesces MOVED_FROM+MOVED_TO into one event with both paths.
        // Only ignore when ALL paths are ignorable, else "x.tmp -> doc.docx"
        // renames would be silently lost.
        let both = Event::new(EventKind::Modify(ModifyKind::Any))
            .add_path(PathBuf::from("/dir/x.tmp"))
            .add_path(PathBuf::from("/dir/doc.docx"));
        assert!(!should_ignore_event(&both));

        let all_ignored = Event::new(EventKind::Modify(ModifyKind::Any))
            .add_path(PathBuf::from("/dir/x.tmp"))
            .add_path(PathBuf::from("/dir/~$lock.docx"));
        assert!(should_ignore_event(&all_ignored));
    }
}
