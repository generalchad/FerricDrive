# OneDrive capability matrix

Use these user tasks to compare Linux behavior against the Windows OneDrive
experience. The scope comes from the [roadmap](ROADMAP.md#5-onedrive-parity-definition).
This is a proposed acceptance baseline. It makes no overall parity claim.

**Complete** means the named, narrow target has an automated check. **Required**
needs implementation, additional tests or operator evidence for Linux 1.0.
**Deferred** marks later work. **Not applicable** covers Windows-only integration.
Reserve **API-blocked** for a demonstrated provider limitation with a reference
and a documented fallback. A missing implementation alone is insufficient.

Test names below are filters for the [workspace suite](ENGINEERING.md#1-environment-and-gates).
For manual comparisons use disposable profiles and matching test data. Record
both client versions, platform, account class, expected and observed outcomes
and any differences. Link evidence to the tested revision. Do not attach
credentials, item identifiers, paths or file contents.

| Capability | Owner | Support target | Evidence or acceptance test | Status |
| --- | --- | --- | --- | --- |
| Cloud placeholders | vfs | Read through the mount and reject short downloads | `edit_through_the_mount_reaches_onedrive`, `a_short_download_is_refused_rather_than_served_truncated` | Complete |
| Pin and unpin | sync-engine | Keep selected descendants readable offline across restart | Pin a nested folder, restart offline, read every file, reconnect and unpin | Required |
| Free space | sync-engine | Reclaim evictable cache while protecting pins and queued bytes | `an_explicit_free_up_takes_everything_evictable`, `pinned_and_queued_files_are_never_candidates` | Complete |
| Personal and work accounts | graph-client | Sign in and refresh in separate single-account profiles | [O2](TASKS.md#o2-validate-personal-and-work-account-sign-in): browser and device code, denial and expiry with both account classes | Required |
| Concurrent accounts and drives | sync-engine | Isolate roots, cursors, transfers and recovery per account | A2 migration and restart with colliding remote IDs, then disconnect one root | Deferred |
| Shared files and folders | graph-client | Resolve shared identities without mutating the wrong drive | `root_and_remote_items_are_skipped` covers current exclusion. Test access revocation before enabling sync | Deferred |
| SharePoint and Teams libraries | graph-client | Discover and select separate library roots | Select two libraries with matching names, restart and revoke one | Deferred |
| Sharing and link management | flyout | Create, inspect and revoke access through an agreed UI or web handoff | Verify permissions with a second test user before and after revocation | Deferred |
| Selective sync | sync-engine | Enforce top-level selection in both modes | `selective_mount_rejects_out_of_scope_mutations_before_graph` plus nested moves and restart in full sync | Required |
| Known folder backup | sync-engine | Opt in and stop without losing existing local files | Start with a populated directory, interrupt setup, roll back and compare | Deferred |
| Conflict preservation and export | daemon | Export each stopped FUSE revision independently | `fuse_conflict_can_be_exported_over_dbus_after_delta_and_eviction`, `repeated_retry_conflicts_have_independent_exports_after_restart` | Complete |
| Conflict presentation and resolution | flyout | Show both versions and allow deliberate resolution | `export_waits_for_confirmation_and_keeps_the_selected_revision_on_failure`, `only_an_older_daemon_triggers_the_legacy_conflict_lookup` plus [two-client review and export](TASKS.md#o-ongoing-acceptance) | Required |
| Shell menus, overlays and tray | tray, vfs, Dolphin extension | Plasma and GNOME targets in the [platform matrix](PLATFORMS.md) | Run [session acceptance](PLATFORMS.md#session-acceptance) with and without a tray host | Required |
| Windows Explorer extensions | Windows platform backend | Outside Linux scope | Revisit shell actions and placeholders on Windows under A6 | Not applicable |
| Offline polling and reconnect | sync-engine | Keep cursor on outage and resume on the same endpoint | `offline_poll_preserves_cursor_then_resumes_on_the_same_endpoint` | Complete |
| Offline writes and sleep | sync-engine, vfs | Preserve edits through suspension, restart and network loss | `shutdown_recovers_closed_edits_and_preserves_incomplete_writes`, `offline_creates_and_deletes_sync_after_restart`, `kept_file_and_folder_after_remote_delete_survive_restart_without_reuploading`, `missing_or_mismatched_marker_blocks_offline_and_live_deletes_and_recovers` plus suspend during transfer and compare after reconnect | Required |
| Throttling | graph-client | Honor retry delays and stop at a finite budget | `metadata_429_retries_then_succeeds`, `metadata_429_budget_exhausts_after_four_requests`, `metadata_429_large_delay_stops_without_waiting`, `metadata_503_retry_after_is_honoured`, `chunked_upload_429_then_success_keeps_range_and_body`, `chunked_upload_429_exhaustion_is_rate_limited`, `throttled_upload_pass_stops_after_one_entry`, `throttled_session_probe_keeps_saved_session`, `a_throttled_close_keeps_the_edit_queued_and_bytes_intact` | Complete |
| Bandwidth controls | sync-engine | Limit upload and download rates independently | Measure throughput against configured budgets and verify resume | Deferred |
| Pause and resume | daemon | Explain which work stops and resume pending changes | `changes_made_while_paused_are_sent_on_resume` covers local changes in full sync. Pause before a local edit and a remote change, inspect traffic in both modes, resume and verify both | Required |
| Quota, notifications and progress | daemon, flyout | Bound refresh work and keep status responsive | `only_one_background_refresh_runs_at_a_time`, `activity_recovers_from_a_burst_and_remains_bounded` plus desktop notification checks | Required |
| Create and atomic rename | vfs | Adopt the server ID and retain the destination revision | `a_file_created_through_the_mount_is_readable_and_adopts_its_real_id`, `replacement_uses_the_target_revision_and_recovers_conflicts` | Complete |
| Move and delete | sync-engine, vfs | Keep unsent work if a remote mutation fails | `a_refused_delete_keeps_the_row_and_an_already_deleted_one_drops_it`, `a_newer_remote_revision_survives_a_local_delete_and_comes_back`, `a_deleted_folder_with_unseen_remote_content_is_kept_and_restored` cover deletes in full sync. `a_renamed_file_keeps_its_item`, `a_renamed_folder_moves_once_with_everything_waiting_inside`, `a_name_taken_on_onedrive_loses_neither_file` cover moves inside it. `moving_a_file_out_deletes_the_revision_this_device_had`, `a_newer_revision_survives_moving_the_file_out` cover moves out of it. `offline_file_rename_and_move_into_new_folder_send_as_moves`, `offline_delete_preserves_newer_remote_revision_and_unseen_folder_content` cover restarts. Move across folders and inject denied rename and delete in both modes. Compare local bytes and remote IDs | Required |
| Trash and restore | graph-client, vfs | Specify local trash versus cloud recycle behavior | Compare file-manager trash, permanent delete and remote restore with pending edits on a disposable drive | Required |
| Large drives and small files | sync-engine | Bound work and recover backlog over sustained use | `large_drive_replays_after_sqlite_failure_without_skipping_a_batch`, `restart_drains_large_mixed_backlog_in_bounded_passes` plus [P4](TASKS.md#p4-validate-long-running-metrics-on-real-drives) | Required |
| Install, upgrade and uninstall | release tooling | Verify publisher, preserve state and start at login | `test_upgrade_and_uninstall_preserve_state` plus [published release checks](../RELEASING.md) | Required |
| Database and token recovery | daemon, sync-engine | Recover a stopped profile without losing edits | `failed_migration_rolls_back_schema_and_version` plus [recovery exercise](TOOLS.md#8-recovering-sync-state-and-sign-in) | Required |
| Account removal | daemon, cli | Separate sign-out from data removal and protect pending edits | Verify credential revocation, restart and recovery without cross-account uploads before allowing account switches | Required |
