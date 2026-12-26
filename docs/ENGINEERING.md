# ENGINEERING

Rules for every FerricDrive change. `CONTEXT.md` explains the current system,
`TASKS.md` maps work to files, and `TOOLS.md` describes commands and diagnostics.

## 1. Environment and gates

FerricDrive targets Linux and uses Rust 2021. Development and tests need
`pkg-config`, D-Bus development libraries, `libfuse3-dev`/FUSE 3, and a recent
stable Rust toolchain.

### Before each local commit

1. Classify the change using every applicable row below. Document the intended
   behavior, failure path, and recovery steps for changes affecting user data.
   Add a regression test that exercises the original failure for each bug fix.
2. Run the focused tests and the applicable commands below. Fix failures and
   rerun affected gates after any edit. Keep the change and its tests,
   migrations, and documentation together.
3. Inspect `git status --short` and `git diff`. Run `git diff --check`, stage
   only the intended files, review `git diff --cached` and require
   `git diff --cached --check` to pass. Include new files in this review.
4. Run `sonar analyze secrets <changed-files...>` on the staged files still
   present, including tests and documentation. Use the authenticated SonarQube
   CLI and the project binding in `.vscode/settings.json`. Resolve findings
   without copying secret values into logs or reports. Run connected
   SonarQube IDE checks where available. Record any unavailable checks.
5. Commit only after applicable local gates pass. Report commands, outcomes,
   skips, remaining CI gates, and manual acceptance steps. A failed or
   unavailable required gate stays open. Never weaken a gate to get a pass.

For **every code change**, including build scripts and workflow logic, run

