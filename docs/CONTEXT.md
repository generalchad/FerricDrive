# CONTEXT

The current FerricDrive architecture and behavior. This document explains where
responsibility lives and the important non-obvious invariants; it is not a
second copy of every Rust field or CLI option.

## 1. What FerricDrive is

FerricDrive is a Linux-native OneDrive client. It authenticates to Microsoft
Graph, records remote metadata in SQLite, downloads or uploads content, and can
present Files On-Demand through FUSE. A daemon is the long-running owner. A
session D-Bus service lets the tray, flyout, and `odctl` inspect and control it.

The executable and service names still use the historical `onedrive-*` naming:
`onedrive-daemon`, `onedrive-flyout`, `odctl`, and
`onedrive-linux.service`.

## 2. Current status

The repository implements:

- device-code and browser/PKCE OAuth authentication;
- Microsoft Graph delta polling and resumable transfers;
- full local sync and FUSE-backed Files On-Demand;
- selective top-level folders and filename exclusions;
- pinning, cache limits, free-space, and upload retry persistence;
- conflict preservation, QuickXorHash download validation, and ETag upload
  preconditions;
- a system tray, egui flyout, graphical settings, and `odctl`;
- Dolphin xattr-based state overlays and right-click actions.

The system is pre-1.0 and needs real-account dogfooding before stability and
cross-distribution support should be treated as broad production support.
Failures and unfinished release/product work are tracked in `ROADMAP.md` and
`TASKS.md`.

The long-term architecture will preserve the current separation while adding
two explicit boundaries:

- a provider adapter contract above `sync-engine`, so Graph is one
  implementation rather than a dependency of synchronization and VFS policy;
- a platform filesystem integration boundary, so Linux FUSE can later be
  complemented by the Windows Cloud Files API without duplicating provider or
  reconciliation logic.

These are planned boundaries, not existing abstractions. The current code is
intentionally documented as OneDrive-specific until their migrations and
behavior-preserving extraction are complete.

## 3. Architecture

```text
                tray / flyout / odctl
                        |
                     session D-Bus
                        |
                     daemon
                    /   |   \
            sync-engine vfs tray
                 \       /
                graph-client
                     |
             Microsoft Graph
```

### Crate responsibilities

| Crate | Responsibility |
| --- | --- |
| `graph-client` | OAuth tokens, browser and device-code flows, Graph models, delta requests, uploads/downloads, retry and integrity checks. |
| `sync-engine` | Configuration, SQLite, item state/events, delta reconciliation, local watcher, upload queue, pinning, cache policy, and sync orchestration. |
| `vfs` | Linux FUSE filesystem, inode/handle tables, cache hydration, writes, delete/rename behavior, xattrs, local modes, and symlinks. |
| `daemon` | First-run setup, authentication, engine startup, mount lifecycle, D-Bus, notifications, tray integration, and signal shutdown. |
| `tray` | StatusNotifier tray, menu actions, icon state, flyout launch, and folder opening. |
| `flyout` | egui status UI, storage/actions, recent activity, sign-in, and settings. |
| `cli` | `odctl` D-Bus client and local pin-status queries. |

`graph-client` and `sync-engine` own reusable behavior. The binaries are
integration surfaces. `vfs` bridges SQLite state and Graph to kernel-visible
filesystem operations but does not own remote sync policy.

The near-term evolution of this graph is:

```text
                tray / flyout / CLI
                        |
             platform control adapter
                        |
                      daemon
                    /       \
             sync-engine   platform services
                |               |
                |        platform filesystem
                |
         provider contract
         /              \
  graph-client    future providers
```

Graph-shaped models must be translated at the provider boundary before entering
the provider-independent engine. Persisted item IDs must be scoped by provider,
account, and remote root; a bare remote ID is not globally unique.

## 4. State and persistence

Default XDG locations are:

| Data | Location |
| --- | --- |
| Configuration | `$XDG_CONFIG_HOME/onedrive-linux/config.toml` |
| OAuth tokens | `$XDG_CONFIG_HOME/onedrive-linux/tokens.json` |
| SQLite database | `$XDG_DATA_HOME/onedrive-linux/sync.db` |
| On-demand cache | `$XDG_CACHE_HOME/onedrive-linux/files` |
| PID file | runtime directory or cache fallback, `onedrive-linux.pid` |
| Default mount/sync directory | `~/OneDrive` |

