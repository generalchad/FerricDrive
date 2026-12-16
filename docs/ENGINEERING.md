# ENGINEERING

Rules for every FerricDrive change. `CONTEXT.md` explains the current system,
`TASKS.md` maps work to files, and `TOOLS.md` describes commands and diagnostics.

## 1. Environment and gates

FerricDrive targets Linux and uses Rust 2021. Development and tests need
`pkg-config`, D-Bus development libraries, `libfuse3-dev`/FUSE 3, and a recent
stable Rust toolchain.

Run the same gates as CI:

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

For a host with FUSE available, require the end-to-end mount test instead of
allowing its environment-dependent skip:

```bash
ONEDRIVE_REQUIRE_FUSE=1 cargo test -p vfs --test mount_roundtrip
```

CI additionally runs a Rust security audit and builds the KDE Dolphin overlay
on Arch Linux.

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
