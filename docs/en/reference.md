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

| form | target suffix | confirmation | allowed options | effect |
|---|---|---|---|---|
| `DiskEdit layout <TARGET> [--sector-size N] [--json]` | no partition suffix | none | `--json`, `--sector-size N` | print the partition table and per-partition layout; no bytes written |

Examples:

```text
DiskEdit layout disk.img
DiskEdit layout disk.img --sector-size 4096 --json
```

### `records list`

list recovery record directory entries

```text
DiskEdit records list [TARGET] [--root ROOT]
```

| form | target suffix | confirmation | allowed options | effect |
|---|---|---|---|---|
| `DiskEdit records list [TARGET] [--root ROOT]` | no partition suffix | none | `--alias NAME`, `--root ROOT` | list record entries from TARGET's record directory, --root or the host state root; no bytes written |

Notes:

- Give either TARGET or `--root ROOT`, never both; with neither, the host state root is scanned. `--alias NAME` locates a target that has no identity of its own and requires TARGET.
- Record IDs are 32 hexadecimal characters, accepted in either case and normalised to lower case. `records list`, `records show` and `records verify` are read-only and create, change or delete no record and no target bytes.

Examples:

```text
DiskEdit records list disk.img
DiskEdit records list --root /path/to/state
```

### `records verify`

verify one recovery record

```text
DiskEdit records verify <TARGET> <ID>
```

| form | target suffix | confirmation | allowed options | effect |
|---|---|---|---|---|
| `DiskEdit records verify <TARGET> <ID>` | no partition suffix | none | `--alias NAME` | verify one record ID against the target; no bytes written |

Notes:

- The record ID is 32 hexadecimal characters, accepted in either case and normalised to lower case; any other form is a usage error.

Examples:

```text
DiskEdit records verify disk.img 00000000000000000000000000000000
```

### `records show`

show the recovery record site of a target

```text
DiskEdit records show <TARGET>
```

| form | target suffix | confirmation | allowed options | effect |
|---|---|---|---|---|
| `DiskEdit records show <TARGET>` | no partition suffix | none | `--alias NAME` | report whether the record site is absent, unfinished, rollbackable, replayable, foreign or damaged; no bytes written |

Notes:

- The report's verdict follows the record's recovery guidance (`undo`, `replay`, `release` or rerunning the original command for an unfinished move cursor with a recorded chunk cursor); follow that verdict before writing. `--alias NAME` must be the same declared name used to address a target without an identity of its own.

Examples:

```text
DiskEdit records show disk.img
DiskEdit records show disk.img --alias nbd0
```

### `undo`

roll back the recorded write and remove the recovery record

```text
DiskEdit undo <TARGET> --yes
```

| form | target suffix | confirmation | allowed options | effect |
|---|---|---|---|---|
| `DiskEdit undo <TARGET> --yes` | no partition suffix | required (`--yes`) | `--alias NAME`, `--sector-size N`, `--yes` | write back the recorded pre-images of a complete matching record and remove the record |

Notes:

- Only a complete, matching record with registered pre-images is rolled back; a missing, replaced or damaged record is reported without pretending a rollback happened. Content writes made by external tools are not rolled back.

Examples:

```text
DiskEdit undo disk.img --yes
```

### `replay`

replay the recorded table regions of a completed move

```text
DiskEdit replay <TARGET> --yes
```

| form | target suffix | confirmation | allowed options | effect |
|---|---|---|---|---|
| `DiskEdit replay <TARGET> --yes` | no partition suffix | required (`--yes`) | `--alias NAME`, `--sector-size N`, `--yes` | write the recorded post-write table regions forward and remove the record |

Notes:

- `replay` writes forward from the recorded post-write state and removes the record; it is not a rollback. Only table regions recorded by the completed move are replayed.

Examples:

```text
DiskEdit replay disk.img --yes
```

### `release`

give up a recovery record and keep the writes it describes

```text
DiskEdit release <TARGET> [--discard-replay] --yes
```

