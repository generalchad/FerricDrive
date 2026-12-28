use anyhow::Result;
use notify::{
    event::{AccessKind, AccessMode, ModifyKind, RenameMode},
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

/// Hidden marker placed in `sync_dir` to distinguish a missing/unmounted disk
/// from files deleted while the daemon was stopped.
pub(crate) const SYNC_DIR_MARKER: &str = ".ferricdrive-sync";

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

/// Editor, lock, sync-root marker and download-staging names that are never uploaded.
pub fn is_transient_name(name: &str) -> bool {
    name == SYNC_DIR_MARKER
        || IGNORED_SUFFIXES.iter().any(|s| name.ends_with(s))
        || IGNORED_PREFIXES.iter().any(|p| name.starts_with(p))
}

/// A path that settled after one or more filesystem events.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalChange {
    pub path: PathBuf,
    /// The path was deleted at some point. Only this makes a missing file a
    /// deletion: a path can also be missing because it was renamed.
    pub removed: bool,
    /// Where what is here now was before it was renamed, as the path the
    /// database still has for it.
    pub moved_from: Option<PathBuf>,
    /// The path was renamed to somewhere outside the watched directory, or at
    /// least nothing said where to.
    pub moved_out: bool,
    /// How often sending it has failed.
    pub attempts: u32,
}

impl LocalChange {
    /// Whether nothing is expected at the path any more.
    pub fn is_gone(&self) -> bool {
        // Something that was renamed here replaces whatever was removed.
        self.moved_out || (self.removed && self.moved_from.is_none())
    }
}

struct Pending {
    removed: bool,
    moved_from: Option<PathBuf>,
    moved_out: bool,
    attempts: u32,
    due: Instant,
}

impl Pending {
    fn new(due: Instant) -> Self {
        Self {
            removed: false,
            moved_from: None,
            moved_out: false,
            attempts: 0,
            due,
        }
    }
}

