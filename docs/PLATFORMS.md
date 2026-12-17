# Linux support matrix

FerricDrive is pre-1.0. These are test targets. For a particular revision,
use the [CI jobs](../.github/workflows/ci.yml) and the acceptance record
below before claiming support. A container install cannot verify a desktop.

| Environment | Scope | Evidence still needed |
| --- | --- | --- |
| Ubuntu hosted runner (`ubuntu-latest`) | Workspace tests with mandatory FUSE 3, offline installer and release archive on a private bus | Login, live sync and desktop checks |
| Debian 12 slim and Fedora latest containers | Offline installer with fixture upgrades, failure paths and a simulated user manager | CI run, native binaries, real service and mounts |
| Arch Linux rolling container | Dolphin plugin build against Qt 6 and KDE Frameworks 6 KIO | Runtime menus and emblems under Plasma 6 |
| CachyOS rolling, x86-64 | Local M7 checks with FUSE 3.18.3, Qt 6.12.1 and KIO 6.33.0 | Login and desktop checks |
| Plasma 6 with its StatusNotifier host | Tray, flyout and Dolphin integration target | Operator session |
| GNOME with a StatusNotifier-compatible AppIndicator extension | Tray and flyout target | Operator session with extension name and version |
| GNOME without a tray host or a headless session | Daemon and CLI via session D-Bus | Confirm sync and controls survive absent tray |

## Requirements

- Official archive target is Linux x86-64. A systemd user manager is needed
  for the installed service and login startup. A foreground daemon can run
  without it. CLI and flyout control need a session bus in the same user session.
- Files On-Demand requires FUSE 3, `fusermount3` and read/write access to
  `/dev/fuse` as the desktop user. Full local sync does not mount a filesystem.
  The installer checks for the helper even on full-sync systems.
- The optional Dolphin plugin targets Qt 6 and KF6. No KF5 plugin or native
  GNOME file-manager extension is packaged. Tray state uses StatusNotifier.
- Capture exact versions for rolling targets from each run. CI records
  the Ubuntu runner, systemd and FUSE versions and the Arch build dependencies.
  A minimum systemd or KF6 minor version has yet to be established.

## Session acceptance

Use a disposable user and test drive. Record the commit, distribution, desktop
and session type, tray host, relevant versions, install source and outcomes.
Keep paths, credentials and file contents private.

1. Follow the [release checklist](../RELEASING.md) for a clean install and
   upgrade. Verify `systemctl --user is-enabled onedrive-linux.service` and
   `systemctl --user is-active onedrive-linux.service` separately. Log out and
   back in. Require one daemon and a successful `odctl status`. With
   `--no-service` verify existing startup settings stay unchanged.
2. Follow the [mount checks](TOOLS.md#6-files-on-demand-diagnostics). Read a
   placeholder, edit it, close it and confirm the remote change. Repeat in
   full sync using a separate test profile. Verify `odctl metrics` responds.
3. On each tray host check icon changes, opening the flyout and pause/resume.
   Without a host verify CLI control after login. In Dolphin verify cloud,
   pinned and pending emblems, then pin and unpin through the context menu
   and confirm the resulting state. Record any missing desktop features.
4. Upgrade with a pending edit and verify its recovery. Verify ordinary
   uninstall preserves user state. Check purge only on a separately authorized,
   disposable profile. Record published checksum and signature checks separately.
