# ROADMAP

The live FerricDrive plan. Detailed historical work lives in `DEVLOG.md` and
git history. Ready implementation slices live in `docs/TASKS.md`.

## 1. Vision

Provide a dependable, native Linux OneDrive client that behaves like part of
the desktop: Files On-Demand, clear sync state, safe uploads, recoverable
conflicts, and control from the file manager, tray, CLI, and systemd service.

## 2. Decisions locked

1. **User data wins.** Preserve local content when the server and local state
   disagree. Never hide an uncertain delete or upload as success.
2. **Seven-crate split.** Graph, sync policy, FUSE, daemon, tray, flyout, and CLI
   keep separate responsibilities.
3. **XDG user-level state.** Runtime/config/cache/data belongs to the user and
   not to a privileged service.
4. **Async desktop commands.** Pin/unpin/sync controls acknowledge queued work;
   completion is reported as state.
5. **D-Bus is the control boundary.** UI and CLI clients do not reach into the
   sync engine process directly.
6. **OneDrive identity is retained in compatibility surfaces.** Existing
   executable, service, D-Bus, and data-directory names may outlive repository
   branding and require migration rather than an abrupt rename.
7. **Checksums are not signatures.** Releases remain unsigned until publisher
   identity and verification are implemented end to end.

## 3. Current milestones

| Milestone | Status |
| --- | --- |
| M0 - Graph, OAuth, local state | done |
| M1 - Delta and full local sync | done |
| M2 - FUSE Files On-Demand | implemented; real-account acceptance ongoing |
| M3 - Safe transfer recovery | implemented; conflict/retry edge acceptance ongoing |
| M4 - Desktop and CLI controls | implemented |
| M5 - Packaging and release provenance | partial |
| M6 - Long-running reliability and recovery | planned |
| M7 - Broad platform/install support | planned |

### M0 - Graph, OAuth, local state

Microsoft Graph, browser and device-code auth, XDG config/token paths, and
SQLite item/delta state are implemented.

### M1 - Delta and full local sync

Delta polling, local watcher events, create/update/delete, selected folders,
exclusions, and non-FUSE downloads are implemented.

### M2 - FUSE Files On-Demand

Placeholders, hydration, cache-backed writes, pin/unpin, xattrs, POSIX modes,
local symlinks, and bounded inode tables are implemented. Remaining work is
stress and live-account validation rather than a major missing subsystem.

### M3 - Safe transfer recovery

QuickXorHash, resumable downloads/uploads, durable upload sessions and retry
entries, ETag update preconditions, conflict copies, and bounded retry are
implemented. The main risk is preserving a clear recovery path when automatic
retry stops.

### M4 - Desktop and CLI controls

The tray, egui flyout, settings, status, quota, recent activity, notifications,
Dolphin overlays, and `odctl` are implemented. The no-argument `odctl sync`
behavior and async action reporting need clarification.

### M5 - Packaging and release provenance

CI, Dependabot, release packaging, and checksums exist. Release signing,
installer provenance, repository-name cleanup, version consistency, and
artifact smoke tests remain.

### M6 - Long-running reliability and recovery

Planned:

- explicit schema versioning and migration tests;
- recovery commands for terminal upload, conflict, and stale mount states;
- bounded, restart-safe pending-edit indexing;
- large-drive and offline/reconnect stress coverage;
- documented database and token recovery procedures.

### M7 - Broad platform/install support

Planned:

- verify major KDE/GNOME and distribution variants;
- make systemd/autostart behavior consistently observable;
- clarify FUSE permission guidance without unsafe defaults;
- test signed/provenanced release installation and upgrades.

## 4. Release mapping

- **0.15.x:** harden and document the implemented system; correct release and
  sync-control semantics.
- **0.16.x:** recovery and schema/version migration work.
- **0.17.x:** release integrity and supported desktop/distribution matrix.
- **1.0:** only after real-account reliability, recoverability, installation,
  upgrade, and security criteria are met.

## 5. Open questions

- Should a project-wide FerricDrive rebrand migrate legacy executable, D-Bus,
  systemd, and XDG names, or preserve them indefinitely as compatibility APIs?
- What UI/CLI should `sync` do with no path: full delta, all pending local
  work, or an explicit error?
- Should retry exhaustion keep a durable queue entry marked terminal for
  recovery rather than dequeueing it?
- Which Linux distributions and desktop environments are a release-support
  promise rather than best-effort targets?
- What trust/signing mechanism should protect release archives?

## 6. Risks

The highest risks are user-data loss during rename/delete/conflict handling,
an unmounted-but-queued local edit, long-lived process leaks, unbounded drive
metadata, compatibility changes to persisted state, and installer compromise.
Tasks touching these areas require focused failure-state tests and independent
review.
