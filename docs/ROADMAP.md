# ROADMAP

The live FerricDrive plan. Detailed historical work lives in `DEVLOG.md` and
git history. Ready implementation slices live in `docs/TASKS.md`.

## 1. Vision

Provide one dependable, native sync experience across providers and operating
systems:

1. reach practical capability parity with the Windows OneDrive client on
   Linux;
2. extend equivalent functionality to major cloud providers and selected
   smaller, self-hosted, and standards-based storage services on Linux;
3. bring that provider-independent functionality to Windows, including
   OneDrive, completing the cross-platform loop.

The first priority remains a trustworthy Linux OneDrive client with Files
On-Demand, clear sync state, safe uploads, recoverable conflicts, and control
from the file manager, tray, CLI, and the platform's user service. Multi-provider
and Windows expansion must not weaken the data-safety guarantees established
for OneDrive on Linux.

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
7. **Sign release provenance.** Sigstore keyless signatures identify the
   GitHub release workflow; checksums remain useful for corruption detection
   but do not establish publisher identity.
8. **Provider and platform concerns remain independent.** OAuth, remote
   operations, and change semantics belong to provider adapters; FUSE,
   Windows Cloud Files, service lifecycle, and shell integration belong to
   platform adapters.
9. **A behavior-preserving Graph adapter proves the boundary first.** A
   provider abstraction is not complete because an interface type exists; it
   must carry the existing OneDrive implementation without regressions and
   then support a second provider without spreading special cases through the
   engine or filesystem backend.
10. **Support personal and Microsoft 365 work or school accounts.** Validate
    both account classes with the appropriate registration and tenant consent.
    Current profiles remain single-account; concurrent accounts and safe
    account switching require future identity isolation.
11. **Aim for feature parity across providers.** Users should have the same
    core file access, synchronization, offline availability, recovery, and
    account management experience wherever provider capabilities permit.
    Record service-specific limitations, explain them in the UI, and preserve
    user data when an operation cannot be supported safely.
12. **Make provider integration modular.** Adding, maintaining, or disabling
    a provider should ordinarily require changes only in its adapter, its
    registration with the application, and its tests. The shared engine,
    filesystem backends, storage, and controls consume a common contract.
13. **Moving a file out of the sync directory deletes it from OneDrive.** This
    includes the desktop trash, and applies only to the revision this device
    had. A newer one stays and comes back. Moving a file elsewhere to keep a
    local copy therefore removes it from OneDrive too, as moving it to another
    disk always has.

## 3. Current milestones

| Milestone | Status |
| --- | --- |
| M0 - Graph, OAuth, local state | done |
| M1 - Delta and full local sync | done |
| M2 - FUSE Files On-Demand | implemented; real-account acceptance ongoing |
| M3 - Safe transfer recovery | implemented; conflict/retry edge acceptance ongoing |
| M4 - Desktop and CLI controls | implemented |
| M5 - Packaging and release provenance | partial; Sigstore signing implemented, first signed-release acceptance pending |
| M6 - Long-running reliability and recovery | automated recovery coverage in place, live acceptance pending |
| M7 - Broad platform/install support | installer and platform checks implemented, desktop and signing acceptance open |
| M8 - Provider-independent sync core | planned |
| M9 - Additional providers on Linux | planned |
| M10 - Windows platform support | planned |

### M0 - Graph, OAuth, local state

