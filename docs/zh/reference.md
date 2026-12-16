本文件是 `docs/en/reference.md` 的中文译本，不参与生成物逐字比对；命令集合由 `tests/generated_docs.rs` 核对，新增命令必须同步补这里。
重新生成英文原版：`cargo run --bin docsgen -- --write`。
CI 把工作树与生成器输出逐字比对；本文件只维护中文译文，英文事实以生成器和 `docs/en/reference.md` 为准。

# DiskEdit 命令参考

对不带 WWN、EUI 或可重复序列号的块设备（nbd、rbd、dm、md），写命令必须给出
`--alias NAME`；镜像与自带身份的设备拒绝该旗标。

## 命令

### `layout`

显示分区表与逐分区布局

```text
DiskEdit layout <TARGET> [--sector-size N] [--json]
```

| 属性 | 取值 | 选项 |
|---|---|---|
| 不带分区后缀 | 无 | `--sector-size`, `--json` |

### `records list`

列出记录目录条目

```text
DiskEdit records list [TARGET] [--root ROOT]
```

| 属性 | 取值 | 选项 |
|---|---|---|
| 无目标 | 无 | `--alias`, `--root` |

### `records verify`

校验一条记录

```text
DiskEdit records verify <TARGET> <ID>
```

| 属性 | 取值 | 选项 |
|---|---|---|
| 不带分区后缀 | 无 | `--alias` |

### `records show`

显示目标的恢复记录现场

```text
DiskEdit records show <TARGET>
```

| 属性 | 取值 | 选项 |
|---|---|---|
| 不带分区后缀 | 无 | `--alias` |

### `undo`

回滚记录中的写入并删除恢复记录

```text
DiskEdit undo <TARGET> --yes
```

| 属性 | 取值 | 选项 |
|---|---|---|
| 不带分区后缀 | 必须（`--yes`） | `--sector-size`, `--yes`, `--alias` |

### `replay`

补完已搬移作业的表区回放

```text
DiskEdit replay <TARGET> --yes
```

| 属性 | 取值 | 选项 |
|---|---|---|
| 不带分区后缀 | 必须（`--yes`） | `--sector-size`, `--yes`, `--alias` |

### `release`

放弃恢复记录并保留它所描述的写入

```text
DiskEdit release <TARGET> [--discard-replay] --yes
```

| 属性 | 取值 | 选项 |
|---|---|---|
| 不带分区后缀 | 必须（`--yes`） | `--sector-size`, `--yes`, `--alias`, `--discard-replay` |

### `resize`

改变分区大小

```text
DiskEdit resize <TARGET>[:N] <SIZE> [--allow-move] [--chunk N] [--grow-lv] [--lv NAME] [--no-fs] --yes
DiskEdit resize <TARGET>:N --end LBA [--align A] [--no-fs] --yes
DiskEdit resize <TARGET>:N --grow-to-end [--align A] [--no-fs] --yes
DiskEdit resize <TARGET>:N --fs-only --yes
DiskEdit resize <MOUNTPOINT> [BYTES] --fs-only --yes
```

| 属性 | 取值 | 选项 |
|---|---|---|
| 随形态而定：带或不带后缀；必须带 `:N` 或 `:last`；不带分区后缀 | 必须（`--yes`）；`--dry-run` 形态不需要确认 | `--sector-size`, `--yes`, `--alias`, `--allow-move`, `--chunk`, `--grow-lv`, `--lv`, `--no-fs`, `--fs-only`, `--dry-run`, `--end`, `--grow-to-end`, `--align` |

### `move`

平移一个分区

```text
DiskEdit move <TARGET>:N --start <LBA|end|align> [--chunk N] --yes [--align A]
```

| 属性 | 取值 | 选项 |
|---|---|---|
| 必须带 `:N` 或 `:last` | 必须（`--yes`） | `--sector-size`, `--yes`, `--alias`, `--start`, `--align`, `--chunk` |

### `copy`

复制分区到新位置并新增分区

```text
DiskEdit copy <TARGET>:N --start <LBA|end> [--chunk N] --yes [--align A] [--name S] [--keep-partuuid]
```

| 属性 | 取值 | 选项 |
|---|---|---|
| 必须带 `:N` 或 `:last` | 必须（`--yes`） | `--sector-size`, `--yes`, `--alias`, `--start`, `--align`, `--chunk`, `--name`, `--keep-partuuid` |

### `delete`

删除一个分区

```text
DiskEdit delete <TARGET>:N --yes
```

| 属性 | 取值 | 选项 |
|---|---|---|
| 必须带 `:N` 或 `:last` | 必须（`--yes`） | `--sector-size`, `--yes`, `--alias` |

