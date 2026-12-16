# Release artifact integrity policy

FerricDrive release archives are not currently code-signed. The release
workflow publishes a SHA-256 checksum, but a checksum alone does not identify
the publisher or prove that the release page has not been changed by an
attacker with repository access.

## What official releases should contain

Official tagged releases built by
`.github/workflows/release.yml` contain a Linux x86-64 archive, a detached
`.sha256` file, the daemon and control binaries, the flyout, installer scripts,
the systemd unit, assets, and the optional Dolphin extension sources.

Pull-request builds, local builds, forks, and manually assembled archives do
not receive an official release claim.

## Source and build provenance

- Repository: <https://github.com/generalchad/FerricDrive>
- License: MIT
- Build system: clean GitHub-hosted runners
- Release trigger: a `v*` tag or an explicitly dispatched workflow run
- Dependency lock: `Cargo.lock` is present; release builds should not update it

## Verify a download

```bash
sha256sum -c onedrive-linux-vX.Y.Z-x86_64.tar.gz.sha256
```

Also verify that the release came from the expected repository and inspect the
archive before running `install.sh`:

```bash
tar tzf onedrive-linux-vX.Y.Z-x86_64.tar.gz | sed -n '1,80p'
```

Reviewing the installer is important because it writes user-level binaries and
desktop/systemd configuration.

## Future signing

Adding signatures requires a documented public-key distribution mechanism,
release-runner isolation, key-storage and revocation procedures, and installer
support for rejecting unverified downloads. Do not describe the project as
signed until verification is implemented end to end.

Report suspicious artifacts or checksum mismatches through
[`SECURITY.md`](SECURITY.md).
