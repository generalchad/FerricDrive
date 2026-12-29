# TOOLS

Commands and diagnostics for FerricDrive. `ENGINEERING.md` owns the required
build, lint, and test gates.

## 1. Build and run

```bash
cargo build --workspace
cargo run -p daemon
cargo run -p flyout
cargo run -p cli -- status
```

`deploy.sh` builds release binaries, installs them and the service into the
current user's home directory, reloads systemd, and restarts
`onedrive-linux.service`. Review it before running it; it overwrites installed
copies but does not purge configuration or user data.

The binary names currently remain `onedrive-daemon`, `onedrive-flyout`, and
`odctl`, even though the repository's project name is FerricDrive.

For first-run setup, run `onedrive-daemon` in a terminal. If Azure CLI setup
fails, check **App registrations** for the displayed name before trying again.
If the app exists, finish its redirects and permissions in the portal and use
its client ID at the manual prompt. Follow the
[registration instructions](../README.md#configure-microsoft-authentication)
to choose the tenant. To stop, press Ctrl+C. Keep existing config and tokens
intact. If a config appeared during setup, review it before restarting.

## 2. Install and package

For a local build:

```bash
./deploy.sh
```

For an unpacked release directory, install locally with:

```bash
./install.sh --local
```

`install.sh --uninstall` removes installed application files and the service.
`--purge` additionally removes configuration, database, cache, and sync-related
state. The purge path is destructive and requires explicit user approval when
an agent is asked to run it.

The release workflow packages `onedrive-linux-<tag>-x86_64.tar.gz`, its
SHA-256 checksum and a Sigstore signature bundle. Install Cosign before using
`./install.sh --version vX.Y.Z` with a published FerricDrive tag; remote
installs verify the signer identity and checksum before extraction. Local
`--local` installs do not require Cosign. To test the download and verification
paths offline, run `python3 -B .github/scripts/test_installer.py` from the
repository root. It uses a temporary home, fixture assets and mocked tools.

## 3. Tests

```bash
cargo test --workspace
ONEDRIVE_REQUIRE_FUSE=1 cargo test -p vfs --test mount_roundtrip
cargo test -p vfs --test xattr_states_have_overlays
```

The mount test exercises the real FUSE mount and Graph mock transport. It can
skip on a host without `/dev/fuse`; CI refuses that skip.

## 4. Logs and process state

Inspect service activity and login startup independently. An enabled unit
can fail at startup. An active unit can be disabled for future logins.

```bash
systemctl --user show onedrive-linux.service -p LoadState -p ActiveState -p UnitFileState
```

Expect loaded, active and enabled after a service install. If the user
manager was unavailable during installation, return to the desktop user's
login session and follow the [startup steps](../README.md#run). Confirm
that `odctl status` answers even when no tray icon appears.

```bash
systemctl --user status onedrive-linux.service
journalctl --user -u onedrive-linux.service -f
RUST_LOG=debug onedrive-daemon
```

The daemon logs to the configured `RUST_LOG`/`tracing` filter. Never paste raw
logs containing account paths or authorization detail into an issue without
reviewing them.

## 5. D-Bus

`odctl conflicts` lists active Files On-Demand conflicts by original path
and recovery ID. The daemon returns up to 50 rows. Export an edit with
`odctl recover-upload ID /absolute/new-file` to a new file outside OneDrive,
then refresh the list. If the daemon lacks the new method, use
`odctl failed-uploads` for recovery history. Older cache copies without IDs
still need manual copying.

The flyout's **Review conflicting edits…** screen uses the same IDs.
**Save local copy** waits for the daemon to confirm the export. If the
daemon is older, the flyout still lists conflicts without export controls.

Run `odctl metrics` before and after a workload. It prints numeric
`key=value` lines. Compare tracked items and pending uploads across restarts.
Inodes count the live file, directory and symlink entries excluding the mount
root. Cache counts include regular files and their logical bytes. Both are
zero in full local sync. The poll counter resets on restart and includes
failed passes. Pages and HTTP retries do not increment it separately.

This command scans cache metadata on demand. Avoid polling rapidly on a large
cache. The counts can change during collection. On failure check the daemon
version and cache access, then retry. Older daemons still support `odctl status`.

The daemon exports:

- bus name: `com.onedrive.linux1`
- object: `/com/onedrive/linux1`
- interface: `com.onedrive.linux1`

Use `odctl` for supported control operations. Use D-Bus introspection only for
debugging:

```bash
gdbus introspect --session \
  --dest com.onedrive.linux1 \
  --object-path /com/onedrive/linux1
```

Pin, unpin, and force-sync D-Bus methods currently acknowledge queued work;
they do not wait for completion. Check `odctl status` or the flyout afterward.

## 6. Files On-Demand diagnostics

As the desktop user, check the helper and device permissions first.

```bash
fusermount3 --version
test -c /dev/fuse && test -r /dev/fuse && test -w /dev/fuse && echo "FUSE device accessible"
```

Expect version 3 and a confirmation line. If either is missing, check the
distribution's FUSE 3 package and device access policy. In a container
check whether the host provides FUSE. Do not run the daemon as root,
change global device permissions or enable `allow_other` to bypass a failure.

Check the mount:

```bash
findmnt "$HOME/OneDrive"
getfattr -n user.onedrive.syncstate "$HOME/OneDrive/path"
```

Inspect installed state without running destructive cleanup:

```bash
ls -la "${XDG_CONFIG_HOME:-$HOME/.config}/onedrive-linux"
ls -la "${XDG_CACHE_HOME:-$HOME/.cache}/onedrive-linux"
ls -la "${XDG_DATA_HOME:-$HOME/.local/share}/onedrive-linux"
```

Do not open or publish `tokens.json`; it contains OAuth credentials. Do not
manipulate `sync.db` while the daemon is running.

## 7. Dolphin overlay

```bash
cmake -S extensions/dolphin -B build-overlay -DCMAKE_BUILD_TYPE=Release
cmake --build build-overlay
```

The overlay maps values from `user.onedrive.syncstate`; the VFS and C++ plugin
are guarded by `crates/vfs/tests/xattr_states_have_overlays.rs`.

## 8. Recovering sync state and sign-in

### Preserve work first

1. Close editors. If the daemon responds, check `odctl status` and
   `odctl failed-uploads`. Export each needed version with
   `odctl recover-upload ID /absolute/new-file` outside the sync and cache
   directories. Check exported bytes privately, especially interrupted writes.
2. Stop the user service with `systemctl --user stop onedrive-linux.service`.
   For a foreground daemon use Ctrl+C. Allow the shutdown flush to finish.
   Confirm the service is inactive, no other daemon is running and the mount
   has gone away. If busy, close remaining handles before proceeding.
3. Make a private backup on trusted storage. Keep the entire XDG data directory
   for FerricDrive together (including `sync.db`, any WAL and SHM sidecars and
   `recovery/`), the matching cache and configuration, and any ordinary local
   sync files. Include mountpoint backups made during mode changes. Use the
   [state locations](CONTEXT.md#4-state-and-persistence) for this user.
   Protect credentials and session data. Never attach the backup to a report.

### Database fails to open or migrate

Check free space, ownership and write access to the data directory. Correct
the underlying problem and start the same build again. A failed migration
rolls back. A newer schema needs the matching or newer compatible build.
Never edit the schema version, remove sidecars, clear the cache or initialize
a fresh database over queued work.

If corruption is suspected, run `sqlite3 sync.db 'PRAGMA quick_check;'` in a
**working copy** of the stopped data directory. Expect `ok`. If the check
fails, keep the originals offline. Verify a known-good backup in isolation
and account for newer edits and recovery copies before restoring matching
state for the same account and root. If that cannot be established, seek
manual recovery before restarting. A cloud rescan cannot recover unsent bytes.

### Sign-in expired or token file unreadable

With a responsive daemon and a known account, run `odctl auth` and finish
the prompt in private. Confirm sync resumes. For a read error check file
ownership and owner-only access first. For malformed saved credentials,
follow the stopped backup procedure above, then move only `tokens.json` into
a new private location outside the configuration directory. Keep the app
registration and tenant unchanged. Run `onedrive-daemon` in a terminal as the
same user and sign back into **the same account and drive**. If uncertain
about identity, stop before sign-in. The current database is single-account.
If authentication fails, keep the backup, correct the sign-in issue and retry.

After a successful foreground check, stop it with Ctrl+C before starting
`systemctl --user start onedrive-linux.service`. Verify `odctl status`, inspect
stopped uploads and confirm a known file in OneDrive. Retry an exported edit
under a new name only after reviewing both versions.
