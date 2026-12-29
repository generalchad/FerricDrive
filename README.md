# FerricDrive

[![CI](https://github.com/generalchad/FerricDrive/actions/workflows/ci.yml/badge.svg)](https://github.com/generalchad/FerricDrive/actions/workflows/ci.yml)

A native OneDrive client for Linux with Files On-Demand, background
synchronization, a desktop status UI, and command-line control.

FerricDrive uses FUSE to show remote files at their real sizes while downloading
content when an application opens them. Edits return through Microsoft Graph,
with persistent upload recovery, conflict protection, and a cache that can be
pinned or freed.

> **Project status:** pre-1.0. Core sync and desktop integration are
> implemented, but live-account dogfooding, recovery tooling, release
> provenance, and broad distribution support are still in progress.

The long-term goal is a shared sync engine with practical Windows OneDrive
capability parity on Linux, equivalent functionality across major and selected
niche cloud providers, and the same provider functionality on Windows. Files
On-Demand, bidirectional sync, offline availability, and recovery are shared
feature goals across providers, subject to their API capabilities. Provider
support and filesystem integration are separate boundaries: the current
implementation is Linux/OneDrive-first, and multi-provider and Windows support
remain roadmap work.

## Features

- **Files On-Demand through FUSE.** Remote files appear in the sync directory
  and occupy cache space only when hydrated.
- **Background daemon.** A systemd user service owns synchronization, D-Bus,
  notifications, tray integration, and shutdown recovery.
- **Safe transfer recovery.** Large downloads and uploads resume where possible;
  failed uploads persist in SQLite and retry with bounded backoff.
- **Conflict-aware uploads.** Updates use ETags/preconditions and preserve a
  local copy when the implementation detects both sides changed.
- **Content checks.** Downloads validate size and QuickXorHash when Graph
  provides one.
- **Selective sync.** Choose top-level OneDrive folders and exclude temporary
  files or editor artifacts.
- **Pin and free space.** Keep selected files/folders on this device, or evict
  eligible cache files while protecting pinned content and unsent edits.
- **Desktop controls.** A tray icon and egui flyout show status, recent
  activity, quota, conflicts, pinned items, authentication, and settings.
- **Dolphin integration.** Optional KDE overlays show sync state, and a service
  menu offers pin, unpin, and sync actions.
- **CLI control.** `odctl` reports status and controls pause/resume, auth,
  pinning, and file upload.

## Architecture

```text
crates/
  graph-client/   Microsoft Graph, OAuth, download/upload logic
  sync-engine/    delta sync, SQLite, watcher, retries, cache, pinning
  vfs/            FUSE Files On-Demand filesystem
  daemon/         process lifecycle, D-Bus, notifications, tray startup
  tray/           StatusNotifierItem integration
  flyout/         graphical status, settings, and auth UI
  cli/            odctl
```

See [`docs/CONTEXT.md`](docs/CONTEXT.md) for state locations, data flow,
invariants, and known limitations. See [`docs/ROADMAP.md`](docs/ROADMAP.md) for
the staged Linux parity, provider abstraction, and Windows platform plan.

## Prerequisites

FerricDrive targets Linux with a session D-Bus, a desktop session for tray/flyout
features, and FUSE 3 for Files On-Demand.

Debian/Ubuntu:

```bash
sudo apt install fuse3 libfuse3-dev libdbus-1-dev pkg-config
```

Arch:

```bash
sudo pacman -S fuse3 dbus pkgconf
```

See the [Linux support matrix](docs/PLATFORMS.md) for desktop targets and
the [FUSE checks](docs/TOOLS.md#6-files-on-demand-diagnostics) for permission
issues. Keep mount access private to your user.

## Install from a checkout

```bash
git clone https://github.com/generalchad/FerricDrive.git
cd FerricDrive
./deploy.sh
```

`deploy.sh` builds release binaries, installs them and
`onedrive-linux.service` under your home directory, reloads systemd, and
restarts the service. It does not purge configuration or OneDrive data.

After `cargo build --release`, `deploy.sh` is the supported local checkout path.
`install.sh --local` is intended to run from an unpacked release directory that
contains the three binaries, `onedrive-linux.service`, `assets/` and `extensions/`.

```bash
# From an unpacked release directory:
./install.sh --local
```

For a published Linux x86-64 release, `./install.sh` selects the latest
[FerricDrive release](https://github.com/generalchad/FerricDrive/releases).
Use `./install.sh --version vX.Y.Z` with a published tag to pin a version.
If no release is available, use the local checkout instructions above.
Remote release installs require [Cosign](https://docs.sigstore.dev/cosign/system_config/installation/)
in `PATH`. The installer verifies the Sigstore signer identity and SHA-256
checksum before extraction. `--local` remains available for a locally trusted
build. See [the integrity policy](CODE_SIGNING_POLICY.md). The published
`v0.16.0` release predates signing and remains unsigned.

## Configure Microsoft authentication

FerricDrive needs an Azure application registration with a client ID. The
application requests:

- `Files.ReadWrite.All`
- `offline_access`
- `User.Read`

For both personal and Microsoft 365 work or school accounts, create a
registration with **Accounts in any organizational directory and personal
Microsoft accounts** as its supported account types. In Authentication, add
the **Mobile and desktop applications** platform with `http://localhost` for
browser sign-in and enable public-client flows for device-code sign-in. Under
Microsoft Graph API permissions, add the delegated permissions
`Files.ReadWrite.All` and `User.Read`. The app requests `offline_access` for
refresh tokens. This public client does not need a client secret. See
[Microsoft's registration guide](https://learn.microsoft.com/en-us/graph/auth-register-app-v2).

On first run without a config, `onedrive-daemon` tries to create a new
registration through the signed-in Azure CLI. It includes `http://localhost`
and enables public-client flows. Setup keeps the CLI's tenant ID in the
generated config. To allow either account type in a new profile, cancel the
first sign-in, set `tenant_id = "common"` in the config below and restart.
Manual setup offers `common` when you press Enter at the tenant prompt.

Existing registrations stay unchanged. For an older registration missing
the browser redirect, ask its owner to add `http://localhost` under **Mobile
and desktop applications** and retry sign-in with the same account. Work or
school tenants can require administrator consent or block device-code sign-in.
Consult the tenant administrator if either policy prevents sign-in.

Create or edit the config below; do not overwrite an existing configuration:

```bash
mkdir -p "${XDG_CONFIG_HOME:-$HOME/.config}/onedrive-linux"
nano "${XDG_CONFIG_HOME:-$HOME/.config}/onedrive-linux/config.toml"
```

For a new config, use:

```toml
client_id = "xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx"
tenant_id = "common"
on_demand = true
delta_poll_interval_secs = 30
max_cache_size_gb = 10
upload_debounce_secs = 900
max_upload_threads = 4
max_download_threads = 4
excluded_patterns = ["*.tmp", "~$*", ".~lock.*", "desktop.ini", "thumbs.db"]
auth_method = "auto"
```

If `sync_dir` is omitted, FerricDrive uses the current user's `~/OneDrive`.
When setting it explicitly, use an absolute path; TOML deserialization does not
expand a literal `~`. Use a new, empty directory for testing: on-demand setup
may move existing contents aside when preparing the mount.

With a registration supporting both account types, `tenant_id = "common"`
allows either class to sign in, subject to tenant policy. Each current profile
holds only one account and drive. Do not sign a different account into existing
state; use separate Linux users for personal and work testing. See the
[recovery guide](docs/TOOLS.md#8-recovering-sync-state-and-sign-in).

Optional selective sync:

```toml
sync_folders = ["Documents", "Projects"]
```

When non-empty, the delta path records only selected top-level folders and their
descendants. Unselected folders remain untouched in OneDrive. In Files
On-Demand, creating or moving files outside that selection returns permission
denied. Save inside a selected folder or update the selection and restart.

`auth_method` accepts:

| Value | Behavior |
| --- | --- |
| `auto` | Browser with PKCE when a display is present, otherwise device code |
| `browser` | Always use browser authorization |
| `device_code` | Always display a code to enter on another device |

## Run

The release installer checks service activation and login startup. With
`--no-service`, files are installed without changing a running process or
its enablement. A checkout deployment starts the service and leaves login
enablement to you. To enable login startup and load the installed version,
close editors first and run

```bash
systemctl --user daemon-reload
systemctl --user enable onedrive-linux.service
systemctl --user restart onedrive-linux.service
systemctl --user status onedrive-linux.service
journalctl --user -u onedrive-linux.service -f
```

For a foreground development run:

```bash
RUST_LOG=info cargo run -p daemon
```

The daemon uses the session D-Bus. It continues without a tray if the desktop
tray is unavailable, but `odctl` and the flyout require the D-Bus interface.

## Files On-Demand

With `on_demand = true`, files in the configured sync directory are served by
FUSE. Opening a cloud-only file downloads it into the private cache. Pinned
files and folders are downloaded asynchronously and protected from eviction.

The default cache policy:

- the nominal limit is `max_cache_size_gb = 10`;
- automatic eviction protects files used in the last hour;
- pinned files and files with an unsent edit are never evicted;
- explicit **Free up space** removes the age grace but keeps the other
  protections;
- `max_cache_size_gb = 0` disables automatic cache limiting.

Because protected or recently used files cannot always be removed, cache usage
can exceed the nominal limit.

Edits wait `upload_debounce_secs` after their last change, 900 seconds by
default. The daemon attempts to flush waiting edits on shutdown for up to
60 seconds. Closed edits still waiting at restart enter the retry queue.
If the daemon stopped during a write, check `odctl failed-uploads` and export
the local copy for review. It may be incomplete.

## `odctl`

```bash
odctl status
odctl status --all
odctl metrics
odctl conflicts
odctl pause
odctl resume

odctl pin ~/OneDrive/Documents ~/OneDrive/Photos/family.jpg
odctl unpin ~/OneDrive/Photos
odctl pin-status

odctl auth
odctl auth --signout
odctl config

# Upload a specific local file:
odctl sync ~/OneDrive/Documents/report.docx
```

Use `odctl metrics` for a [path-free snapshot](docs/TOOLS.md#5-d-bus) of
drive size, inode use, cache, upload backlog and polling activity.

Pin, unpin, and sync requests are acknowledged after background work is queued;
use `odctl status` or the flyout to observe completion. `odctl sync PATH`
requires one regular file. Omitting the path or supplying a directory returns
an error. Whole-drive changes arrive through normal delta polling.

### Recover a stopped upload or conflict

In the flyout, choose **Review conflicting edits…**. Check the original
OneDrive location, select **Save a copy…** for the revision you want,
and choose a new absolute filename outside OneDrive. Wait for confirmation
before comparing the files. If the save cannot be confirmed, check the
destination and recovery history before retrying with a fresh filename.

In Files On-Demand, run `odctl conflicts` to see up to 50 active conflicts.
Use the original path and recovery ID to distinguish edits, even if the
same file changed several times or has since moved. The newest IDs appear
first. Export your local version and compare it with the OneDrive file.
Each export clears that version from the active conflict list. You can still
export it again. If snapshot storage is unavailable, make space for recovery
copies before editing the affected file again.

With the updated daemon running, use `odctl failed-uploads` to find the
recovery ID and reason. Choose a new filename outside OneDrive. For example,
to save recovery ID 12, run

```bash
odctl recover-upload 12 ~/recovered-report.docx
```

Compare the copy with the cloud version before deciding what to keep. Export
does not upload anything or remove the record. Recovery snapshots stay in
`recovery/` beside the database and consume disk space until removed. If
a snapshot was unavailable, export uses the current local source, which may
have changed. A missing source cannot be recovered by this command.

## Dolphin integration

`extensions/dolphin/` includes a KDE service menu and an optional
`KOverlayIconPlugin`. The plugin reads `user.onedrive.syncstate` from the FUSE
mount and does not contact Graph directly.

```bash
cmake -S extensions/dolphin -B build-overlay -DCMAKE_BUILD_TYPE=Release
cmake --build build-overlay
sudo cmake --install build-overlay
kquitapp6 dolphin
```

The main installer only builds it with `--with-dolphin-overlay` because KDE
Frameworks 6 development packages are required. See
[`extensions/dolphin/README.md`](extensions/dolphin/README.md).

## State and privacy

Default state paths are:

| Data | Path |
| --- | --- |
| Config | `~/.config/onedrive-linux/config.toml` |
| OAuth tokens | `~/.config/onedrive-linux/tokens.json` |
| SQLite state | `~/.local/share/onedrive-linux/sync.db` |
| Cached content | `~/.cache/onedrive-linux/files/` |
| Sync directory | `~/OneDrive` |

XDG environment variables may redirect the config/cache/data roots.
`tokens.json` contains credentials and must not be shared or committed.
FerricDrive has no analytics or telemetry; its configured network service is
Microsoft Graph plus user-selected authentication endpoints.

## Troubleshooting

**Database or sign-in failure.** Follow the [recovery procedure](docs/TOOLS.md#8-recovering-sync-state-and-sign-in)
before changing local state. An incomplete file listing stops the sync pass.
Leave the database and cache intact for the next poll.

**Config file not found.** Run the daemon's first-use setup or create the file
shown above.

**FUSE mount fails.** Check [device access and the mount helper](docs/TOOLS.md#6-files-on-demand-diagnostics)
and the configured directory with `findmnt`.
Use a dedicated directory without nested mounts or a symlink at the mountpoint.
Restarting the daemon recovers disconnected mounts marked `ferricdrive` for
your user. Older generic FUSE mounts require manual identification. Check
the owning application before unmounting anything.

**Startup reports a PID or lock conflict.** Check `systemctl --user status
onedrive-linux.service` and inspect the recorded PID with `ps -p PID -o pid,user,comm`.
A PID can be reused. Do not terminate a process or remove a lock based solely
on the number. An empty PID file after shutdown is expected.

**`odctl` cannot connect.** Start
`onedrive-linux.service` and check the session bus and daemon journal.

**A cloud file fails to open.** Check network status, sign-in, Graph errors in
the journal, cache capacity, and the item's state in `odctl status --all`.
FerricDrive intentionally fails rather than serving a partial or wrong-size
download.

**Dolphin has no emblems.** The overlay is optional. Verify it is installed in
Qt's plugin directory and restart Dolphin. Test the underlying xattr:

```bash
getfattr -n user.onedrive.syncstate ~/OneDrive/path
```

**No application menu entry.** Refresh the desktop database and verify the
per-user `onedrive-linux.desktop` entry.

## Development

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

On a host with FUSE:

```bash
ONEDRIVE_REQUIRE_FUSE=1 cargo test -p vfs --test mount_roundtrip
```

CI also runs a dependency security audit and builds the Dolphin overlay.
Start with [`CONTRIBUTING.md`](CONTRIBUTING.md), then use
[`docs/TASKS.md`](docs/TASKS.md) for the file map and change recipes.

## Releases and security

Releases are packaged by GitHub Actions with a SHA-256 checksum. Binaries and
archives are not currently signed; a checksum verifies corruption but not
publisher identity. See [`RELEASING.md`](RELEASING.md) and
[`CODE_SIGNING_POLICY.md`](CODE_SIGNING_POLICY.md).

Report vulnerabilities privately as described in
[`SECURITY.md`](SECURITY.md). Keep real tokens, item names, and personal paths
out of public reports.

## License

MIT. See [`LICENSE`](LICENSE).
