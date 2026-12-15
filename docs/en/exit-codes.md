Generated from `app/cli/declare.rs`, `app/report/exit.rs` and `diskedit_core::fs::catalog` by `docsgen`.
Regenerate with `cargo run --bin docsgen -- --write`.
CI compares the working tree with the generator output. Do not edit by hand.

# DiskEdit exit status

Seven values; the mapping lives in `app/report/exit.rs`.

| code | meaning |
|---|---|
| 0 | success: nothing written and no record created, or the record was cleaned up and the kernel view is in sync, or a full rollback completed |
| 1 | internal error or a broken invariant before any target byte was written |
| 2 | usage or parse error |
| 3 | request refused, record damaged, evidence points at a foreign or damaged object, or check found problems, was refused, was interrupted, or ended without a conclusive filesystem result |
| 4 | I/O or environment failure with no target bytes or record entry changed; includes an incomplete record directory walk, a directory-enumeration error, or a failed record-entry read during a read-only scan |
| 5 | partial completion, a record awaits recovery, or persistent state is reached while the kernel view is stale |
| 6 | capability unsupported |
