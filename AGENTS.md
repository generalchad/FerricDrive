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
- Run `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings`,
  and `cargo test --workspace` before calling a code change complete.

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
