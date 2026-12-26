# TASKS

Open FerricDrive work, file maps, and recipes. `ROADMAP.md` explains why the
work exists. Historical completed notes remain in `DEVLOG.md`.

## How to work a task

1. Choose a task whose design is explicit. Open an issue for architecture,
   user-data, protocol, or product decisions not answered here.
2. Read the relevant sections of `ENGINEERING.md` and `CONTEXT.md`.
3. Inspect the closest existing test and implementation before editing.
4. Keep the change to one logical outcome and update docs/user notes with it.
5. Apply the [change requirements](ENGINEERING.md#additional-requirements-by-change).
   Run focused tests, all applicable local gates and the SonarQube secrets
   scan. Open a pull request so that
   [SonarQube runs](ENGINEERING.md#keep-sonarqube-running), and track CI and the
   candidate's Quality Gate through sign-off.
6. For FUSE, OAuth, Graph, database, D-Bus, installer, or data-preservation
   changes, state the failure path and recovery behavior in the PR.

## File map

| Change | Primary files |
| --- | --- |
| Graph request/model/transfer | `crates/graph-client/src/` |
| OAuth/browser/device code | `crates/graph-client/src/auth.rs`, `pkce.rs`, `setup.rs` |
| Config/defaults | `crates/sync-engine/src/config.rs`, `crates/flyout/src/settings.rs` |
| Delta/reconciliation | `crates/sync-engine/src/engine/delta.rs` |
| Local watcher/full sync | `crates/sync-engine/src/engine/local.rs`, `local_changes.rs`, `local_renames.rs`, `local_content.rs`, `watcher.rs`, `db/local_files.rs` |
| Retry/upload | `crates/sync-engine/src/engine/uploads.rs`, `db.rs` |
| Cache/pin/unpin | `crates/sync-engine/src/engine/cache.rs`, `pin.rs` |
| FUSE operations | `crates/vfs/src/filesystem.rs`, `mount.rs`, `pending.rs` |
| Daemon lifecycle | `crates/daemon/src/main.rs`, `instance.rs`, `dbus.rs`, `notify.rs` |
| Tray/flyout | `crates/tray/src/`, `crates/flyout/src/` |
| `odctl` | `crates/cli/src/main.rs` |
| Install/service | `install.sh`, `deploy.sh`, `config/systemd/` |
| CI/release | `.github/workflows/`, `.github/scripts/` |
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

### R1. Verify the first published FerricDrive release

Verified `v0.16.0` from commit `ded7d95aab4b6b4466342a58aaf1a4c096043606`
on 2026-12-16. The published `onedrive-linux-v0.16.0-x86_64.tar.gz` and
`.sha256` assets passed checksum validation. Isolated `--no-service` installs
using both `--version v0.16.0` and latest-release discovery downloaded the
archive from `generalchad/FerricDrive` and reported `odctl v0.16.0`.

**Done when** a clean test user can install a published tag and the latest
release using the steps in `RELEASING.md`. Record the tag and asset names.

### R4. Implement Sigstore release signing

The release workflow uses GitHub Actions OIDC for keyless Sigstore signing.
The isolated publish job signs and verifies the archive, then publishes its
`.sigstore.json` bundle with the archive and checksum. Remote installs require
Cosign and verify the expected repository workflow identity; no long-lived
signing key or secret is used.

**Remaining acceptance:** exercise a published signed release through both
version-pinned and latest-release installer paths, then record the tag, bundle
asset and verification results as part of R1.

## P. Platform and product

### P3. Record platform acceptance

Follow the [Linux support matrix](PLATFORMS.md) and attach checks for each
candidate revision. Record the exact distribution and desktop versions,
tray implementation, systemd startup, FUSE mount and Dolphin results before
promoting a test target to supported.

### P4. Validate long-running metrics on real drives

[Aggregate metrics](TOOLS.md#5-d-bus) are implemented. During O, record
counts before and after repeated directory walks, edits, reconnect and
restart. Check that the backlog drains, inode counts settle after forget,
and protected cache contents survive. Investigate sustained growth.

## S. Full local sync

[CONTEXT](CONTEXT.md#full-local-sync) describes the current rules.

### S1. Decide what moving a file out of the sync directory means

Renames and moves inside the sync directory are sent as moves. A file or folder
moved out of it, including to the desktop trash, stays on OneDrive and is
downloaded again by the next full listing. No bytes are lost.

Decide whether this deletes the item from OneDrive. If so, send it like any
other local delete, with the last known ETag. The watcher reports only the old
name for these, and a file renamed into an excluded name or an unselected
folder is the same case.

Renaming onto a file that is already synced sends the new content to that item
and leaves the renamed one on OneDrive as well. Settle it with the same
decision, since it also means deleting an item whose file still exists.

**Done when** the decision is recorded, and moving out, to the trash and onto a
synced file each have a test, including a newer revision on OneDrive.

### S2. Notice files created or deleted while the daemon was stopped

The startup check only covers edits to tracked files. A missing file may be
deleted or on an unmounted disk, and an untracked one may be new or kept after
OneDrive deleted it. Persist enough state to tell these apart, such as a marker
for kept files, before sending either.

**Done when** both cases survive a restart without restoring a remote deletion
or deleting remote content because of a missing disk.

## O. Ongoing acceptance

Run `cargo test -p sync-engine reliability_tests` for the M6 synthetic workload.
Use the [recovery guide](TOOLS.md#8-recovering-sync-state-and-sign-in) on a
disposable account to verify that a backed-up edit survives sign-in recovery.
Compare the exported copy privately before resuming.

- Exercise offline, sleep/resume, throttling, and 410 delta resync.
- Test large drives, many small files, and nested selected folders.
- Install, upgrade, uninstall, and purge on a clean Linux user account.
- In full local sync, verify against a real drive that a delete with an outdated
  ETag and a folder create under an existing name are refused as in the mocks,
  and that a move with an outdated ETag or onto a taken name is too.
- Verify Dolphin overlays and service menus on supported KDE releases.

These require human/operator confirmation; automated tests are necessary but
not a substitute.

### O1. Align first-run registration with both sign-in flows

Implemented in `graph-client/src/setup.rs`. New Azure CLI registrations
include the browser and native-client redirects and keep the CLI tenant ID.
Manual setup explains both flows and the tenant choice. Run
`cargo test -p graph-client setup::tests` for mocked registration and recovery.
Live registration and account checks remain under O2.

### O2. Validate personal and work account sign-in

On a fresh test profile, verify the Azure CLI creates a new app with both
public-client redirects, leaves existing registrations intact and writes
the CLI tenant ID. Check manual fallback separately and confirm that an
explicit blank tenant selects `common`. Check the generated profile with
the intended tenant before signing in.

Use separate disposable Linux users and test drives. Never switch accounts in
an existing profile or expose credentials. With a registration configured as
in `README.md`, exercise browser and device-code sign-in, token refresh and
restart for personal and work/school accounts. Verify a small read and write
against the intended drive. Test denied consent and sign-in expiry without
discarding pending data; where a tenant blocks device code or requires admin
consent, record that policy result rather than weakening it.

Record the candidate revision, account class, auth flow, consent/policy outcome,
and pass/fail for sign-in, refresh, restart and sync. Do not record account
identifiers, tokens, authorization codes, private paths or file contents.
Update the personal/work row in `ONEDRIVE_PARITY.md` only with actual evidence.
Live account and tenant validation requires an operator; mock tests do not
replace it.

## A. Provider and platform architecture

Complete sections R and P before beginning A2. A1 can run in parallel as a
planning and contract-design exercise, but it must not turn into an
unvalidated multi-provider rewrite.

### A1. Maintain the OneDrive parity matrix

The [capability matrix](ONEDRIVE_PARITY.md) records the initial Linux
targets. Update each affected row with its owner, evidence and status as
tests and operator results arrive. Review deferred targets before expanding
the provider contract.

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

Design a provider registry at the application boundary, with stable provider
identities and capability-driven account connection and controls. Document
the adapter integration steps and contract compatibility expectations.
Exercise registration with a test adapter and verify that unavailable
providers leave persisted accounts and unsent edits intact for recovery.
Keep runtime plugin loading as a separate design decision.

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
failure/recovery tests. The integration should be localized to the new
adapter, registry entry, provider-specific setup and tests. Any common
contract extension must have a provider-independent purpose and maintain
existing behavior. Exercise disabling the adapter and recovering its state
when it is available again, alongside continued operation of other accounts.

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

### A7. Expand provider coverage

After A4 proves the shared path, maintain a candidate catalog and a
provider capability matrix using the [M9 acceptance baseline](ROADMAP.md#m9---additional-providers-on-linux).
Prioritize major providers and selected niche, self-hosted, and standards-based
services. Assess each service's authentication, listing and change detection,
file semantics, transfers, revision and conflict guarantees, and API access
requirements. Record safe fallback behavior for any capability gaps.

**Done for each provider when:** the shared engine and filesystem backend
pass the applicable provider acceptance suite, including Files On-Demand and
concurrent-account isolation. Document evidence and remaining limitations
before promoting the integration to supported.
