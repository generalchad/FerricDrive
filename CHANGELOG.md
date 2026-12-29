# Changelog

Notable user-visible FerricDrive changes, newest first. The format follows
[Keep a Changelog](https://keepachangelog.com/) and release versions follow
[Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added

- `odctl conflicts` lists active Files On-Demand conflicts with recovery
  IDs and original paths, including multiple edits of the same file.
- The flyout can save a local copy of a conflicting edit even after the
  original item has moved or returned to a healthy sync state.

### Fixed

- New Azure CLI registrations include the localhost redirect for browser
  sign-in. First-run setup explains device-code sign-in and how to choose
  a tenant for personal and work or school accounts.

- Full local sync uploads files that are edited in place. Such edits could be
  missed entirely before.

- Full local sync keeps local changes that could not be sent at once. Changes
  made while paused go out on resume, failed ones are retried, and files edited,
  created, renamed, or deleted while FerricDrive was not running are synced at
  the next start. A hidden `.ferricdrive-sync` marker prevents an unmounted
  disk from looking like deletions, and files kept after a remote deletion are
  not re-uploaded unless you edit them again.

- Full local sync no longer sends files and folders back right after
  downloading them, which could create duplicate folders on OneDrive. Folders
  moved into the sync directory are uploaded with their contents, and a new
  file no longer replaces one of the same name on OneDrive that had not been
  synced yet.

- Full local sync no longer deletes a file from OneDrive when an app saves it
  by deleting and recreating it. Deleting a file or folder locally now leaves
  anything on OneDrive that is newer or was never synced to this device, and
  brings it back.

- Full local sync sends local renames and moves as moves. The item keeps its
  sharing links and version history, instead of being uploaded again while the
  old one stayed on OneDrive.

- Moving a file or folder out of the sync directory in full local sync, for
  example to the desktop trash, now deletes it from OneDrive. It used to stay
  there and come back later. A version on OneDrive that is newer than yours is
  kept. To keep a file on both sides, copy it out instead of moving it.

- Full local sync follows renames and moves made on OneDrive: the local file
  or folder moves with them instead of leaving the old copy behind. Anything
  already at the new name is kept, and edited files stay untouched.

- `chmod` on a file that is still uploading no longer gets lost when the
  upload finishes at the same moment.

- Full local sync no longer overwrites or deletes local changes OneDrive has
  not received. A changed file is replaced only if it is still the version
  that was downloaded or uploaded; otherwise your copy is kept as a
  `_conflict_` file. A file deleted on OneDrive is removed only if it is
  unchanged, and a deleted folder keeps any new or edited files. Downloads are
  checked before they replace anything.

- Graph throttling now honors `Retry-After` delays within a bounded wait and
  finite retry budget. Upload retries, saved upload sessions, and delta polling
  preserve local edits and resume without restarting transfers when OneDrive
  rate-limits requests.

## [0.17.0] - Unreleased

### Security

- The release workflow signs archives with Sigstore keyless identity.
  Remote installs now require Cosign and verify the release workflow identity
  and SHA-256 checksum before extraction. Local `--local` installs are
  unchanged.
- Release discovery and downloads reject redirects to non-HTTPS URLs.

## [0.16.0] - 2026-12-16

### Added

- `odctl metrics` reports item, inode, cache, upload and poll counts without
  listing files or accounts. The flyout keeps receiving activity after large
  bursts of changes.

- `odctl failed-uploads` lists stopped uploads. `odctl recover-upload`
  saves a local copy without overwriting an existing file or contacting OneDrive.

### Changed

- `odctl sync` requires a file path and reports that the background upload
  was requested. Directories are rejected.

- Sync database upgrades now roll back on failure. FerricDrive refuses to
  open a newer schema and asks for a compatible build.

### Fixed

- The installer uses the packaged systemd unit and checks login startup
  and current service activity separately. Files-only installs leave the
  user manager alone.

- Incomplete OneDrive listings no longer trigger deletion reconciliation.
  Failed sync batches retry from the last valid checkpoint. Full local sync
  releases idle transfer locks after successful polls.

- The installer downloads tagged FerricDrive releases and uses the icons
  from the same archive. It rejects invalid tags and mismatched checksums.

- Files On-Demand rejects changes outside selected folders. Selected folders
  with non-ASCII names keep their children across restarts.

- A clean daemon restart now releases the PID lock even when another process
  briefly holds a copy of the file descriptor.

- Files On-Demand atomic saves now check the destination revision and keep
  the remote file intact on failure. Unsafe replacements return an error so
  the draft can be saved separately.

- Files On-Demand protects pending edits from cache cleanup and retries
  closed edits after a restart. Interrupted writes are available for review
  through `odctl failed-uploads`.
- Repeated Files On-Demand conflicts now keep separate private copies.
  Use `odctl failed-uploads` and `odctl recover-upload` to export each
  version even after cache cleanup or restart.
- Startup now locks the PID file and recovers disconnected FerricDrive
  mounts owned by the current user. Ambiguous mounts and PIDs stop startup
  for inspection.

### Security

- Updated bundled SQLite, TLS, JSON and URL dependencies to address
  RustSec advisories. The sync database schema is unchanged.

### Documentation

- Added an engineering, architecture, planning, task, and tooling documentation
  structure and aligned the user documentation with implemented behavior.
- Documented the staged path from Linux OneDrive parity through a
  provider-independent engine, additional Linux providers, and Windows
  platform support.

## [0.15.0] - 2026-09-12

### Added

- End-to-end FUSE mount, read, write, and upload round-trip coverage.
- Resumable large-file uploads and downloads.
- Durable upload retry queue with exponential backoff.
- Pin/unpin controls, cache usage, free-space actions, and conflict reporting in
  the desktop UI and through D-Bus.
- Graphical settings, browser/device-code authentication choices, recent
  activity, and storage quota display.
- Selective top-level-folder sync and exclusion patterns in Files On-Demand.
- Dolphin synchronization-state emblems and a service menu.

### Changed

- Files On-Demand edits wait for a quiet period before upload, reducing races
  with atomic saves and temporary files.
- Cache eviction uses least-recently-used candidates while protecting pinned
  files and unsent edits.
- FUSE reports real cloud sizes without allocating those sizes locally.
- Status and quota UIs use bounded/cached data instead of shipping the complete
  item table over D-Bus or repeatedly calling Graph.

### Fixed

- Prevented switching to Files On-Demand from deleting existing sync-directory
  content.
- Prevented full-delta reconciliation from deleting local-only items with
  queued uploads.
- Preserved atomic-save targets, deletes during uploads, local POSIX modes,
  and conflict copies.
- Added upload ETag preconditions and made QuickXorHash download mismatches
  fail.
- Fixed local watcher handling for access events, atomic renames, and common
  editor temporary files.
- Enforced case-insensitive exclusions and pruned unselected OneDrive folders.

## Earlier history

FerricDrive evolved from OneDrive for Linux. `DEVLOG.md` retains detailed
historical investigation notes; this changelog starts at the current
documentation baseline.