/// Paths waiting for their burst of events to settle.
///
/// Events only say that something happened to a path. A save can arrive as
/// open, modify, close or as delete, create, so no single event of a burst may
/// decide the outcome. Whoever takes a path looks at the disk instead.
///
/// A rename is the exception: afterwards nothing on disk says where a file came
/// from, so the queue remembers it, across several renames if need be.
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
            let entry = self
                .pending
                .entry(path.clone())
                .or_insert(Pending::new(due));
            entry.removed |= event.kind.is_remove();
            entry.attempts = 0;
            entry.due = due;
            if event.kind == EventKind::Modify(ModifyKind::Name(RenameMode::From)) {
                // What was here lives on elsewhere, whatever happened before.
                // If that is in the watched directory, the event naming both
                // ends follows directly.
                entry.removed = false;
                entry.moved_out = true;
            }
        }
        if event.kind == EventKind::Modify(ModifyKind::Name(RenameMode::Both)) {
            if let [from, to] = event.paths.as_slice() {
                self.follow_rename(from, to);
            }
        }
    }

    fn follow_rename(&mut self, from: &Path, to: &Path) {
        let origin = self.origin(from);
        if let Some(entry) = self.pending.get_mut(from) {
            entry.moved_from = None;
            entry.moved_out = false;
        }
        // Changes waiting inside a renamed folder are now found under its new
        // name.
        let inside: Vec<PathBuf> = self
            .pending
            .keys()
            .filter(|path| is_inside(path, from))
            .cloned()
            .collect();
        for path in inside {
            let (Some(entry), Some(path)) = (self.pending.remove(&path), rebased(&path, from, to))
            else {
                continue;
            };
            self.pending.insert(path, entry);
        }
        if let Some(entry) = self.pending.get_mut(to) {
            entry.moved_from = (origin != to).then_some(origin);
            entry.moved_out = false;
        }
    }

    /// The path the database has for what was at `path`: renames that are
    /// still waiting, of the path itself or of a folder above it, are undone.
    fn origin(&self, path: &Path) -> PathBuf {
        path.ancestors()
            .find_map(|dir| {
                let from = self.pending.get(dir)?.moved_from.as_deref()?;
                rebased(path, dir, from)
            })
            .unwrap_or_else(|| path.to_owned())
    }

    /// The database now has everything in the folder `from` under `to`.
    pub fn folder_moved(&mut self, from: &Path, to: &Path) {
        for entry in self.pending.values_mut() {
            rebase_origin(&mut entry.moved_from, from, to);
        }
    }

    /// Whether a folder above `path` still has to be moved. Until then the
    /// database knows its contents under another name.
    pub fn waits_for_folder(&self, path: &Path) -> bool {
        path.ancestors().skip(1).any(|dir| {
            self.pending
                .get(dir)
                .is_some_and(|entry| entry.moved_from.is_some())
        })
    }

    /// The paths the database has for what was moved out.
    pub fn moved_out(&self) -> impl Iterator<Item = &Path> {
        self.pending
            .iter()
            .filter(|(_, entry)| entry.moved_out)
            .flat_map(|(path, entry)| [Some(path.as_path()), entry.moved_from.as_deref()])
            .flatten()
    }

    /// What was moved out of `path` has turned up elsewhere.
    pub fn found(&mut self, path: &Path) {
        if let Some(entry) = self.pending.get_mut(path) {
            entry.moved_out = false;
            entry.removed = false;
        }
    }

    /// Notifications were lost, perhaps the one saying where something went.
    pub fn forget_moved_out(&mut self) {
        for entry in self.pending.values_mut() {
            entry.moved_out = false;
        }
    }

    /// Whether `path`, or something in it, is still to be sent as a move.
    pub fn is_moving(&self, path: &Path) -> bool {
        self.pending.values().any(|entry| {
            let origin = entry.moved_from.as_deref().filter(|_| !entry.moved_out);
            origin.is_some_and(|from| from.starts_with(path) || path.starts_with(from))
        })
    }

    /// Queue a path nothing reported, such as the contents of a folder that
    /// arrived complete. An event already waiting for it is left alone.
    pub fn queue(&mut self, path: PathBuf, now: Instant) {
        self.pending.entry(path).or_insert(Pending::new(now));
    }

    /// Queue a folder missing at startup as deleted. A live event already
    /// waiting for the path is left alone.
    pub fn queue_deleted(&mut self, path: PathBuf, now: Instant) {
        self.pending.entry(path).or_insert(Pending {
            removed: true,
            ..Pending::new(now)
        });
    }

    /// Queue a file missing at startup as moved out, so a matching new file
    /// can be recognised as a rename and an unmatched one is deleted. A live
    /// event already waiting for the path is left alone.
    pub fn queue_missing_file(&mut self, path: PathBuf, now: Instant) {
        self.pending.entry(path).or_insert(Pending {
            moved_out: true,
            ..Pending::new(now)
        });
    }

    /// Put a change back that could not be sent. A newer event for the path
    /// keeps its own timing, but a deletion or rename is not forgotten.
    pub fn defer(&mut self, change: LocalChange, due: Instant) {
        let entry = self.pending.entry(change.path).or_insert(Pending {
            attempts: change.attempts,
            ..Pending::new(due)
        });
        entry.removed |= change.removed;
        entry.moved_out |= change.moved_out;
        if entry.moved_from.is_none() {
            entry.moved_from = change.moved_from;
        }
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
    /// What is inside a renamed folder waits until the folder has settled.
    pub fn take_ready(&mut self, now: Instant) -> Vec<LocalChange> {
        let mut ready = Vec::new();
        let unsettled: Vec<PathBuf> = self
            .pending
            .iter()
            .filter(|(_, entry)| entry.moved_from.is_some() && entry.due > now)
            .map(|(path, _)| path.clone())
            .collect();
        self.pending.retain(|path, entry| {
            let settled = entry.due <= now && !unsettled.iter().any(|dir| is_inside(path, dir));
            if settled {
                ready.push(LocalChange {
                    path: path.clone(),
                    removed: entry.removed,
                    moved_from: entry.moved_from.take(),
                    moved_out: entry.moved_out,
                    attempts: entry.attempts,
                });
            }
            !settled
        });
        ready.sort_by(|a, b| match (a.is_gone(), b.is_gone()) {
            (true, true) => b.path.cmp(&a.path),
            (false, false) => a.path.cmp(&b.path),
            (a, b) => a.cmp(&b),
        });
        ready
    }
}

