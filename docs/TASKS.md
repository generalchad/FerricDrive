# TASKS

Open FerricDrive work, file maps, and recipes. `ROADMAP.md` explains why the
work exists. Historical completed notes remain in `DEVLOG.md`.

## How to work a task

1. Choose a task whose design is explicit. Open an issue for architecture,
   user-data, protocol, or product decisions not answered here.
2. Read the relevant sections of `ENGINEERING.md` and `CONTEXT.md`.
3. Inspect the closest existing test and implementation before editing.
4. Keep the change to one logical outcome and update docs/user notes with it.
5. Run the narrowest useful tests while working, then all required gates.
6. For FUSE, OAuth, Graph, database, D-Bus, installer, or data-preservation
   changes, state the failure path and recovery behavior in the PR.

## File map

| Change | Primary files |
| --- | --- |
| Graph request/model/transfer | `crates/graph-client/src/` |
| OAuth/browser/device code | `crates/graph-client/src/auth.rs`, `pkce.rs`, `setup.rs` |
| Config/defaults | `crates/sync-engine/src/config.rs`, `crates/flyout/src/settings.rs` |
| Delta/reconciliation | `crates/sync-engine/src/engine/delta.rs` |
| Local watcher/full sync | `crates/sync-engine/src/engine/local.rs`, `watcher.rs` |
| Retry/upload | `crates/sync-engine/src/engine/uploads.rs`, `db.rs` |
| Cache/pin/unpin | `crates/sync-engine/src/engine/cache.rs`, `pin.rs` |
| FUSE operations | `crates/vfs/src/filesystem.rs`, `mount.rs`, `pending.rs` |
| Daemon lifecycle | `crates/daemon/src/main.rs`, `dbus.rs`, `notify.rs` |
| Tray/flyout | `crates/tray/src/`, `crates/flyout/src/` |
| `odctl` | `crates/cli/src/main.rs` |
| Install/service | `install.sh`, `deploy.sh`, `config/systemd/` |
| CI/release | `.github/workflows/` |
| Dolphin integration | `extensions/dolphin/` and VFS xattr tests |

## Recipe: a new config setting

1. Add the field and default in `sync-engine/src/config.rs`.
2. Preserve old config files with `#[serde(default = ...)]` as appropriate.
3. Add settings load/save UI behavior in `flyout/src/settings.rs`.
4. Apply the setting in the owning engine/platform layer; do not duplicate the
   default in multiple components.
5. Add config and UI serialization tests; update `README.md` and `CONTEXT.md`.

## Recipe: a new D-Bus operation

1. Define the desired state transition in `sync-engine` first.
2. Add the daemon method in `crates/daemon/src/dbus.rs`.
3. Update `odctl`'s generated proxy and command behavior together.
4. Keep returned lists bounded and update the flyout only if it uses the call.
5. Test error and asynchronous-completion behavior; document compatibility.

## Recipe: a new FUSE operation

1. Identify whether the operation is metadata, cache, Graph, or local-only.
2. Check symlink, mode, placeholder, and dirty-handle behavior.
3. Add an integration test in `crates/vfs/tests/mount_roundtrip.rs`.
4. Exercise failure/timeout states, not only success.
5. Update the xattr contract test if user-visible sync state changes.

## Recipe: a Graph behavior

1. Keep the wire model and request handling in `graph-client`.
2. Use a mock server and assert request headers, encoding, range, ETag, or
   conflict semantics as appropriate.
3. Keep retry bounded and preserve enough state for a later attempt.
4. Never put tokens or response content in logs.

## R. Release and provenance

### R1. Retarget the installer repository

`install.sh` still downloads from `franzjeger/OneDriveForLinux`. Verify the
actual FerricDrive release asset URL, update the installer, and add an offline
argument/URL unit check.

**Done when:** a clean install fetches FerricDrive's own tagged assets and no
legacy repository URL remains unless explicitly documented for migration.

### R2. Make versions one source of truth

All seven manifests repeat `0.15.0`, and release packaging stamps a workflow
value separately.

**Done when:** version selection and release-tag validation are centralized and
the workflow fails on drift.

### R3. Add release artifact smoke tests

**Done when:** a clean runner installs the archive in an isolated user
environment, starts with a test config, verifies the service/CLI/flyout names,
and checks the checksum.

### R4. Design release signing

**Done when:** `CODE_SIGNING_POLICY.md` is backed by a public key or equivalent,
private-key handling, verification in `install.sh`, revocation guidance, and
workflow integration.

## S. Sync safety and recovery

### S1. Redesign `odctl sync` with no path