| form | target suffix | confirmation | allowed options | effect |
|---|---|---|---|---|
| `DiskEdit release <TARGET> [--discard-replay] --yes` | no partition suffix | required (`--yes`) | `--alias NAME`, `--discard-replay`, `--sector-size N`, `--yes` | keep the current target bytes and archive the record in the same directory as record.<N>.abandoned |

Notes:

- On success the target bytes are unchanged and the record is archived in the same directory as `record.<N>.abandoned`; an archived record is no longer an active record for `undo`, `replay` or `release`.
- `--discard-replay` waives only the refusal raised while the record still has a replayable or unknown range or holds an unfinished move cursor; waiving a cursor abandons automatic cursor resume, so after waiving inspect the target before any rerun and never restart a self-overlapping move blindly from zero. It does not delete the archive or erase the target.

Examples:

```text
DiskEdit release disk.img --yes
```

### `resize`

resize a partition and its filesystem

```text
DiskEdit resize <TARGET>[:N] <SIZE> [--align mib|none] [--allow-move] [--chunk N] [--dry-run] [--grow-lv] [--lv NAME] [--no-fs|--table-only] --yes
DiskEdit resize <TARGET>:N --end LBA [--align mib|none] [--allow-move] [--chunk N] [--dry-run] [--grow-lv] [--lv NAME] [--no-fs|--table-only] --yes
DiskEdit resize <TARGET>:N --grow-to-end [--align mib|none] [--allow-move] [--chunk N] [--dry-run] [--grow-lv] [--lv NAME] [--no-fs|--table-only] --yes
DiskEdit resize <TARGET>:N --fs-only --yes
DiskEdit resize <MOUNTPOINT> [BYTES] --fs-only --yes
```

| form | target suffix | confirmation | allowed options | effect |
|---|---|---|---|---|
| `DiskEdit resize <TARGET>[:N] <SIZE> [--align mib\|none] [--allow-move] [--chunk N] [--dry-run] [--grow-lv] [--lv NAME] [--no-fs\|--table-only] --yes` | with or without a suffix | required (`--yes`); `--dry-run` needs no confirmation | `--alias NAME`, `--align mib\|none`, `--allow-move`, `--chunk MiB`, `--dry-run`, `--grow-lv`, `--lv NAME`, `--no-fs`, `--sector-size N`, `--table-only`, `--yes` | resize the partition table and then the filesystem/PV unless --no-fs or --table-only; --dry-run previews |
| `DiskEdit resize <TARGET>:N --end LBA [--align mib\|none] [--allow-move] [--chunk N] [--dry-run] [--grow-lv] [--lv NAME] [--no-fs\|--table-only] --yes` | `:N` or `:last` required | required (`--yes`); `--dry-run` needs no confirmation | `--alias NAME`, `--align mib\|none`, `--allow-move`, `--chunk MiB`, `--dry-run`, `--end LBA`, `--grow-lv`, `--lv NAME`, `--no-fs`, `--sector-size N`, `--table-only`, `--yes` | set the partition end LBA (rounded down by --align) and resize content unless --no-fs or --table-only; --dry-run previews |
| `DiskEdit resize <TARGET>:N --grow-to-end [--align mib\|none] [--allow-move] [--chunk N] [--dry-run] [--grow-lv] [--lv NAME] [--no-fs\|--table-only] --yes` | `:N` or `:last` required | required (`--yes`); `--dry-run` needs no confirmation | `--alias NAME`, `--align mib\|none`, `--allow-move`, `--chunk MiB`, `--dry-run`, `--grow-lv`, `--grow-to-end`, `--lv NAME`, `--no-fs`, `--sector-size N`, `--table-only`, `--yes` | extend the partition to the last usable LBA and resize content unless --no-fs or --table-only; --dry-run previews |
| `DiskEdit resize <TARGET>:N --fs-only --yes` | `:N` or `:last` required | required (`--yes`) | `--alias NAME`, `--fs-only`, `--sector-size N`, `--yes` | grow the filesystem into its existing partition; no table bytes written |
| `DiskEdit resize <MOUNTPOINT> [BYTES] --fs-only --yes` | no partition suffix | required (`--yes`) | `--alias NAME`, `--fs-only`, `--yes` | grow the mounted filesystem through its mountpoint; no table bytes written |

