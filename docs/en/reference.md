Generated from `app/cli/declare.rs`, `app/report/exit.rs` and `diskedit_core::fs::catalog` by `docsgen`.
Regenerate with `cargo run --bin docsgen -- --write`.
CI compares the working tree with the generator output. Do not edit by hand.

# DiskEdit command reference

Write commands on a block device without a WWN, EUI or repeatable serial
(nbd, rbd, dm, md) need `--alias NAME`; images and devices with an
identity of their own reject the flag.

## Commands

### `layout`

show the partition table and per-partition layout

```text
DiskEdit layout <TARGET> [--sector-size N] [--json]
```

| property | value | options |
|---|---|---|
| no partition suffix | none | `--json`, `--sector-size` |

### `records list`

list recovery record directory entries

```text
DiskEdit records list [TARGET] [--root ROOT]
```

| property | value | options |
|---|---|---|
| no partition suffix | none | `--alias`, `--root` |

### `records verify`

verify one recovery record

```text
DiskEdit records verify <TARGET> <ID>
```

| property | value | options |
|---|---|---|
| no partition suffix | none | `--alias` |

### `records show`

show the recovery record site of a target

```text
DiskEdit records show <TARGET>
```

| property | value | options |
|---|---|---|
| no partition suffix | none | `--alias` |

### `undo`

roll back the recorded write and remove the recovery record

```text
DiskEdit undo <TARGET> --yes
```

| property | value | options |
|---|---|---|
| no partition suffix | required (`--yes`) | `--alias`, `--sector-size`, `--yes` |

### `replay`

replay the recorded table regions of a completed move

```text
DiskEdit replay <TARGET> --yes
```

| property | value | options |
|---|---|---|
| no partition suffix | required (`--yes`) | `--alias`, `--sector-size`, `--yes` |

### `release`

give up a recovery record and keep the writes it describes

```text
DiskEdit release <TARGET> [--discard-replay] --yes
```

| property | value | options |
|---|---|---|
| no partition suffix | required (`--yes`) | `--alias`, `--discard-replay`, `--sector-size`, `--yes` |

### `resize`

resize a partition and its filesystem

```text
DiskEdit resize <TARGET>[:N] <SIZE> [--allow-move] [--chunk N] [--grow-lv] [--lv NAME] [--no-fs] --yes
DiskEdit resize <TARGET>:N --end LBA [--align A] [--no-fs] --yes
DiskEdit resize <TARGET>:N --grow-to-end [--align A] [--no-fs] --yes
DiskEdit resize <TARGET>:N --fs-only --yes
DiskEdit resize <MOUNTPOINT> [BYTES] --fs-only --yes
```

| property | value | options |
|---|---|---|
| varies by form: with or without a suffix; `:N` or `:last` required; no partition suffix | required (`--yes`); `--dry-run` forms need no confirmation | `--alias`, `--align`, `--allow-move`, `--chunk`, `--dry-run`, `--end`, `--fs-only`, `--grow-lv`, `--grow-to-end`, `--lv`, `--no-fs`, `--sector-size`, `--yes` |

### `move`

relocate a partition

```text
DiskEdit move <TARGET>:N --start <LBA|end|align> [--chunk N] --yes [--align A]
```

| property | value | options |
|---|---|---|
| `:N` or `:last` required | required (`--yes`) | `--alias`, `--align`, `--chunk`, `--sector-size`, `--start`, `--yes` |

### `copy`

copy a partition to a new location and add its entry

```text
DiskEdit copy <TARGET>:N --start <LBA|end> [--chunk N] --yes [--align A] [--name S] [--keep-partuuid]
```

| property | value | options |
|---|---|---|
| `:N` or `:last` required | required (`--yes`) | `--alias`, `--align`, `--chunk`, `--keep-partuuid`, `--name`, `--sector-size`, `--start`, `--yes` |

### `delete`

delete a partition entry

```text
DiskEdit delete <TARGET>:N --yes
```

| property | value | options |
|---|---|---|
| `:N` or `:last` required | required (`--yes`) | `--alias`, `--sector-size`, `--yes` |

### `set`

