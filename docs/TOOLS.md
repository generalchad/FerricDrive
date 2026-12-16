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

The release workflow packages `onedrive-linux-<tag>-x86_64.tar.gz` and its
SHA-256 checksum. Use `./install.sh --version vX.Y.Z` with a published
FerricDrive tag. To check the download URLs and checksum handling offline,
run `python3 -B .github/scripts/test_installer.py` from the repository root.
It uses a temporary home, a fixture archive and a mock download command.

## 3. Tests

```bash
cargo test --workspace
ONEDRIVE_REQUIRE_FUSE=1 cargo test -p vfs --test mount_roundtrip
cargo test -p vfs --test xattr_states_have_overlays
```

The mount test exercises the real FUSE mount and Graph mock transport. It can
skip on a host without `/dev/fuse`; CI refuses that skip.

## 4. Logs and process state

```bash
systemctl --user status onedrive-linux.service
journalctl --user -u onedrive-linux.service -f
RUST_LOG=debug onedrive-daemon
```

The daemon logs to the configured `RUST_LOG`/`tracing` filter. Never paste raw
logs containing account paths or authorization detail into an issue without
reviewing them.

## 5. D-Bus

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