Microsoft Graph, browser and device-code auth, XDG config/token paths, and
SQLite item/delta state are implemented. First-run registration covers both
sign-in flows. Live personal and work or school account checks remain under
[O2](TASKS.md#o2-validate-personal-and-work-account-sign-in).

### M1 - Delta and full local sync

Delta polling, local watcher events, create/update/delete, selected folders,
exclusions, non-FUSE downloads, and startup scans for offline edits, creates,
renames, and deletes are implemented. Live-drive validation remains under
[O](TASKS.md#o-ongoing-acceptance).

### M2 - FUSE Files On-Demand

Placeholders, hydration, cache-backed writes, pin/unpin, xattrs, POSIX modes,
local symlinks, and bounded inode tables are implemented. A mount test
covers selected folders and verifies that mutations outside the selection fail.
Stress and live-account validation remain open.

### M3 - Safe transfer recovery

QuickXorHash, resumable downloads/uploads, durable upload sessions and retry
entries, ETag update preconditions, conflict copies, and bounded retry are
implemented. Stopped uploads and FUSE conflicts have durable records and local
export via `odctl`. The `conflicts` command identifies each active revision
by recovery ID and original path. A mount and private D-Bus test covers
conflict recovery. Live-account conflict and offline acceptance remain open.

### M4 - Desktop and CLI controls

The tray, egui flyout, settings, status, quota, recent activity, notifications,
Dolphin overlays, and `odctl` are implemented. `odctl sync` requires a file path and acknowledges a
background request. The flyout shows subsequent activity and lets users
review and export a conflicting local edit without modifying OneDrive.
Two-client desktop acceptance remains under [O](TASKS.md#o-ongoing-acceptance).

### M5 - Packaging and release provenance

CI checks that every crate inherits the workspace version. Release packaging
validates tags and produces checksums. Offline installer tests verify the
FerricDrive URLs and archive checksums. CI and the release workflow install
the built archive in a temporary home and exercise daemon startup, CLI
status and shutdown on a private session bus before publication. Live
download and isolated pinned/latest installer acceptance for `v0.16.0` are
complete. Acceptance of the first signed release remains.

### M6 - Long-running reliability and recovery

SQLite schema versioning, legacy migration fixtures, rollback tests and a
newer-version guard are in place. FUSE edits survive the quiet period and
shutdown timeout in SQLite. Process restart tests cover closed and interrupted
edits, and a mount test exercises shutdown flush. Startup tests cover stale
PID recovery and a disconnected FerricDrive mount after a process exits.
[Recovery instructions](TOOLS.md#8-recovering-sync-state-and-sign-in) cover
database and token failures. Automated tests exercise a mixed backlog after
restart, multi-page replay after SQLite failure, interrupted full listings
after a 410, lock cleanup and offline/reconnect polling. Sustained real-drive,
sleep/resume and FUSE acceptance remain open under O. Use `odctl metrics`
to compare aggregate counts across runs.

### M7 - Broad platform/install support

The [support matrix](PLATFORMS.md) distinguishes automated distribution
coverage from operator sessions. The installer checks activation and login
startup separately and uses the release unit. Offline tests cover upgrades,
checksum failures and state preservation. FUSE diagnostics keep access
private. Complete the Plasma and GNOME sessions and verify published
installs and signed upgrades after R1 and R4.

### M8 - Provider-independent sync core

Planned as soon as Linux recovery and schema/version semantics are trustworthy.
The design work can begin in parallel, but implementation should not destabilize
the OneDrive Linux 1.0 path:

- define a provider capability and operation contract for authentication,
  accounts, roots/drives, change cursors, metadata, revisions, transfers,
  mutations, quota, and typed failure categories;
- adapt the existing Graph implementation behind that contract without a
  user-visible behavior change;
- remove direct Graph dependencies from synchronization policy and VFS code;
- add provider and account identity to persisted state through versioned,
  tested migrations;
- characterize existing OneDrive behavior before and after the refactor;
- centralize provider registration and construction at the application
  boundary. Expose provider identity, supported capabilities and account
  connection requirements to the shared controls through the contract;
- keep configuration, authentication, and provider-specific protocol details
  owned by each adapter, with shared account lifecycle and recovery policy;
- define versioning and compatibility rules for the contract and provider-owned
  persisted state. An unavailable or disabled provider must leave its accounts,
  cached data and pending edits recoverable;
- treat extensibility as a gate: the second provider must demonstrate that
  new adapters can be integrated without provider-specific changes spreading
  through the engine, filesystem, storage or UI.

The provider boundary is a prerequisite for simultaneous multi-provider and
multi-platform work. It should be extracted after Linux recovery and schema
semantics are dependable, but before a second provider is implemented.

### M9 - Additional providers on Linux

Use one second provider to validate the provider contract end to end before
adding a broad provider catalog. Google Drive is the preferred first candidate
because it exercises consumer OAuth, change tokens, revisions, resumable
uploads, folders, and sharing assumptions that differ from Graph.

The first acceptance target for a second provider is sign-in, selected-root
sync, change tracking, upload/download, conflict preservation, Files
On-Demand, restart recovery, and concurrent operation alongside OneDrive.
Provider-specific completeness follows after the shared path is proven.

The long-term catalog should cover mainstream services and selected niche
providers. Candidate integrations include Dropbox, Box, iCloud Drive, pCloud,
MEGA, Proton Drive, Nextcloud, WebDAV, and S3-compatible storage. These are
planning candidates. Each requires an assessment of available APIs, access
and distribution terms, authentication, and safe file-operation semantics
before implementation.

Use a shared acceptance suite for every provider covering:

- simultaneous independent accounts and roots;
- Files On-Demand, hydration, offline pinning, and cache eviction;
- bidirectional and selective sync, file mutations, and change tracking;
- transfer integrity, bounded retries, conflicts, and restart recovery;
- consistent desktop and CLI controls, progress, and sync state.

Maintain a provider capability matrix with tested evidence for each feature.
Record native support, equivalent safe behavior through the shared engine,
API limitations, and work still required. Where a service cannot support
an operation safely, expose the limitation and preserve pending local data.
Keep service-specific metadata and protocol handling inside the adapter.
Each additional provider should exercise the same engine and platform
interfaces, with contract changes justified by concrete requirements.

### M10 - Windows platform support

Reuse the provider-independent engine and provide Windows-specific integration:

- Windows Cloud Files API in place of Linux FUSE semantics;
- Windows per-user startup/service lifecycle in place of systemd;
- a portable local control boundary in place of D-Bus;
- Windows data-path and credential-storage conventions;
- shell overlays, context menus, and Windows filesystem attribute mapping;
- signed MSI/MSIX or equivalent installation, upgrade, and removal.

OneDrive remains the first Windows acceptance target so the same provider can
validate the original Linux behavior and the new Windows backend. Additional
providers then use the same platform/provider separation.

## 4. Release mapping

- **Before every release decision:** user-data safety and recoverability take
  precedence over adding provider or platform breadth.
- **0.15.x:** harden and document the implemented system; correct release and
  sync-control semantics.
- **0.16.x:** recovery and schema/version migration work.
- **0.17.x:** release integrity and supported desktop/distribution matrix.
- **Pre-1.0 provider work:** maintain A1, finish release and platform gates,
  then migrate identity (A2) before contract extraction (A3). Do not expose a
  second provider before the boundary is proven.
- **1.0 Linux OneDrive:** only after real-account reliability, recoverability,
  installation, upgrade, and security criteria are met.
- **1.1.x:** provider-boundary hardening and provider-adapter release surfaces.
- **1.2.x:** a second, fully exercised provider on Linux and multiple-account
  support.
- **Subsequent 1.x releases:** expand the Linux provider catalog and track
  feature parity through the shared acceptance suite.
- **2.x:** Windows platform integration and equivalent supported providers.

These are sequencing targets rather than promises that every future release
will map one-to-one to a milestone.

## 5. OneDrive parity definition

The [OneDrive capability matrix](ONEDRIVE_PARITY.md) assigns owners, targets,
status and evidence to the Windows comparison. Track demonstrated behavior
separately from proposed targets and record the tested revision for operator
acceptance. A passing automated slice does not establish overall parity.

## 6. Recommended execution order

1. Verify published downloads (R1) and exercise the new Sigstore signing path
   (R4). The existing `v0.16.0` release remains unsigned.
2. Record desktop and sustained real-account acceptance (P3/P4/O) against
   the OneDrive matrix (A1).
3. Migrate provider/account persistence and extract the provider contract
   behavior-preservingly (A2/A3).
4. Reach the evidence-based Linux OneDrive 1.0 gate.
5. Add and dogfood one second provider on Linux (A4).
6. Extract the platform filesystem boundary and add Windows OneDrive (A5/A6).
7. Add further providers only after the existing provider/platform combinations
   pass the same recovery and Files On-Demand acceptance suite.

## 7. Open questions

- Should a project-wide FerricDrive rebrand migrate legacy executable, D-Bus,
  systemd, and XDG names, or preserve them indefinitely as compatibility APIs?
- Which Linux distributions and desktop environments are a release-support
  promise rather than best-effort targets?
- Which Windows API abstraction should own filesystem placeholders, hydration,
  and shell state while preserving the provider-independent engine?
- Which second provider is the first implementation target, subject to
  validating the Google Drive candidate against capability and API constraints?
- Should providers eventually be independently installable at runtime?
  Start by proving modular registration with compiled Rust adapters. Evaluate
  a versioned plugin boundary and its security and compatibility requirements
  if independent distribution becomes a product requirement.
- Which parity capabilities require a first-party UI versus a provider/web
  handoff?

## 8. Risks

The highest risks are user-data loss during rename/delete/conflict handling,
an unmounted-but-queued local edit, long-lived process leaks, unbounded drive
metadata, compatibility changes to persisted state, and installer compromise.
Provider and platform expansion also risks leaking provider concepts throughout
the core, multiplying conflict implementations, and forcing an incompatible
database migration. Tasks touching these areas require focused failure-state
tests and independent review.