fn is_inside(path: &Path, dir: &Path) -> bool {
    path != dir && path.starts_with(dir)
}

/// `path` with its leading `from` replaced by `to`, if it is there or below.
fn rebased(path: &Path, from: &Path, to: &Path) -> Option<PathBuf> {
    let rest = path.strip_prefix(from).ok()?;
    // Joining nothing would add a trailing slash.
    Some(if rest.as_os_str().is_empty() {
        to.to_owned()
    } else {
        to.join(rest)
    })
}

/// Follow a folder move the database has made.
pub fn rebase_origin(origin: &mut Option<PathBuf>, from: &Path, to: &Path) {
    if let Some(path) = origin.as_deref().filter(|path| is_inside(path, from)) {
        *origin = rebased(path, from, to);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{CreateKind, DataChange, RemoveKind};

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

    /// What notify reports for a rename inside the watched directory.
    fn rename(from: &str, to: &str) -> [Event; 3] {
        let kind = |mode| EventKind::Modify(ModifyKind::Name(mode));
        [
            event(kind(RenameMode::From), from),
            event(kind(RenameMode::To), to),
            event(kind(RenameMode::Both), from).add_path(PathBuf::from(to)),
        ]
    }

    /// Path, origin and whether it was removed, for everything that settled.
    fn settle_moves(events: &[Event]) -> Vec<(String, Option<String>, bool)> {
        let mut changes = LocalChanges::default();
        let now = Instant::now();
        for event in events {
            changes.feed(event, now);
        }
        let text = |path: PathBuf| path.to_str().unwrap().to_owned();
        changes
            .take_ready(now + Duration::from_millis(DEBOUNCE_MS))
            .into_iter()
            .map(|c| (text(c.path), c.moved_from.map(text), c.removed))
            .collect()
    }

    fn at(path: &str, origin: Option<&str>) -> (String, Option<String>, bool) {
        (path.into(), origin.map(Into::into), false)
    }

    #[test]
    fn a_rename_remembers_its_origin_through_every_further_rename() {
        let twice = [rename("/a", "/b"), rename("/b", "/c")].concat();
        assert_eq!(
            settle_moves(&twice),
            [at("/a", None), at("/b", None), at("/c", Some("/a"))]
        );
        let back = [rename("/a", "/b"), rename("/b", "/a")].concat();
        assert_eq!(settle_moves(&back), [at("/a", None), at("/b", None)]);
    }

    #[test]
    fn a_renamed_path_is_not_a_deleted_one() {
        let events = [
            vec![event(REMOVE, "/a"), event(CREATE, "/a")],
            rename("/a", "/b").to_vec(),
        ]
        .concat();
        assert_eq!(
            settle_moves(&events),
            [at("/a", None), at("/b", Some("/a"))]
        );
    }

    #[test]
    fn only_a_rename_without_a_destination_is_moved_out() {
        let [from, to, both] = rename("/a", "/b");
        let now = Instant::now();
        let later = now + Duration::from_millis(DEBOUNCE_MS);
        let moved_out = |events: &[&Event], lost: bool| {
            let mut changes = LocalChanges::default();
            for event in events {
                changes.feed(event, now);
            }
            if lost {
                changes.forget_moved_out();
            }
            let ready = changes.take_ready(later).into_iter();
            ready.filter(|c| c.moved_out).map(|c| c.path).collect()
        };
        let none: [PathBuf; 0] = [];
        let out: Vec<PathBuf> = moved_out(&[&from], false);
        assert_eq!(out, [PathBuf::from("/a")]);
        let out: Vec<PathBuf> = moved_out(&[&from, &to, &both], false);
        assert_eq!(out, none);
        // Notifications were lost, so the destination may be one of them.
        let out: Vec<PathBuf> = moved_out(&[&from], true);
        assert_eq!(out, none);
    }

    #[test]
    fn changes_inside_a_renamed_folder_follow_it() {
        let events = [
            vec![event(MODIFY, "/d/edit"), event(REMOVE, "/d/gone")],
            rename("/d/x", "/d/y").to_vec(),
            rename("/d", "/e").to_vec(),
            // Moved out of the folder after it got its new name.
            rename("/e/z", "/z").to_vec(),
        ]
        .concat();
        assert_eq!(
            settle_moves(&events),
            [
                at("/d", None),
                at("/e", Some("/d")),
                at("/e/edit", None),
                at("/e/x", None),
                at("/e/y", Some("/d/x")),
                at("/e/z", None),
                at("/z", Some("/d/z")),
                ("/e/gone".into(), None, true),
            ]
        );
    }

    #[test]
    fn the_contents_of_a_renamed_folder_wait_for_it() {
        let mut changes = LocalChanges::default();
        let start = Instant::now();
        let window = Duration::from_millis(DEBOUNCE_MS);
        changes.feed(&event(MODIFY, "/d/a"), start);
        for event in rename("/d", "/e") {
            changes.feed(&event, start + window / 2);
        }
        assert!(changes.waits_for_folder(Path::new("/e/a")));
        assert!(!changes.waits_for_folder(Path::new("/e")));
        assert!(changes.take_ready(start + window).is_empty());

        // Still so after the folder could not be sent.
        let ready = changes.take_ready(start + window * 2);
        let folder = ready.into_iter().find(|c| c.moved_from.is_some()).unwrap();
        changes.defer(folder, start + window * 9);
        changes.queue("/e/a".into(), start);
        assert!(changes.take_ready(start + window * 8).is_empty());
        assert_eq!(changes.take_ready(start + window * 9).len(), 2);
    }

    #[test]
    fn origins_follow_a_folder_the_database_moved() {
        let mut changes = LocalChanges::default();
        let now = Instant::now();
        for event in rename("/d/x", "/z") {
            changes.feed(&event, now);
        }
        changes.folder_moved(Path::new("/d"), Path::new("/e"));
        let ready = changes.take_ready(now + Duration::from_secs(1));
        assert!(
            ready
                .iter()
                .any(|c| c.path == Path::new("/z")
                    && c.moved_from.as_deref() == Some("/e/x".as_ref()))
        );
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

    #[test]
    fn sync_dir_marker_is_ignored_as_transient() {
        assert!(is_transient_name(SYNC_DIR_MARKER));
        assert!(is_transient_name(&format!("{SYNC_DIR_MARKER}.tmp")));
        let marker = Event::new(EventKind::Create(CreateKind::File))
            .add_path(PathBuf::from("/sync").join(SYNC_DIR_MARKER));
        assert!(should_ignore_event(&marker));
    }

    #[test]
    fn offline_queue_helpers_preserve_existing_events_and_order_deletes_last() {
        let mut changes = LocalChanges::default();
        let now = Instant::now();
        // A live create already pending must not be overwritten as missing.
        changes.feed(&event(CREATE, "/sync/live.txt"), now);
        changes.queue_missing_file(PathBuf::from("/sync/live.txt"), now);
        changes.queue_deleted(PathBuf::from("/sync/live.txt"), now);
        changes.queue_missing_file(PathBuf::from("/sync/gone.txt"), now);
        changes.queue_deleted(PathBuf::from("/sync/gone_dir"), now);
        changes.queue_deleted(PathBuf::from("/sync/gone_dir/sub"), now);
        changes.queue(PathBuf::from("/sync/new.txt"), now);

        let ready = changes.take_ready(now + Duration::from_millis(DEBOUNCE_MS));
        let summary: Vec<_> = ready
            .iter()
            .map(|c| (c.path.to_str().unwrap(), c.removed, c.moved_out))
            .collect();
        assert_eq!(
            summary,
            [
                ("/sync/live.txt", false, false),
                ("/sync/new.txt", false, false),
                ("/sync/gone_dir/sub", true, false),
                ("/sync/gone_dir", true, false),
                ("/sync/gone.txt", false, true),
            ]
        );
    }
}
