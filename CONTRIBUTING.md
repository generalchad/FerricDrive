# Contributing to FerricDrive

Bug reports, ideas, tests, and code are welcome. By participating, you agree to
follow the [Code of Conduct](CODE_OF_CONDUCT.md).

## First 15 minutes

You need a recent stable Rust toolchain and the Linux development packages used
by D-Bus and FUSE. On Debian or Ubuntu:

```bash
sudo apt install libdbus-1-dev pkg-config libfuse3-dev fuse3
git clone https://github.com/generalchad/FerricDrive.git
cd FerricDrive
cargo build --workspace
cargo test --workspace
```

The repository has seven crates:

```text
graph-client       Microsoft Graph and OAuth
sync-engine        orchestration, SQLite state, local/remote sync
vfs                FUSE Files On-Demand filesystem
daemon             process setup, tray, D-Bus, notifications
tray + flyout      desktop integration and status UI
cli                odctl control client
```

Read `docs/TASKS.md` for the file map and recipes. `docs/CONTEXT.md` explains
the current behavior, and `docs/ENGINEERING.md` owns the engineering rules.

## Report a problem

Use the [issue forms](https://github.com/generalchad/FerricDrive/issues/new/choose)
for bugs and features. Include the FerricDrive version, distribution, desktop,
install method, relevant `journalctl` output, and whether Files On-Demand was
enabled. Redact paths, account names, item names, tokens, and Graph responses.

Report security problems privately as described in
[`SECURITY.md`](SECURITY.md).

## Make a change

1. Find the smallest crate that owns the behavior. The dependency direction is
   documented in `docs/CONTEXT.md`.
2. Follow the matching recipe in `docs/TASKS.md`.
3. Preserve user data in every partial-failure state. A failed upload, delete,
   migration, or unmount must remain diagnosable and recoverable.
4. Add focused unit or integration tests. FUSE behavior belongs in
   `crates/vfs/tests/`; Graph behavior should use the mock-server patterns in
   `graph-client` and the VFS round-trip test.
5. Update `docs/CONTEXT.md` for behavior changes and `CHANGELOG.md` for changes
   users can notice.
6. Follow the [validation checklist](docs/ENGINEERING.md#1-environment-and-gates)
   for every applicable change type. Run the local gates including the
   SonarQube secrets scan. Include test results and remaining manual checks
   in your PR. Merge requires passing CI and a passing SonarQube Quality Gate
   for the revision under review.

## Pull requests

SonarQube is how we keep up with code health, and it only analyzes pull requests
and `main`. Open yours early and
[act on its findings](docs/ENGINEERING.md#keep-sonarqube-running).

Keep a pull request to one logical change. Explain the user-visible outcome,
failure modes considered, and validation performed. Do not include tokens,
real OneDrive item names, or a personal database/configuration.

FerricDrive is licensed under the [MIT License](LICENSE).
