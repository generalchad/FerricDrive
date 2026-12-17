# Releasing FerricDrive

`docs/ENGINEERING.md` owns the build and test gates. `docs/ROADMAP.md` owns
milestone status.

## Versioning

All crates inherit `workspace.package.version` from the root `Cargo.toml`.
Release tags use `vX.Y.Z`. Manual dispatch accepts the same version with
or without the leading `v`. Preview the validated tag from the repository
root with `python3 .github/scripts/release_version.py` (Python 3.11 or later).
Any mismatch stops packaging.

`ONEDRIVE_RELEASE_VERSION` is stamped into release binaries. Builds without it
report the Cargo package version followed by `(development build)`.

## Pre-release checklist

1. `main` is green in CI.
2. Confirm user data behavior through the current VFS and sync tests.
3. Review `docs/CONTEXT.md`, `docs/ROADMAP.md`, and `CHANGELOG.md`; remove
   claims that do not match the code.
4. Update the workspace version and run `cargo check --workspace`. Include
   the resulting `Cargo.lock` version changes in the release commit.
5. Run:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
ONEDRIVE_REQUIRE_FUSE=1 cargo test --workspace
```

6. Complete the [local gates](docs/ENGINEERING.md#before-each-local-commit)
   including the SonarQube secrets scan and commit the release as one logical
   unit. Before tagging, verify [CI and SonarQube](docs/ENGINEERING.md#before-merge-and-release)
   both passed on the exact release commit. Record the evidence and any
   required operator acceptance. Stop if any required gate is unresolved.
7. Tag and push `vX.Y.Z`.
8. Watch the release workflow and inspect the generated archive and checksum.
   Confirm the archive, checksum and signature bundle appear under
   `generalchad/FerricDrive` on GitHub. On isolated test accounts run
   `./install.sh --version vX.Y.Z --no-service` with the published tag and
   `./install.sh --no-service` for latest. Confirm the
   Sigstore identity and checksum checks succeed, and compare the installed
   binaries and icons with the expected unpacked release. Record the tag, asset
   names and results.
9. Install and uninstall the archive on a clean test account. Check daemon,
   flyout, tray, `odctl`, sign-in, sync, pin/unpin, cache cleanup, and systemd
   startup as applicable.
10. Replace or curate generated release notes from `CHANGELOG.md`.

## Test the archive locally

On Linux x86-64, install the build dependencies, FUSE 3 utilities and
`dbus-run-session`. From the root of a Git checkout, run

```bash
bash .github/scripts/build_release.sh
```

This runs the same locked release build, packaging and smoke test as CI.
Only tracked assets and extension sources enter the package.
Pass the intended tag as an argument to check it against the workspace.
The archive and checksum are written to `target/dist/`. To repeat the test
on that local build, run

```bash
bash .github/scripts/test_release.sh "$(python3 -B .github/scripts/release_version.py)"
```

Use only trusted local builds. The test checks the checksum before extracting
the archive and running its installer with `--local --no-service`. It uses a
temporary home and runtime directory, a private session bus and a stub for
`systemctl`. It compares installed binaries and icons with the archive, checks
the service and desktop commands and verifies the release tag with
`odctl --version`. The daemon starts in full local sync mode with an offline
test configuration. It must answer `odctl status` and `odctl metrics` and exit
cleanly on SIGTERM. Offline installer tests exercise a checksummed fixture
upgrade, rejection before replacement, service failure and ordinary uninstall.
Record [session acceptance](docs/PLATFORMS.md#session-acceptance) for each
desktop included in a support claim.

A failure blocks publication. Fix the build or installer and rerun the full
build command. Published downloads, live sign-in, systemd activation and the
graphical desktop still require the clean-account checks above.

## What the workflow does

`.github/workflows/release.yml`:

1. builds and smoke-tests the release archive in a read-only build job;
2. uploads the tested archive and checksum to an isolated publish job;
3. checks the checksum, installs a pinned Cosign version, and signs the
   archive with GitHub Actions OIDC and Sigstore;
4. verifies the signature against the exact release workflow identity;
5. publishes the archive, checksum and `.sigstore.json` bundle only on success.

The installer requires Cosign for remote release installs and checks both
signature and checksum before extraction. Local `--local` installation remains
available for a trusted local build. The current published release predates
this workflow and remains unsigned; see
[`CODE_SIGNING_POLICY.md`](CODE_SIGNING_POLICY.md) for identity and incident
response details.

The build job installs Rust, D-Bus, pkg-config, FUSE 3 and their development
packages; checks the requested tag against the workspace version; builds and
stages the daemon, CLI, flyout, service, installer, documentation, assets and
Dolphin extension; and smoke-tests the archive before handoff.

## Release recovery

Never reuse a published version number. If a release is bad:

1. mark the GitHub Release as affected and publish clear rollback guidance;
2. fix the issue and ship the next patch version;
3. preserve the failed tag and artifacts unless leaving them up would continue
   to expose users to harm.

Do not replace a published checksum silently.