The config owns the sync directory, client ID, tenant, exclusions, selected
folders, transfer settings, on-demand mode, cache size, debounce duration, and
authentication preference.

`Database` opens SQLite in WAL mode. Its persistent tables cover items, delta
links, selective-sync exclusions, upload retries and sessions, local POSIX
modes, local-only symlinks, the local file fingerprints of full local sync
(`local_files`), the sync-root marker (`local_sync_root`), and locally kept
paths (`kept_local`). A process should never edit the database
directly while the daemon is running.

On open, SQLite’s `user_version` selects ordered migrations. Empty and
unversioned databases start at zero. Schema changes and version updates
commit together. On failure, keep the database, WAL and cache intact, correct
the reported problem and restart to retry. If the database is newer than the
binary, use a compatible build. Never reset the version to force a downgrade.

`local_files` (schema version 5) records, per item, the size, mtime and
QuickXorHash of the local bytes full local sync last sent or received. A
trigger on `items` removes the record with its row, so every deletion path
stays correct. `verified` is 1 when Graph is known to hold exactly those bytes,
and 0 when they were sent but Graph reported different content (some accounts
rewrite Office files on upload). Only verified records count as recoverable.
The table is additive: version 4 data is untouched, and a missing record is
safe, since decisions then fall back to the hash Graph reported.

Schema version 6 adds two additive tables for full local sync across restarts.
`local_sync_root` pairs the database with a hidden `.ferricdrive-sync` marker
file inside `sync_dir` (random hex token, ignored by the watcher) so an
unmounted or replaced disk cannot look like offline deletions. `kept_local`
records files and folders intentionally left on disk when their `items` row
was removed or moved away (for example, a modified file kept after a remote
deletion or a leftover old copy after a remote move), together with the last
observed size, mtime and QuickXorHash for regular files. Triggers on `items`
clear a `kept_local` entry as soon as that path becomes tracked again.
If `.ferricdrive-sync` is missing or mismatched while `local_sync_root` is
set, full local sync pauses offline scans and deletes until the original sync
directory returns rather than deleting remote content or overwriting the
marker.

`SyncState` is the cross-layer state vocabulary: synced, syncing, error,
local-only, cloud-only, conflict, pinned, and partial. The FUSE xattr maps
these states to Dolphin overlay values. The stored string values are a
compatibility boundary for the database and D-Bus clients.

## 5. Authentication and Graph

