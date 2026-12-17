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
   scan. Track CI and the candidate's SonarQube Quality Gate through sign-off.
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

## O. Ongoing acceptance

Run `cargo test -p sync-engine reliability_tests` for the M6 synthetic workload.
Use the [recovery guide](TOOLS.md#8-recovering-sync-state-and-sign-in) on a
disposable account to verify that a backed-up edit survives sign-in recovery.
Compare the exported copy privately before resuming.

- Exercise offline, sleep/resume, throttling, and 410 delta resync.
- Test large drives, many small files, and nested selected folders.
- Install, upgrade, uninstall, and purge on a clean Linux user account.
- Verify Dolphin overlays and service menus on supported KDE releases.

These require human/operator confirmation; automated tests are necessary but
not a substitute.

### O1. Align first-run registration with both sign-in flows

The Azure CLI setup in `graph-client/src/setup.rs` creates a multi-account-type
registration, but only registers the native-client redirect; browser sign-in
requires `http://localhost`. Its generated config also uses the CLI's tenant
ID rather than `common`. The manual fallback mentions both account types but
does not describe the browser redirect. See the registration instructions in
`README.md` and the actual OAuth requests in `graph-client/src/auth.rs`.

Add the localhost mobile/desktop redirect to new automatic registrations and
update the manual first-run guidance to describe both account types, both
sign-in flows and the tenant choice. Keep the existing tenant selection and
existing registrations unchanged; explain how an operator can deliberately
choose `common`. Do not log codes or tokens. Use focused tests for the generated
registration arguments and guidance, including CLI failure/manual fallback;
follow the Graph/OAuth gates in `ENGINEERING.md`.

**Done when:** a new automatic registration has the browser redirect, manual
guidance covers both flows and the deliberate tenant choice, tests cover the
changed behavior, and remaining tenant-dependent checks are recorded under O2.
Failure to create or update a registration must be visible; retain existing
config and token state for retry.

### O2. Validate personal and work account sign-in

Use separate disposable Linux users and test drives; never switch accounts in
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
