# Releasing FerricDrive

`docs/ENGINEERING.md` owns the build and test gates. `docs/ROADMAP.md` owns
milestone status.

## Versioning

FerricDrive follows SemVer while the project remains below 1.0. The seven
crate manifests currently carry their versions independently and are released
as one application. Change all seven versions together unless the package
layout is deliberately split.

Release tags use `vX.Y.Z`. The release workflow also accepts a manually
entered version and normalizes a missing leading `v`.

`ONEDRIVE_RELEASE_VERSION` is stamped into release binaries. Builds without it
report the Cargo package version followed by `(development build)`.

## Pre-release checklist

1. `main` is green in CI.
2. Confirm user data behavior through the current VFS and sync tests.
3. Review `docs/CONTEXT.md`, `docs/ROADMAP.md`, and `CHANGELOG.md`; remove
   claims that do not match the code.
4. Update every crate version and run `cargo check --workspace` without
   intentionally updating unrelated dependencies.
5. Run:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
ONEDRIVE_REQUIRE_FUSE=1 cargo test --workspace
```

6. Commit the release as one logical unit.
7. Tag and push `vX.Y.Z`.
8. Watch the release workflow and inspect the generated archive and checksum.
9. Install and uninstall the archive on a clean test account. Check daemon,
   flyout, tray, `odctl`, sign-in, sync, pin/unpin, cache cleanup, and systemd
   startup as applicable.
10. Replace or curate generated release notes from `CHANGELOG.md`.

## What the workflow does

`.github/workflows/release.yml`:

1. installs Rust, D-Bus, pkg-config, FUSE 3, and their development packages;
2. resolves the version from the tag or dispatch input;
3. builds the workspace in release mode;
4. stages `onedrive-daemon`, `odctl`, and `onedrive-flyout`;
5. includes the service, installer, README, assets, and Dolphin extension;
6. creates an `onedrive-linux-<tag>-x86_64` tarball and SHA-256 checksum;
7. publishes both files to the GitHub Release.

The workflow does not sign binaries or archives. See
[`CODE_SIGNING_POLICY.md`](CODE_SIGNING_POLICY.md).

## Release recovery

Never reuse a published version number. If a release is bad:

1. mark the GitHub Release as affected and publish clear rollback guidance;
2. fix the issue and ship the next patch version;
3. preserve the failed tag and artifacts unless leaving them up would continue
   to expose users to harm.

Do not replace a published checksum silently.
