# AGENTS.md

FerricDrive is a native OneDrive client for Linux, written in Rust. It combines
Microsoft Graph synchronization, a FUSE Files On-Demand mount, a systemd user
service, a D-Bus control surface, a tray/flyout UI, and a command-line client.

## Read first

1. `docs/TASKS.md` for the file map, task recipes, and ready work.
2. `docs/ENGINEERING.md` for build commands, architectural boundaries, and
   safety rules. Read it fully before adding a crate, dependency, API, or
   cross-process protocol.
3. `docs/CONTEXT.md` for how the current system behaves. Read the overview and
   the sections your change touches.
4. `docs/ROADMAP.md` for milestones and decisions. Treat `DEVLOG.md` as
   historical context, not the live plan.

## Non-negotiables

- User data is more important than sync progress. Never turn an uncertain
  local/remote state into a deletion or overwrite.
- Changes to persisted data must be backward compatible, or include an
  explicit migration and recovery path.
- Keep Graph, filesystem, storage, process integration, and UI concerns in
  their existing crates.
- Public behavior, configuration, D-Bus methods, and FUSE semantics need tests
  or a documented reason that they cannot be automated.
- Never place tokens, client secrets, request bodies, or user file contents in
  logs or documentation.
- SonarQube is how this project keeps up with code health. Always work in such
  a way that it runs: it analyzes only pull requests and `main`, so every change
  needs an open pull request. Read its findings and act on them, as described in
  [ENGINEERING.md](docs/ENGINEERING.md#keep-sonarqube-running).
- Apply every matching change category and gate in
  [ENGINEERING.md](docs/ENGINEERING.md#additional-requirements-by-change).
  Run SonarQube secrets checks on changed files before each local commit.
  Require all applicable tests, CI and the SonarQube Quality Gate for the
  exact candidate revision before merge or release. Report gaps explicitly.
- Run `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings`,
  and `cargo test --workspace` before calling a code change complete.

## Delivery and commits

- Finish each task with the smallest coherent, granular commits that preserve a
  reviewable history. Do not combine unrelated behavior, refactors, or
  documentation into one commit.
- Each commit must include the tests, migrations, and directly related
  documentation for its logical change, and must pass the applicable validation
  gates before it is created. Documentation-only commits require the same
  `diff --check` discipline but not Rust build gates.
- Inspect the worktree before staging. Include only files belonging to the
  current logical unit; never commit or revert unrelated user changes.
- Commit completed work locally, then push the work branch and open or update
  its pull request into `main` so that SonarQube analyzes it. Do not merge, push
  to `main`, force-push, amend existing commits, or alter branch history unless
  the user explicitly asks.
- Report any validation gap or human-only acceptance step in the final response
  and leave it visible rather than presenting the task as fully verified.

## Destructive operations

Ask before deleting or overwriting data outside build output or files created
during the current task. In particular, do not clear the sync database, token
file, cache, sync directory, FUSE mountpoint, or systemd user configuration
without explicit approval.

## Documentation

Code owns exact field lists and implementation details. Update `docs/CONTEXT.md`
when behavior changes, `docs/ROADMAP.md` when a plan or status changes, and
`CHANGELOG.md` for user-visible changes. Do not copy volatile lists into prose
when the source, schema, or CLI help already owns them.
