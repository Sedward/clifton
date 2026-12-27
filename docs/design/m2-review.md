# M2 review findings

Each finding has a test that fails before the fix. "Hollow" means a test that passed without
checking what its name says.

| ID | Where | Finding | Test | Status |
|----|-------|---------|------|--------|
| H1 | codec (`record.rs`) | **Hollow test.** `prop_any_single_bit_flip_is_detected` drew the byte index from all of `usize` and skipped out-of-range cases, so almost every case was skipped; it also accepted a flip that decoded to the same record. Fixed: index modulo length, and any `Record` result fails. Mutation-checked by disabling the CRC comparison: caught at once. | `prop_any_single_bit_flip_is_detected` | fixed |
| F1 | file log (`file_log.rs`, R5) | **Lost middle segment.** A segment roll synced only the current segment's data, not the directory. Two rolls without a full sync could lose the name of a middle segment on power loss while keeping a later one: a gap in the log, so recovery failed with `Corrupt` on data that was synced. The subagent's property test **skipped seeds that returned `Corrupt`**, calling it "legitimate", which hid the bug. Fixed: a roll does a full sync (data + directory). | `prop_power_loss_keeps_a_prefix_with_everything_synced` (no longer skips; fails on seed 48 before the fix; 5 000 seeds pass after) | fixed |

Lessons so far: twice in M2, a subagent wrote a test whose escape hatch (skip out-of-range,
skip on `Corrupt`) hid exactly the failure the test exists to find. Review rule from now on:
**every early `return`/`break`/`continue` in a test needs a reason the reviewer accepts.**