Notes:

- `--no-fs` and `--table-only` are equivalent: change only the partition table. Both are mutually exclusive with `--fs-only`.
- `--lv NAME` implies `--grow-lv`; no other option is implied. `--allow-move` is an explicit authorisation to relocate blocking partitions, not a default move.
- `--align mib|none`: an explicit start for `move`/`copy`/`add` rounds up to the next 1 MiB boundary; a computed end for `resize` rounds down to one.
- Relative sizes (`+N`, `-N`, `+N%`, `-N%`) are relative to the current size on a normal run; resuming the same interrupted argv keeps the absolute target bound to the first intent instead of growing the already changed size again.

Examples:

```text
DiskEdit resize disk.img:2 +256M --table-only --dry-run
DiskEdit resize disk.img:3 grow --allow-move --yes
DiskEdit resize disk.img:2 --end 1048576 --align mib --dry-run
DiskEdit resize disk.img:2 --grow-to-end --dry-run
DiskEdit resize disk.img:2 --grow-to-end --grow-lv --lv vg/data --yes
DiskEdit resize disk.img:2 --fs-only --yes
DiskEdit resize /mnt/data 20G --fs-only --yes
```

### `move`

relocate a partition

```text
DiskEdit move <TARGET>:N --start <LBA|end|align> [--align mib|none] [--chunk N] --yes
```

| form | target suffix | confirmation | allowed options | effect |
|---|---|---|---|---|
| `DiskEdit move <TARGET>:N --start <LBA\|end\|align> [--align mib\|none] [--chunk N] --yes` | `:N` or `:last` required | required (`--yes`) | `--alias NAME`, `--align mib\|none`, `--chunk MiB`, `--sector-size N`, `--start LBA\|end\|align`, `--yes` | relocate partition data and rewrite the entry and filesystem start metadata |

Notes:

- `--start end` packs the partition so its end sits at the last usable LBA; `--start align` rounds the current start up to the next 1 MiB boundary. An explicit start rounds up under `--align`.

Examples:

```text
DiskEdit move disk.img:2 --start 2048 --yes
```

### `copy`

copy a partition to a new location and add its entry

```text
DiskEdit copy <TARGET>:N --start <LBA|end> [--align mib|none] [--chunk N] [--name S] [--keep-partuuid] --yes
```

| form | target suffix | confirmation | allowed options | effect |
|---|---|---|---|---|
| `DiskEdit copy <TARGET>:N --start <LBA\|end> [--align mib\|none] [--chunk N] [--name S] [--keep-partuuid] --yes` | `:N` or `:last` required | required (`--yes`) | `--alias NAME`, `--align mib\|none`, `--chunk MiB`, `--keep-partuuid`, `--name S`, `--sector-size N`, `--start LBA\|end`, `--yes` | copy partition data to a new location and add a new entry |

Notes:

- `--start` takes an LBA or `end`; `align` is rejected at parse time because a copy has no existing start to align. `--start end` packs the new entry against the last usable LBA, and an explicit start rounds up under `--align`.

Examples:

```text
DiskEdit copy disk.img:1 --start 2048 --yes
```

### `delete`

delete a partition entry

```text
DiskEdit delete <TARGET>:N --yes
```

| form | target suffix | confirmation | allowed options | effect |
|---|---|---|---|---|
| `DiskEdit delete <TARGET>:N --yes` | `:N` or `:last` required | required (`--yes`) | `--alias NAME`, `--sector-size N`, `--yes` | remove the partition entry |

Examples:

```text
DiskEdit delete disk.img:2 --yes
```

### `set`

set a partition or filesystem attribute

