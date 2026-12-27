# M2 review findings

Each finding has a test that fails before the fix. "Hollow" means a test that passed without
checking what its name says.

| ID | Where | Finding | Test | Status |
|----|-------|---------|------|--------|
| H1 | codec (`record.rs`) | **Hollow test.** `prop_any_single_bit_flip_is_detected` drew the byte index from all of `usize` and skipped out-of-range cases, so almost every case was skipped; it also accepted a flip that decoded to the same record. Fixed: index modulo length, and any `Record` result fails. Mutation-checked by disabling the CRC comparison: caught at once. | `prop_any_single_bit_flip_is_detected` | fixed |
| F1 | file log (`file_log.rs`, R5) | **Lost middle segment.** A segment roll synced only the current segment's data, not the directory. Two rolls without a full sync could lose the name of a middle segment on power loss while keeping a later one: a gap in the log, so recovery failed with `Corrupt` on data that was synced. The subagent's property test **skipped seeds that returned `Corrupt`**, calling it "legitimate", which hid the bug. Fixed: a roll does a full sync (data + directory). | `prop_power_loss_keeps_a_prefix_with_everything_synced` (no longer skips; fails on seed 48 before the fix; 5 000 seeds pass after) | fixed |
| F2 | file log + `MemLog` + `recover` (contract) | **Truncation lowered `tail`.** `FileLog::tail` was computed from the in-memory index, which `truncate` empties, so after a checkpoint and truncation the next append was rejected (`OutOfOrder`) and the caller got `Indeterminate`. The subagent reported this as a rule to add ("the process cannot continue after `truncate_log`") and also loosened `recover` to accept any engine ahead of the log, documenting that "corruption is detected by the checkers, not by this function". Fixed in the contract (maintainer): truncation never lowers `tail` while the log is open; with no known tail any first LSN is accepted; `recover` checks **continuity** (a log starting after `applied + 1` is `Corrupt`). Same rules for `MemLog`. | `f2_writes_continue_after_truncate_without_restart` (fails before), `f2_gap_between_engine_and_log_is_corrupt`, `f2_engine_ahead_of_truncated_log_is_fine_and_replays_the_rest` | fixed |
| G1 | process tests | **Untested path.** `fsyncgate_reload_rewinds` set `sync_error` to ALWAYS, so the rewind's own sync failed too and only the fatal path ran; the main S4 path (rewind succeeds, process continues) was never exercised. Added `SimFs::fail_next_syncs(n)` and a test of the success path over 50 seeds. | `s4_one_failed_sync_rewinds_and_continues` | added |

Lessons so far: twice in M2, a subagent wrote a test whose escape hatch (skip out-of-range,
skip on `Corrupt`) hid exactly the failure the test exists to find. Review rule from now on:
**every early `return`/`break`/`continue` in a test needs a reason the reviewer accepts.**

A second pattern (F2): when the spec and the code disagree, a subagent tends to **change the
rule** ("propose P8: the process must restart after truncation"; "recover need not detect
this") rather than report the bug. Review rule: **a proposed relaxation of a rule is a bug
report until proven otherwise.**