`AuthManager` requests `Files.ReadWrite.All`, `offline_access`, and `User.Read`.
Tokens are stored with restrictive permissions. `auto` chooses browser
authorization when a graphical display is present and device-code otherwise.
Browser authorization uses PKCE with a localhost callback.
The intended account scope includes personal Microsoft accounts and Microsoft
365 work or school accounts, subject to registration and tenant policy.
`common` can address both with a matching registration. Manual setup defaults
to `common` on an explicit blank answer. Automatic setup keeps the Azure CLI
tenant ID. It registers the native-client redirect and `http://localhost`
as public-client redirects. The browser callback adds its ephemeral port
at sign-in. A random suffix on the display name avoids Azure CLI's
[update of a matching registration](https://github.com/Azure/azure-cli/blob/dev/src/azure-cli/azure/cli/command_modules/role/custom.py#L857-L891).

Registration or permission failure leads to [manual setup](TOOLS.md#1-build-and-run)
without automatically retrying creation. Admin consent failure is reported
and sign-in can still proceed subject to tenant policy. Setup only creates
a new config after registration or complete manual input and leaves tokens alone.
One profile has one token set and database; neither simultaneous accounts nor
safe account switching within existing state is implemented.

`GraphClient` uses Microsoft Graph v1.0. It retries selected transient Graph and
network failures with exponential backoff. Throttling honors `Retry-After`
delay-seconds or HTTP dates, clamps delays to one hour, defaults to 30 seconds
when a 429 header is absent or invalid, and spends at most 120 seconds of
server-requested waiting per request or upload chunk. Exhausted throttling
returns `RateLimited` carrying the server delay instead of sleeping
indefinitely. A 401 gets one token refresh per request independent of earlier
retries. Item names are encoded when used as Graph path segments.

Delta sync first resolves the drive root and reuses the persisted delta link.
A `410 resyncRequired` clears that link and retries as a full delta. A full
response is also the opportunity to reconcile missing items for selected-folder
and exclusion rules. Incomplete pages, repeated page links and invalid items
abort the listing before applying changes. Placeholder writes use bounded
transactions. The cursor advances only after processing and reconciliation
succeed. A failed batch rolls back and the next poll replays from the last
valid cursor, or starts a full listing after a 410. Earlier committed batches
can be seen during replay. The complete Graph listing still fits in memory
only up to the host's capacity. Both sync modes prune idle transfer locks
during cleanup. See the [recovery guide](TOOLS.md#8-recovering-sync-state-and-sign-in).

Downloads use a temporary/partial file and atomic completion. QuickXorHash is
checked when Graph supplies it. Full local sync verifies the download in a
staging file before it touches the local file.
Large files use upload sessions above 4 MiB;
session URLs are persisted so an interrupted upload can resume while Graph
still accepts the session.

## 6. Sync modes

### Files On-Demand

This is the default. Remote metadata appears in the FUSE mount and files report
their real cloud size while content remains outside the mount in the cache.
Reading a cloud-only file hydrates it before the VFS answers the operation.
The operation returns an error rather than partial or incorrectly sized content
when hydration cannot complete.

FUSE records a pending edit in SQLite before writing the cache. The last
dirty handle's close starts a quiet period (900 seconds by default).
The in-memory timer and the retry worker share one durable queue entry.
Shutdown flushes timers and waits up to 60 seconds. On restart, closed
edits enter bounded retry with the original revision precondition. An
interrupted open write may be incomplete, so the worker preserves it for
manual export through `odctl recover-upload`. Queue entries created by
older versions remain retries after migration.

Pinning is asynchronous: a D-Bus call queues work. A folder pin downloads all
applicable descendants and marks them protected from eviction. Unpinning
converts eligible items back to cloud-only.

The cache limit is enforced with LRU candidates. Automatic eviction protects
files used within the last hour, pinned files, temporary download parts, and
files backing queued uploads. Explicit **Free up space** removes the age grace
but keeps the other protections, so the cache can legitimately remain above a
configured limit.

### Full local sync

With `on_demand = false`, the sync directory contains downloaded files and the
local watcher observes ordinary filesystem changes, uploading selected,
non-excluded files. This mode does not mount FUSE.

A filesystem event only queues its path. Once the path has been quiet for half
a second the disk and the tracked row decide what to send, because a save can
arrive as open, modify, close or as delete, create. A path is treated as
deleted only if a delete was reported or it was moved out of the sync directory,
it is still missing, and the sync directory itself is there.

Moving a file or folder out, including to the desktop trash, deletes it from
OneDrive like any other local delete. The watcher then reports only the old name
of a rename. The same happens if a file moves into a folder too new to be
watched, so such a deletion waits until new folders have been listed. A new file
with the size and nanosecond mtime of exactly one missing file is taken for that
file, and the item moves instead. If notifications were lost, nothing counts as
moved out. Renaming to an excluded name or into an unselected folder is not
moving out: the item stays on OneDrive.

A rename inside the sync directory is sent as a move, so the item keeps its ID,
sharing links and version history. The queue remembers where a path came from,
through several renames, and changes waiting inside a renamed folder follow it
and wait until it has moved. The move is sent only if the old path is gone from
disk, which keeps an app that saves by renaming the original to a backup from
moving the item. Renaming over another tracked file sends the content to that
item instead, and once it has arrived the item from the old path is deleted.

The move carries the last known ETag. If OneDrive refuses it, the item is looked
up: new content does not stop the move, but the row then keeps its old revision
so that the next delta still downloads that content. If the item was moved or
deleted on OneDrive, or the name is taken there, it is left alone and the local
file or folder is sent as new. An unsent edit is uploaded right after the move.

Every download and remote folder is a local change too, so a file is hashed and
sent only if OneDrive does not already have those bytes, and a tracked folder is
never created again. New folders are created before their contents, and their
contents are read from disk, because nothing reports files that were moved in
with their folder or written before the watch was in place. A folder that
already exists on OneDrive is adopted. A new file is created with a
precondition, so it cannot replace one of the same name that this device has
not seen; the next delta settles both under the content rules below. Symlinked
folders and everything inside an excluded folder are not sent.

Changes that cannot be sent wait in memory. While paused they keep
accumulating and are sent on resume. Being offline, throttled or signed out
holds everything without costing attempts; any other failure is retried with
the upload queue's backoff and given up after eight attempts, with the item in
error and the local file untouched. A conflict is not retried, since the next
delta settles it. At startup, and when the kernel drops notifications, full local sync checks
the sync directory against SQLite once the `.ferricdrive-sync` marker matches
`local_sync_root`. It queues edited tracked files, newly created files and
folders, missing tracked files (matched against unique new files with the same
size and nanosecond mtime as renames, otherwise deleted against their ETag),
and missing tracked folders (deleted item by item). Paths recorded in
`kept_local` are skipped so files kept after a remote deletion are not
re-uploaded unless their bytes later change; kept folders are not recreated
remotely, though new or edited files inside them are still sent. Vanished
`kept_local` entries are pruned. On the first start after upgrading from a
version without a marker, the marker is written only if at least one tracked
item exists on disk, and offline deletes are skipped for that single boot.
If the marker is missing or mismatched, or `sync_dir` changed, offline sync
and live deletes pause with an error until the sync directory is mounted
again, when the watcher is re-established. Renames and deletions that were
still waiting in memory when the daemon stopped are recovered by the next
startup scan.

A local delete is sent with the last known ETag. If OneDrive has a newer
revision, that revision stays and the next delta downloads it. Folders go after
their contents, and only once OneDrive lists them as empty: a folder holding
items this device never had, or excludes, is kept and created again locally. A
refused delete keeps its row with an error. `local_layout` is held while the
engine itself moves or removes local copies of items that still exist on
OneDrive, so the watcher cannot mistake that for a deletion.

The sync directory holds the user's real files, so one rule governs every
remote change: local bytes are replaced or removed only when OneDrive can give
them back, meaning their QuickXorHash equals the last version synced or the
incoming one. Anything unknown counts as unsent and is kept: unreadable, a
symlink, a directory where a file is expected, or a file whose size or mtime
moved while it was hashed. Timestamps never decide; they only guard a hash
against a file that changed while being read.

The last synced version is the verified `local_files` record (written after
each download and upload), else the hash Graph reported. An upload takes its
record before reading the file, and records nothing if the file moved during
the upload, so a later edit is never mistaken for the sent version.

For an incoming file, under the item lock:

1. The tracked row is at this path, has the same ETag, and the file exists:
   refresh metadata only. A full resync lists everything and must not read it
   all.
2. The local hash equals the incoming hash: adopt it without downloading.
3. The tracked row is at this path, OneDrive's content is unchanged (same hash,
   or same cTag when a hash is missing) and the file exists: update the row
   only. A local edit stays pending.
4. Otherwise download to a hidden `.ferricdrive-<id>.part` file beside the
   destination. The watcher ignores it and an interrupted transfer resumes it.
   A hash mismatch deletes it and leaves the local file alone. At commit the
   local file is hashed again and replaced only if its hash is the last synced
   one or the incoming one; otherwise it is first renamed to a conflict copy.

Rules 1 and 3 require the row's own path because after a remote rename the file
at the new path may be an unrelated user file. Rule 4 then keeps it.

Conflict copies are `{stem}_conflict_{timestamp}`, with a counter when the name
is taken, and are never overwritten. A failed download leaves the local file
where it was and the next delta replays the item.

A remote delete removes a file only if its hash is the last synced one;
otherwise the file stays, its row is dropped and the item reports local-only.
A folder delete removes the tracked, unmodified files below it, then the
directories left empty, deepest first, and never recurses. Untracked, modified
or symlinked content keeps its folder. Rows below it are dropped together,
except items with a queued upload. Kept files are not uploaded by the delete;
the watcher handles them when they next change.

Renames and moves on OneDrive are followed here, so no clean copy is left at
the old path (it would otherwise be seen as a new file). The filesystem moves
first, the database second, and every step is a no-replace rename, so a replay
of the same delta finishes whatever a crash interrupted.

- A file moves to its new path, creating parent folders, and the content rules
  then run there. An unsent edit travels with the file and stays pending.
- If the new path is taken, the content rules run there first (an unrelated
  file there becomes a conflict copy). Then the old copy is removed only if its
  hash is the last synced one; otherwise it stays untracked and reports
  local-only.
- A folder is renamed together with the paths of everything below it in one
  transaction. Graph reports only the folder, not its children. If both
  folders exist, entries move one at a time without replacing anything; what
  cannot move stays under the old folder and its row is dropped.
- An item moved out of the selected folders follows the remote-delete rule
  for its old local path, after the whole delta, since a later entry can move
  it back.

A parent directory replaced by a symlink is not detected.

## 7. Selective sync and exclusions

`sync_folders` selects top-level remote folders. If non-empty, unselected items
are not recorded in the mount/database by the delta path and are left untouched
in OneDrive. Selection is applied before workers start and checked again on
mount operations and explicit uploads. Moving an item outside the selection
on OneDrive removes its stale listing while preserving queued edits. Full local
sync also removes the unmodified local copy and keeps the rest. A blocked
mount operation returns permission denied before any Graph mutation.

`excluded_patterns` filters local and remote names. Matching is
case-insensitive, and FUSE enforces exclusions even though the ordinary local
watcher is not active in on-demand mode. Excluding a path never means deleting
its remote counterpart.

## 8. Uploads, retries, and conflicts

An atomic save over a clean OneDrive file retargets the local edit and its
queue entry in one transaction. It inherits the destination's ETag and pin.
The remote file stays in place until a conditional upload succeeds. A busy
destination, an already uploading source, a missing revision or two remote
identities prevent replacement. Keep the draft and retry after sync or save
under a new name. A pending replacement must finish before another rename.

Full local sync keeps a conflict as a renamed local copy beside the downloaded
version; see [Full local sync](#full-local-sync).

Ordinary updates use the recorded ETag in `If-Match`. A Graph precondition
failure is a conflict, not permission to overwrite. FUSE and the retry worker
save a separate private snapshot for each conflict. The stopped-upload record
keeps the original mount path so `GetConflicts` can report it after a delta,
cache eviction or restart. Export removes just that version from the active
conflict list and leaves its recovery record intact. An existing remote
item becomes a placeholder after preservation. If the competing delta has
already passed, opening the placeholder refreshes the revision and size.
Older conflict files in the cache remain protected.

Failed FUSE uploads enter the SQLite retry queue. The daemon drains up to
eight due entries every 15 seconds with exponential delays, extended when
Graph supplies a longer `Retry-After`. A throttled pass stops after that entry
so remaining due entries keep their attempts, and the retry loop waits for the
server delay before its next pass. FUSE closes and delta polling likewise wait
for the larger of their normal delay and any server `Retry-After`. After eight
attempts, or sooner for an unavailable source or a conflict during retry,
it tries to save a private snapshot in `recovery/` beside the database.
A single transaction moves the record into failure history, clears its
session and marks the item as an error. Only then does it emit `UploadFailed`.
A failed transaction leaves the queue intact. If the snapshot fails, cache
cleanup and unpin protect the original source while it exists. FUSE must
secure a snapshot before modifying or removing that source.

The additive D-Bus methods `FailedUploads` and `RecoverUpload` list stopped
uploads in pages of 50 and export a copy to a new file outside the sync
directory. Export waits for the copy to finish and leaves history intact.
Neither command contacts Graph. Older clients can still control sync.

`GetConflictDetails` pairs each active conflict with its existing recovery
ID and original location, newest first, up to 50 entries. Callers can
include older cache copies without recovery IDs (reported as zero).
The existing `GetConflicts` reply is unchanged. An unavailable snapshot
has an empty copy path. A failed query returns a D-Bus error to the new
client so that a missing list cannot be mistaken for a clean state.

The flyout checks saved conflicts independently of item state counts.
Only the legacy lookup depends on an item still showing a conflict.
Older daemons fall back to `GetConflicts` without guessing IDs from paths.
The editor keeps the selected ID across refreshes and waits for the
daemon's export reply on a worker thread before confirming success.

Small uploads use a normal Graph upload. Large uploads remember the Graph
upload-session URL and resume from the returned offset if the session remains
valid; a throttled probe keeps the session instead of restarting it. Expired
sessions restart from byte zero.

## 9. FUSE details

`OneDriveFS` maintains:

- in-memory inode lookup/reference counts, dropped on FUSE `forget`;
- open cache-backed file handles;
- dirty handles that need upload behavior;
- item ID/inode maps;
- a bounded 15-second folder-state cache for overlays;
- locally persisted POSIX modes;
- local-only symlink records.

Folders aggregate descendant state for file-manager overlays. The
`user.onedrive.syncstate` xattr is the contract with the Dolphin plugin. The
current values are guarded by `crates/vfs/tests/xattr_states_have_overlays.rs`.

FUSE local modes and symlinks are local metadata; OneDrive does not receive
them as equivalent Graph properties.

`prepare_mountpoint` moves pre-existing contents to a backup when switching to
the FUSE mount; it must never simply delete the old directory.

## 10. Daemon and process lifecycle

At startup the daemon:

1. creates a single-instance PID guard;
2. runs first-use Azure application setup when config is missing;
3. loads config, checks the sync directory and authenticates;
4. opens SQLite and starts the sync engine;
5. mounts FUSE when on-demand is enabled;
6. starts the tray, event collectors, D-Bus, and notifications;
7. waits for SIGINT/SIGTERM.

The daemon holds an exclusive lock on the per-user PID file. It checks
existing records for compatibility with older daemons. A live or uncertain
PID stops startup. Shutdown flushes debounced edits for up to 60 seconds,
unmounts the session, clears the PID and explicitly releases the lock while
retaining the file. A newly spawned process can briefly inherit the file
descriptor without blocking a clean restart.

Startup only detaches a disconnected FUSE mount with the FerricDrive source
and current user ID at the configured path. It rechecks the kernel mount ID
before invoking `fusermount3`. Foreign, unmarked, active, nested or stacked
mounts stop startup before directory preparation. A crash leaves recovery
to the next start instead of running a path-based unmount from a panic hook.

The archive installer uses the shipped systemd user unit and checks
enablement and activation separately. A failed check leaves installed files
in place. Inspect the user manager before retrying startup. Files-only
installation skips manager operations and preserves existing enablement.

Tray startup failure is non-fatal in a headless environment. D-Bus failure is
logged; the sync daemon can continue, but `odctl` and the UIs cannot control it.

## 11. D-Bus and user controls

The daemon claims `com.onedrive.linux1` at `/com/onedrive/linux1`, interface
`com.onedrive.linux1`. The API exposes status, pause/resume, bounded attention
items, recent activity, progress, quota, cache, pin/conflict lists, folder
selection data, authentication state, and control methods.

The additive `GetMetrics` method returns a fixed tuple of unsigned counts
from SQLite, the live inode tables, cache metadata and a process-local poll
counter. It makes no Graph requests. The activity collector subscribes before
polling starts, discards stale progress on lag or failure and resumes with
the surviving events. Recent activity remains limited to 20 distinct paths.

Large list operations are bounded or represented as aggregate counts so polling
the tray/flyout does not send the full item table over D-Bus. Pin/unpin and
force-sync spawn work and return immediately; callers must observe later state
for completion.

`odctl sync PATH` requires one regular file. The CLI resolves relative paths
and rejects missing files and directories before connecting. The existing
`ForceSync` method also checks the absolute file path before dispatch. Its
reply acknowledges the request. Later success or failure appears in activity.

## 12. Known limitations

- First-run Azure application setup and installer behavior remain dependent on
  external CLI/portal availability and user permissions.
- Recovery snapshots retain unsent data outside the cache budget. There is
  no automatic expiry. Missing source bytes cannot be reconstructed.
- Cache limits can be exceeded by protected/recent content.
- FUSE operations surface whole-file hydration/download failure; no partial
  content is presented.
- The published `v0.16.0` release predates signing. The release workflow signs
  subsequent archives with Sigstore keyless identity and publishes a bundle.
  Remote installs require Cosign and reject missing or invalid signatures and
  mismatched checksums before extraction. Release discovery and downloads
  reject redirects to non-HTTPS URLs. `install.sh --local` remains for trusted
  local builds.
- Desktop integration varies by distribution and StatusNotifier implementation.
- Real-account, long-running, offline/reconnect, and large-drive validation is
  still an ongoing acceptance activity.
- The current engine, VFS, configuration, and schema are OneDrive-shaped;
  provider/account identity and a provider abstraction are not implemented.
- The Linux FUSE implementation is not portable to Windows; Windows placeholder
  behavior and shell integration require a separate platform backend.

## 13. Glossary

- **Delta:** Graph's incremental change stream for a drive.
- **FUSE mount:** the filesystem shown at the sync directory in on-demand mode.
- **Hydration:** downloading a cloud-only item's content into the cache.
- **Placeholder:** database-backed file metadata whose content is not cached.
- **Pinned:** an item the user asked to remain available on this device.
- **Unsent edit:** local content protected because OneDrive has not accepted it.
- **ETag:** Graph's revision token used by update preconditions.
- **QuickXorHash:** Microsoft Graph's content hash used to verify downloads.