```text
DiskEdit set <TARGET>:N name S --yes
DiskEdit set <TARGET>:N label S --yes
DiskEdit set <TARGET>:N uuid [U] --yes [--random]
DiskEdit set <TARGET>:N flag F on|off --yes [--type-guid GUID|0xNN]
DiskEdit set <TARGET>:N type GUID|0xNN --yes
```

| form | target suffix | confirmation | allowed options | effect |
|---|---|---|---|---|
| `DiskEdit set <TARGET>:N name S --yes` | `:N` or `:last` required | required (`--yes`) | `--alias NAME`, `--sector-size N`, `--yes` | set the partition entry name |
| `DiskEdit set <TARGET>:N label S --yes` | `:N` or `:last` required | required (`--yes`) | `--alias NAME`, `--sector-size N`, `--yes` | set the filesystem label through the family's write template |
| `DiskEdit set <TARGET>:N uuid [U] --yes [--random]` | `:N` or `:last` required | required (`--yes`) | `--alias NAME`, `--random`, `--sector-size N`, `--yes` | set an explicit UUID or generate a new one |
| `DiskEdit set <TARGET>:N flag F on\|off --yes [--type-guid GUID\|0xNN]` | `:N` or `:last` required | required (`--yes`) | `--alias NAME`, `--sector-size N`, `--type-guid GUID\|0xNN`, `--yes` | set or clear a partition flag, preserving the type unless --type-guid is given |
| `DiskEdit set <TARGET>:N type GUID\|0xNN --yes` | `:N` or `:last` required | required (`--yes`) | `--alias NAME`, `--sector-size N`, `--yes` | change only the partition type |

Notes:

- `--type-guid` applies to `set flag` (and to `add`); `--random` applies to `set uuid` and cannot be combined with an explicit UUID value.

Examples:

```text
DiskEdit set disk.img:1 name data --yes
DiskEdit set disk.img:1 label root --yes
DiskEdit set disk.img:1 uuid --random --yes
DiskEdit set disk.img:1 flag hidden on --yes
DiskEdit set disk.img:1 type 0x83 --yes
```

### `check`

check the filesystem in a partition

```text
DiskEdit check <TARGET>:N [--json]
```

| form | target suffix | confirmation | allowed options | effect |
|---|---|---|---|---|
| `DiskEdit check <TARGET>:N [--json]` | `:N` or `:last` required | none | `--json`, `--sector-size N` | run the filesystem checker through the family's registered tool; no bytes written |

Examples:

```text
DiskEdit check disk.img:1
DiskEdit check disk.img:1 --json
```

### `mkfs`

create a filesystem in a partition

```text
DiskEdit mkfs <TARGET>:N <FS> --yes [--label S]
```

| form | target suffix | confirmation | allowed options | effect |
|---|---|---|---|---|
| `DiskEdit mkfs <TARGET>:N <FS> --yes [--label S]` | `:N` or `:last` required | required (`--yes`) | `--alias NAME`, `--label S`, `--sector-size N`, `--yes` | create a new filesystem, overwriting any existing content in the partition |

Examples:

```text
DiskEdit mkfs disk.img:1 ext4 --yes
```

## Low-level

### `new`

create a fresh partition table

```text
DiskEdit new <TARGET> [--table gpt|mbr] --yes [--overwrite-data]
```

| form | target suffix | confirmation | allowed options | effect |
|---|---|---|---|---|
| `DiskEdit new <TARGET> [--table gpt\|mbr] --yes [--overwrite-data]` | no partition suffix | required (`--yes`) | `--alias NAME`, `--overwrite-data`, `--sector-size N`, `--table gpt\|mbr`, `--yes` | create a fresh partition table |

Examples:

```text
DiskEdit new disk.img --table gpt --yes
```

### `add`

add a partition; --type-guid is required

```text
DiskEdit add <TARGET> SIZE --type-guid GUID|0xNN [--start LBA] [--align mib|none] [--part-number N] [--name S] [--dry-run] --yes
```