```bash
cargo fmt --all
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

On a FUSE-capable host require the real mount tests. CI requires them on
every code change. If the host lacks FUSE, record that gap and require CI
evidence before merge.

```bash
ONEDRIVE_REQUIRE_FUSE=1 cargo test -p vfs --test mount_roundtrip
```

### Additional requirements by change

| Change | Required tests and evidence | Documentation |
| --- | --- | --- |
| Documentation only | Check links, commands and claims against the repository. Run diff and SonarQube secrets checks. Rust gates are optional. | Update the owning document in section 7 and check references. |
| Rust internals or refactor | Focused unit tests and existing behavior tests for each affected crate. | Explain any new invariant or architectural boundary in `CONTEXT.md`. |
| Graph, OAuth or transfers | Mock requests and check preconditions, failure, bounded retry and recovery. Record any remaining real-account checks. | Document protocol behavior and safe recovery. |
| Database, queue, cache or sync | Exercise old and new fixtures for schema changes, rollback, restart, interrupted writes and preservation of unsent bytes as applicable. | Specify compatibility, migration and recovery in `CONTEXT.md`. |
| FUSE or selective sync | Cover kernel-visible operations in `mount_roundtrip`, including failure and remote side effects. Check both sync modes for shared policy. | Describe mount semantics and user recovery. |
| Configuration, CLI, UI, D-Bus or daemon | Test old defaults and serialization, input errors, client compatibility, and asynchronous completion where applicable. Check startup and shutdown for lifecycle changes. | Update help, `README.md` and `TOOLS.md` for affected user tasks. |
| Dolphin or xattrs | Run `cargo test -p vfs --test xattr_states_have_overlays`, build the plugin and record KDE acceptance. | Record supported versions and manual overlay checks. |
| Dependencies, CI, installer or packaging | Check the lockfile and audit for dependency changes. Run `python3 -B .github/scripts/test_release_version.py` for packaging, syntax and offline tests for changed scripts, and isolated install checks for changed artifacts. | Update installation instructions, `RELEASING.md` and integrity policy as applicable. |
| Release | Complete the checklist in `RELEASING.md`, verify the artifacts and record clean-account acceptance. | Curate `CHANGELOG.md` and review milestone status. |

For every row, update `CONTEXT.md` when behavior changes, `CHANGELOG.md` for
user-visible changes, and `ROADMAP.md` and `TASKS.md` when status or plans
change. If a behavior cannot be automated, explain why and give reproducible
manual steps with expected results.

### Keep SonarQube running

SonarQube is how the project keeps up with code health, so work in a way that
lets it run on every change. SonarQube Cloud analyzes pull requests and `main`.
A pushed branch without a pull request is never analyzed, and local commits are
not either.

1. Open a pull request into `main` as soon as a branch has something to analyze,
   and push each finished commit to it.
2. Wait for the analysis of the latest commit, then read the gate and every
   issue, not only the ones that fail the gate:

   ```bash
   sonar quality-gate status --project generalchad_OpenDrive --pull-request "$PR_NUMBER" --all
   sonar list issues --project generalchad_OpenDrive --pull-request "$PR_NUMBER"
   ```

3. Fix what the change introduced. If a finding is wrong or not worth fixing,
   say why in the pull request. Do not silence rules or exclude files to pass.
4. Leave older findings in untouched code for a change of their own.

### Before merge and release

Require successful CI for the candidate revision, including workspace version
checks, formatting, Clippy, tests with mandatory FUSE, Rust security audit,
the KDE Dolphin build and the [release archive smoke test](../RELEASING.md#test-the-archive-locally).
Require a passing **SonarQube Quality Gate** for the
same revision. Confirm the analyzed commit in SonarQube, review new issues
and security hotspots, and record the analysis link and verdict. For example,
use the project key from the repository binding and the relevant selector

```bash
sonar quality-gate status --project generalchad_OpenDrive --pull-request "$PR_NUMBER" --all
sonar quality-gate status --project generalchad_OpenDrive --branch "$BRANCH" --all
```

Use the PR command for review and the branch command for the release candidate.
A local secrets scan, editor analysis, an older green branch result or a
successful analysis submission cannot establish the candidate's verdict.
Wait for processing. Missing, skipped, stale, pending or failed checks block
sign-off. Fix issues and rerun all affected checks on the updated revision.
Record required operator acceptance before declaring a release ready.

## 2. Design priorities

1. **Never lose user data.** A local edit, remote conflict, uncertain delete,
   failed upload, or migration failure must remain present or explicitly
   recoverable.
2. **Represent state explicitly.** Prefer typed states and persisted transitions
   to booleans whose meaning depends on call order.
3. **Bound background work.** Transfers, retries, database query sizes, D-Bus
   responses, caches, and inode maps must not grow without a bound.
4. **Separate concerns.** Graph I/O belongs in `graph-client`; synchronization
   policy in `sync-engine`; filesystem semantics in `vfs`; user/process control
   in the binaries and UI crates.
5. **Make failure visible.** Errors are state, events, notifications, or
   explicit return values. Do not silently report a failed action as complete.
6. **Keep docs narrow.** Explain behavior, reasons, invariants, and decisions
   that code cannot make obvious. Do not duplicate every field or CLI option.

## 3. Architecture rules

The high-level dependency graph is:

```text
daemon -> {graph-client, sync-engine, vfs, tray}
flyout -> daemon D-Bus interface
cli    -> daemon D-Bus interface
vfs    -> {graph-client, sync-engine}
sync-engine -> graph-client
graph-client -> no workspace crate
tray -> sync-engine
```

- Keep Microsoft Graph HTTP details, retries, and OAuth in `graph-client`.
- Keep durable item state, upload queues, delta reconciliation, filtering,
  pinning, and cache policy in `sync-engine`.
- Keep Linux filesystem operations and FUSE inode semantics in `vfs`.
- The daemon may integrate crates, but should not reimplement sync policy.
- D-Bus is a process boundary. Changing a method or result type is a
  compatibility decision; version or preserve existing clients when practical.
- UI crates consume bounded status data and asynchronous actions. A successful
  D-Bus call is not proof that a queued pin, upload, or sync has completed.

## 4. Data safety

- Treat the sync directory, cache, database, and token file as user data.
- Persist an upload session or queue entry before relying on a later retry.
- Evict only unpinned files whose only copy is recoverable from OneDrive.
- Never evict a cache file backing an unsent edit.
- Preserve a local copy when a remote change conflicts with a local edit.
- Use ETags/preconditions where the Graph operation supports them.
- A new schema column must have a default or migration path so existing
  databases continue to open.
- Never log access tokens, refresh tokens, authorization codes, Graph response
  bodies, or complete user paths.

## 5. Error handling and comments

- Library and integration code should return typed or contextual errors.
- Background loops log actionable failures and keep the system recoverable.
- A retry needs a bound, state transition, and an eventual user-visible terminal
  state.
- Do not use `unwrap` or `expect` on production external input, I/O, process
  state, or persisted data.
- Comments explain invariants and non-obvious platform behavior, not the next
  line of Rust.
- Cite a protocol, upstream issue, or implementation note when a workaround
  would otherwise be easy to "simplify" incorrectly.

## 6. Testing

Tests sit near the behavior they protect. Use:

- crate unit tests for parsing, state transitions, and pure helpers;
- mock Graph responses for HTTP/auth/transfer behavior;
- SQLite-backed tests for persistence and migration behavior;
- FUSE integration tests for kernel-visible read/write/rename/delete semantics;
- source-contract tests only for a deliberately narrow cross-language invariant,
  such as the VFS xattr values consumed by the Dolphin plugin.

Do not weaken the FUSE test skip guard in CI. Do not add timing assertions that
depend on a loaded runner; use synchronization and bounded waits.

## 7. Documentation and commits

| Fact | Home |
| --- | --- |
| Fields, defaults, variants, constants, command options | Code/schema/CLI help |
| Current architecture and non-obvious behavior | `docs/CONTEXT.md` |
| Engineering and gate rules | `docs/ENGINEERING.md` |
| Commands and diagnostics | `docs/TOOLS.md` |
| Product decisions, milestones, status | `docs/ROADMAP.md` |
| Ready work and recipes | `docs/TASKS.md` |
| User setup and behavior | `README.md` |
| Release history | `CHANGELOG.md` and GitHub Releases |
| Historical investigations | `DEVLOG.md` |

Update behavior and its documentation in the same change. Commit messages use
a short type prefix (`feat:`, `fix:`, `refactor:`, `docs:`, `test:`, `ci:`,
`release:`) and explain why in the body when the diff does not.