### `set`

修改分区或文件系统属性

```text
DiskEdit set <TARGET>:N name S --yes
DiskEdit set <TARGET>:N label S --yes
DiskEdit set <TARGET>:N uuid [U] --yes [--random]
DiskEdit set <TARGET>:N flag F on|off --yes [--type-guid G]
DiskEdit set <TARGET>:N type GUID|0xXX --yes
```

| 属性 | 取值 | 选项 |
|---|---|---|
| 必须带 `:N` 或 `:last` | 必须（`--yes`） | `--alias`, `--random`, `--sector-size`, `--type-guid`, `--yes` |

### `check`

检查一个分区的文件系统

```text
DiskEdit check <TARGET>:N [--json]
```

| 属性 | 取值 | 选项 |
|---|---|---|
| 必须带 `:N` 或 `:last` | 无 | `--json`, `--sector-size` |

### `mkfs`

在分区上建卷

```text
DiskEdit mkfs <TARGET>:N <FS> --yes [--label S]
```

| 属性 | 取值 | 选项 |
|---|---|---|
| 必须带 `:N` 或 `:last` | 必须（`--yes`） | `--sector-size`, `--yes`, `--alias`, `--label` |

## 底层命令

### `new`

新建分区表

```text
DiskEdit new <TARGET> [--table gpt|mbr] --yes [--overwrite-data]
```

| 属性 | 取值 | 选项 |
|---|---|---|
| 不带分区后缀 | 必须（`--yes`） | `--sector-size`, `--yes`, `--alias`, `--table`, `--overwrite-data` |

### `add`

新增分区；`--type-guid` 必需

```text
DiskEdit add <TARGET> SIZE --type-guid G [--start LBA] [--align A] [--part-number N] [--name S] [--dry-run] --yes
```

| 属性 | 取值 | 选项 |
|---|---|---|
| 不带分区后缀 | 必须（`--yes`）；`--dry-run` 不需要确认 | `--sector-size`, `--yes`, `--alias`, `--start`, `--align`, `--part-number`, `--name`, `--type-guid`, `--dry-run` |

## 选项

| 选项 | 取值 | 说明 |
|---|---|---|
| `--align` | `A` | 放置对齐：mib|none |
| `--alias` | `NAME` | 为不带 WWN、EUI 或可重复序列号的目标（nbd、rbd、dm、md）命名 |
| `--allow-move` | — | 打印计划后搬移挡路的分区 |
| `--chunk` | `MiB` | 恢复粒度，单位 MiB，1..=64；新任务默认 4 |
| `--discard-replay` | — | 确认放弃 `DiskEdit replay` 仍可回放的区间 |
| `--dry-run` | — | 打印计划并在第一次写入前停止；不需要 --yes |
| `--end` | `LBA` | 就地扩容或收缩的新结束 LBA |
| `--fs-only` | — | 只动文件系统：离线把文件系统长满分区，或经挂载点在线扩容 |
| `--grow-lv` | — | 同时扩容 LV：由 --lv 指定的一个，否则为唯一的 LV |
| `--grow-to-end` | — | 把末端固定在最后一个可用 LBA（填充语义） |
| `--json` | — | 输出结构化结果替代文本：layout 输出逐分区明细，check 输出检查结论 |
| `--keep-partuuid` | — | 复用源的 PARTUUID，而不是生成新的 |
| `--label` | `S` | 文件系统标签（省略即空标签，不是默认值） |
| `--lv` | `NAME` | 要扩容的 LV（隐含 --grow-lv） |
| `--name` | `S` | 该命令创建的条目名 |
| `--no-fs` | — | 跳过扩容分区的文件系统步骤（与 `--fs-only` 互斥） |
| `--overwrite-data` | — | 接受覆盖既有分区所占据的字节 |
| `--part-number` | `N` | 条目槽位，从 1 起；必须为空 |
| `--random` | — | 要求目标生成新值 |
| `--root` | `ROOT` | 扫描一个记录容器目录，而不是列目标自己的记录 |
| `--sector-size` | `N` | raw 镜像的逻辑扇区大小覆盖值（2 的幂，最大 65536 字节） |
| `--start` | `LBA|end|align` | 新起点：一个 LBA，`end` 表示尾部贴合，或 `align` 表示下一个 1 MiB 边界 |
| `--table` | `gpt|mbr` | 分区表类型：gpt（默认）或 mbr |
| `--type-guid` | `GUID|0xNN` | `add` 必需：GPT 类型 GUID 文本或 MBR 类型字节 0xNN；用于 `set flag` 时，显式给出会在修改旗标的同时设置类型，省略则保留当前类型 |
| `--yes` | — | 写入开始前予以确认 |