| form | target suffix | confirmation | allowed options | effect |
|---|---|---|---|---|
| `DiskEdit add <TARGET> SIZE --type-guid GUID\|0xNN [--start LBA] [--align mib\|none] [--part-number N] [--name S] [--dry-run] --yes` | no partition suffix | required (`--yes`); `--dry-run` needs no confirmation | `--alias NAME`, `--align mib\|none`, `--dry-run`, `--name S`, `--part-number N`, `--sector-size N`, `--start LBA`, `--type-guid GUID\|0xNN`, `--yes` | add one partition entry at the requested or first fitting location |

Notes:

- `--start` takes an LBA only; use `--align mib|none` to align the landing spot. `--type-guid` is required: omitting it is refused by the decision layer, including in `--dry-run`.

Examples:

```text
DiskEdit add disk.img 1M --type-guid 0FC63DAF-8483-4772-8E79-3D69D8477DE4 --dry-run
```

## options

| option | value | description |
|---|---|---|
| `--alias` | `NAME` | name a block device without WWN, EUI or repeatable serial (nbd, rbd, dm, md); accepted by write commands and by records show/list/verify for locating and verifying that target's record. Images and devices with an identity of their own reject it |
| `--align` | `mib\|none` | placement alignment: `mib` rounds an explicit start up to the next 1 MiB boundary or a computed resize end down to one; `none` keeps the given LBA (default) |
| `--allow-move` | — | explicitly allow relocating blocking partitions; it does not relocate anything unless a blocking range exists |
| `--chunk` | `MiB` | resume granularity in MiB, 1..=64; default 4 for new jobs |
| `--discard-replay` | — | waive the refusal raised when the record still has a replayable or unknown range or holds an unfinished move cursor; waiving a cursor abandons automatic cursor resume, so after waiving inspect the target before any rerun and never restart a self-overlapping move blindly from zero; it does not delete the archive or erase the target |
| `--dry-run` | — | print the plan and stop before the first write; no --yes needed |
| `--end` | `LBA` | new end LBA for in-place resizing |
| `--fs-only` | — | resize only the filesystem: grow it into its partition, or through a mountpoint; mutually exclusive with --no-fs and --table-only |
| `--grow-lv` | — | also grow the LV: the one named by --lv, else the only LV; implied by --lv |
| `--grow-to-end` | — | pin the end at the last usable LBA (fill semantics) |
| `--json` | — | print structured output instead of text: per-partition detail for layout, the check conclusion for check |
| `--keep-partuuid` | — | reuse the source PARTUUID instead of generating a new one |
| `--label` | `S` | filesystem label (omitted means an empty label, not a default) |
| `--lv` | `NAME` | the LV to grow; implies --grow-lv |
| `--name` | `S` | entry name for the partition this command creates |
| `--no-fs` | — | resize only: skip the filesystem step of the grown partition; equivalent to --table-only and mutually exclusive with --fs-only |
| `--overwrite-data` | — | accept overwriting bytes an existing partition holds |
| `--part-number` | `N` | 1-based entry slot; it must be empty |
| `--root` | `ROOT` | records list: scan a record container directory instead of a target's record; mutually exclusive with TARGET |
| `--random` | — | ask the target to generate a new value |
| `--sector-size` | `N` | logical sector size override for raw images (power of two, at most 65536) |
| `--start` | `LBA\|end\|align` | new start: an LBA; `end` packs the partition end at the last usable LBA; `align` moves the current start to the next 1 MiB boundary (`move` only; `copy` accepts `end`, `add` takes an LBA only) |
| `--table` | `gpt\|mbr` | partition table type: gpt (default) or mbr |
| `--table-only` | — | positive alias of --no-fs: change only the partition table; mutually exclusive with --fs-only |
| `--type-guid` | `GUID\|0xNN` | required by `add`: GPT type GUID text or MBR type byte 0xNN; with `set flag`, explicitly sets the type while changing the flag, while omission preserves the current type |
| `--yes` | — | acknowledge a write before it starts |