set a partition or filesystem attribute

```text
DiskEdit set <TARGET>:N name S --yes
DiskEdit set <TARGET>:N label S --yes
DiskEdit set <TARGET>:N uuid [U] --yes [--random]
DiskEdit set <TARGET>:N flag F on|off --yes [--type-guid G]
DiskEdit set <TARGET>:N type GUID|0xXX --yes
```

| property | value | options |
|---|---|---|
| `:N` or `:last` required | required (`--yes`) | `--alias`, `--random`, `--sector-size`, `--type-guid`, `--yes` |

### `check`

check the filesystem in a partition

```text
DiskEdit check <TARGET>:N [--json]
```

| property | value | options |
|---|---|---|
| `:N` or `:last` required | none | `--json`, `--sector-size` |

### `mkfs`

create a filesystem in a partition

```text
DiskEdit mkfs <TARGET>:N <FS> --yes [--label S]
```

| property | value | options |
|---|---|---|
| `:N` or `:last` required | required (`--yes`) | `--alias`, `--label`, `--sector-size`, `--yes` |

## Low-level

### `new`

create a fresh partition table

```text
DiskEdit new <TARGET> [--table gpt|mbr] --yes [--overwrite-data]
```

| property | value | options |
|---|---|---|
| no partition suffix | required (`--yes`) | `--alias`, `--overwrite-data`, `--sector-size`, `--table`, `--yes` |

### `add`

add a partition; --type-guid is required

```text
DiskEdit add <TARGET> SIZE --type-guid G [--start LBA] [--align A] [--part-number N] [--name S] [--dry-run] --yes
```

| property | value | options |
|---|---|---|
| no partition suffix | required (`--yes`); `--dry-run` needs no confirmation | `--alias`, `--align`, `--dry-run`, `--name`, `--part-number`, `--sector-size`, `--start`, `--type-guid`, `--yes` |

## options

| option | value | description |
|---|---|---|
| `--alias` | `NAME` | name a target without WWN, EUI or repeatable serial (nbd, rbd, dm, md) |
| `--align` | `A` | placement alignment: mib|none |
| `--allow-move` | — | relocate blocking partitions after printing the plan |
| `--chunk` | `MiB` | resume granularity in MiB, 1..=64; default 4 for new jobs |
| `--discard-replay` | — | confirm giving up a range `DiskEdit replay` could still replay |
| `--dry-run` | — | print the plan and stop before the first write; no --yes needed |
| `--end` | `LBA` | new end LBA for in-place resizing |
| `--fs-only` | — | resize only the filesystem: grow it into its partition, or through a mountpoint |
| `--grow-lv` | — | also grow the LV: the one named by --lv, else the only LV |
| `--grow-to-end` | — | pin the end at the last usable LBA (fill semantics) |
| `--json` | — | print structured output instead of text: per-partition detail for layout, the check conclusion for check |
| `--keep-partuuid` | — | reuse the source PARTUUID instead of generating a new one |
| `--label` | `S` | filesystem label (omitted means an empty label, not a default) |
| `--lv` | `NAME` | the LV to grow (implies --grow-lv) |
| `--name` | `S` | entry name for the partition this command creates |
| `--no-fs` | — | skip the filesystem step of the grown partition (mutually exclusive with --fs-only) |
| `--overwrite-data` | — | accept overwriting bytes an existing partition holds |
| `--part-number` | `N` | 1-based entry slot; it must be empty |
| `--root` | `ROOT` | scan a record container directory instead of listing a target's record |
| `--random` | — | ask the target to generate a new value |
| `--sector-size` | `N` | logical sector size override for raw images (power of two, at most 65536) |
| `--start` | `LBA|end|align` | new start: an LBA, `end` for tail packing, or `align` for the next 1 MiB boundary |
| `--table` | `gpt|mbr` | partition table type: gpt (default) or mbr |
| `--type-guid` | `GUID|0xNN` | required by `add`: GPT type GUID text or MBR type byte 0xNN; with `set flag`, explicitly sets the type while changing the flag, while omission preserves the current type |
| `--yes` | — | acknowledge a write before it starts |