It currently targets the sync directory as a file upload target, not a full
delta or complete queue drain.

**Done when:** the command has one documented outcome, rejects directories if
file-only, and reports asynchronous completion without claiming success early.

### S2. Keep terminal upload failures recoverable

After eight attempts a queue entry is removed and only error state remains.

**Done when:** the retained item has a durable reason/source reference and a
supported retry or recovery command without keeping stale queue workers alive.

### S3. Add schema version and migration tests

**Done when:** `Database::open` records a schema version, runs explicit
migrations, and tests old/new database fixtures without touching real data.

### S4. Exercise conflict recovery end to end

**Done when:** local edit plus remote edit is tested through FUSE, a preserved
copy, D-Bus conflict reporting, and a user recovery action.

### S5. Validate shutdown with unsent edits

**Done when:** a test covers successful flush, timeout, process restart, and
queue recovery without losing the only cache copy.

## P. Platform and product

### P1. Verify selected-folder behavior in FUSE

**Done when:** remote and local event tests prove unselected folders remain
absent and untouched in OneDrive, and the stale comment in
`sync-engine/src/config.rs` is corrected.

### P2. Test stale mount and PID recovery

**Done when:** daemon start recovers only mounts/locks it owns and reports
ambiguous processes without deleting user data.

### P3. Establish support matrix

**Done when:** docs and CI identify tested distributions, desktop tray
implementations, systemd requirements, and supported FUSE/KDE versions.

### P4. Make long-running metrics observable

**Done when:** item, inode, cache, queue, and Graph-poll counts can be inspected
without exposing account data, and tests bound any growth mechanism.

## O. Ongoing acceptance

- Dogfood browser/device-code auth with personal and tenant accounts.
- Exercise offline, sleep/resume, throttling, and 410 delta resync.
- Test large drives, many small files, and nested selected folders.
- Install, upgrade, uninstall, and purge on a clean Linux user account.
- Verify Dolphin overlays and service menus on supported KDE releases.

These require human/operator confirmation; automated tests are necessary but
not a substitute.

## A. Provider and platform architecture

Complete sections R, S, and P before beginning A2. A1 can run in parallel as a
planning and contract-design exercise, but it must not turn into an
unvalidated multi-provider rewrite.

### A1. Define the OneDrive parity matrix

Create a tracked capability matrix for the Windows OneDrive comparison. Include
Files On-Demand, accounts/drives, sharing, selective sync, conflicts, shell
integration, offline behavior, controls, trash semantics, scale, and lifecycle
operations.

**Done when:** each capability has an explicit owner, support target, evidence
test, and status: complete, required, not applicable, deferred, or API-blocked.

### A2. Version provider and account identity in persistence

Extend the schema design before implementing a second provider. Existing item,
change-cursor, transfer, cache, and queue state must be associated with a
provider and account/root without relying on OneDrive-shaped item IDs.

**Done when:** schema migrations preserve a current OneDrive database, old and
new fixtures pass, and no runtime path assumes one global provider identity.

### A3. Extract a provider contract

Define one internal contract covering authentication, account/root discovery,
change cursors, metadata, revisions, transfer ranges/sessions, mutations, quota,
capabilities, and provider-neutral errors. Adapt the existing Graph client to
that contract first.

**Done when:** the sync engine and VFS do not depend directly on
`graph-client`; all existing OneDrive tests pass; and the refactor does not
change persisted behavior or user-visible semantics.

### A4. Prove the second-provider boundary

Implement one second Linux provider after A2 and A3. Google Drive is the
preferred candidate, subject to capability validation. The first slice covers
auth, selected-root listing, changes, metadata, upload/download, conflict
preservation, restart recovery, and concurrent use with OneDrive.

**Done when:** it exercises the shared engine and VFS path without provider
branches spreading across either crate, and the provider has end-to-end
failure/recovery tests.

### A5. Extract the platform filesystem boundary

Before Windows implementation, separate portable synchronization policy from
Linux FUSE-specific inode, mount, xattr, POSIX, and symlink semantics.

**Done when:** the daemon can depend on a platform filesystem abstraction, the
existing FUSE suite remains unchanged at the behavioral level, and Windows
Cloud Files requirements can be mapped without importing them into the provider
contract.

### A6. Add the Windows platform backend

Implement the Windows Cloud Files integration and Windows-specific service,
IPC, state paths, shell integration, and installer after A5. Use OneDrive as
the first Windows provider.

**Done when:** OneDrive passes the same provider acceptance suite on both
platforms, with documented Windows-specific filesystem limitations and a
signed install/upgrade/uninstall path.
