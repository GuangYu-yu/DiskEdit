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

| 形态 | 目标后缀 | 确认 | 可用选项 | 效果 |
|---|---|---|---|---|
| `DiskEdit layout <TARGET> [--sector-size N] [--json]` | 不带分区后缀 | 无 | `--json`, `--sector-size N` | 打印分区表与逐分区布局；不写任何字节 |

示例：

```text
DiskEdit layout disk.img
DiskEdit layout disk.img --sector-size 4096 --json
```

### `records list`

列出记录目录条目

```text
DiskEdit records list [TARGET] [--root ROOT]
```

| 形态 | 目标后缀 | 确认 | 可用选项 | 效果 |
|---|---|---|---|---|
| `DiskEdit records list [TARGET] [--root ROOT]` | 不带分区后缀 | 无 | `--alias NAME`, `--root ROOT` | 从 TARGET 的记录目录、`--root` 或宿主状态根列出记录条目；不写任何字节 |

说明：

- 只给 TARGET 或 `--root ROOT` 之一，不能同时给；两者都不给时扫描宿主状态根。`--alias NAME` 用于给自身没有身份的定位目标，且需要给出 TARGET。
- 记录 ID 是 32 位十六进制字符，大小写均可并规范为小写。`records list`、`records show` 与 `records verify` 都是只读查询，不创建、修改或删除任何记录与目标字节。

示例：

```text
DiskEdit records list disk.img
DiskEdit records list --root /path/to/state
```

### `records verify`

校验一条记录

```text
DiskEdit records verify <TARGET> <ID>
```

| 形态 | 目标后缀 | 确认 | 可用选项 | 效果 |
|---|---|---|---|---|
| `DiskEdit records verify <TARGET> <ID>` | 不带分区后缀 | 无 | `--alias NAME` | 按目标校验一个记录 ID；不写任何字节 |

说明：

- 记录 ID 是 32 位十六进制字符，大小写均可并规范为小写；其他形式都是用法错误。

示例：

```text
DiskEdit records verify disk.img 00000000000000000000000000000000
```

### `records show`

显示目标的恢复记录现场

```text
DiskEdit records show <TARGET>
```

| 形态 | 目标后缀 | 确认 | 可用选项 | 效果 |
|---|---|---|---|---|
| `DiskEdit records show <TARGET>` | 不带分区后缀 | 无 | `--alias NAME` | 报告记录现场是不存在、未完成、可回滚、可回放、外来还是损坏；不写任何字节 |

说明：

- 报告的判词遵循记录的恢复指引（`undo`、`replay`、`release` 或对已记录块游标、持有未完结搬移游标的记录重跑原命令）；写入前按该判词行动。`--alias NAME` 必须与地址化一个自身没有身份的目标时使用的声明名相同。

示例：

```text
DiskEdit records show disk.img
DiskEdit records show disk.img --alias nbd0
```

### `undo`

回滚记录中的写入并删除恢复记录

```text
DiskEdit undo <TARGET> --yes
```

| 形态 | 目标后缀 | 确认 | 可用选项 | 效果 |
|---|---|---|---|---|
| `DiskEdit undo <TARGET> --yes` | 不带分区后缀 | 必须（`--yes`） | `--alias NAME`, `--sector-size N`, `--yes` | 写回完整且匹配的记录已登记的原像，并删除记录 |

说明：

- 只有完整且匹配、带已登记原像的记录才会被回滚；缺失、被替换或损坏的记录会如实报告，不假装发生了回滚。外部工具已写下的内容写入不会被回滚。

示例：

```text
DiskEdit undo disk.img --yes
```

### `replay`

补完已搬移作业的表区回放

```text
DiskEdit replay <TARGET> --yes
```

| 形态 | 目标后缀 | 确认 | 可用选项 | 效果 |
|---|---|---|---|---|
| `DiskEdit replay <TARGET> --yes` | 不带分区后缀 | 必须（`--yes`） | `--alias NAME`, `--sector-size N`, `--yes` | 向前写回记录中的写后表区，并删除记录 |

说明：

- `replay` 从记录中的写后状态向前写入并删除记录，不是回滚。只回放已完成搬移所记录的表区。

示例：

```text
DiskEdit replay disk.img --yes
```

### `release`

放弃恢复记录并保留它所描述的写入

```text
DiskEdit release <TARGET> [--discard-replay] --yes
```

| 形态 | 目标后缀 | 确认 | 可用选项 | 效果 |
|---|---|---|---|---|
| `DiskEdit release <TARGET> [--discard-replay] --yes` | 不带分区后缀 | 必须（`--yes`） | `--alias NAME`, `--discard-replay`, `--sector-size N`, `--yes` | 保持当前目标字节不变，并把记录归档为同目录下的 record.<N>.abandoned |

说明：

- 成功后目标字节不变，记录归档为同目录下的 `record.<N>.abandoned`；归档后的记录不再是 `undo`、`replay` 或 `release` 的活动记录。
- `--discard-replay` 只放宽记录仍含可回放（replayable）或未知区间、或持有未完结搬移游标时的拒绝条件；放弃游标即放弃自动游标续跑，放弃后必须先检查现场再决定是否重跑，绝不能盲目从零重启自我重叠的搬移。它不删除归档，也不擦除目标。

示例：

```text
DiskEdit release disk.img --yes
```

### `resize`

改变分区大小

```text
DiskEdit resize <TARGET>[:N] <SIZE> [--align mib|none] [--allow-move] [--chunk N] [--dry-run] [--grow-lv] [--lv NAME] [--no-fs|--table-only] --yes
DiskEdit resize <TARGET>:N --end LBA [--align mib|none] [--allow-move] [--chunk N] [--dry-run] [--grow-lv] [--lv NAME] [--no-fs|--table-only] --yes
DiskEdit resize <TARGET>:N --grow-to-end [--align mib|none] [--allow-move] [--chunk N] [--dry-run] [--grow-lv] [--lv NAME] [--no-fs|--table-only] --yes
DiskEdit resize <TARGET>:N --fs-only --yes
DiskEdit resize <MOUNTPOINT> [BYTES] --fs-only --yes
```

| 形态 | 目标后缀 | 确认 | 可用选项 | 效果 |
|---|---|---|---|---|
| `DiskEdit resize <TARGET>[:N] <SIZE> [--align mib\|none] [--allow-move] [--chunk N] [--dry-run] [--grow-lv] [--lv NAME] [--no-fs\|--table-only] --yes` | 带或不带后缀 | 必须（`--yes`）；`--dry-run` 不需要确认 | `--alias NAME`, `--align mib\|none`, `--allow-move`, `--chunk MiB`, `--dry-run`, `--grow-lv`, `--lv NAME`, `--no-fs`, `--sector-size N`, `--table-only`, `--yes` | 改分区表，随后在未给 --no-fs 或 --table-only 时调整文件系统/PV；`--dry-run` 只预览 |
| `DiskEdit resize <TARGET>:N --end LBA [--align mib\|none] [--allow-move] [--chunk N] [--dry-run] [--grow-lv] [--lv NAME] [--no-fs\|--table-only] --yes` | 必须带 `:N` 或 `:last` | 必须（`--yes`）；`--dry-run` 不需要确认 | `--alias NAME`, `--align mib\|none`, `--allow-move`, `--chunk MiB`, `--dry-run`, `--end LBA`, `--grow-lv`, `--lv NAME`, `--no-fs`, `--sector-size N`, `--table-only`, `--yes` | 把分区终点设为给定 LBA（`--align` 向下取整），随后在未给 --no-fs 或 --table-only 时调整内容；`--dry-run` 只预览 |
| `DiskEdit resize <TARGET>:N --grow-to-end [--align mib\|none] [--allow-move] [--chunk N] [--dry-run] [--grow-lv] [--lv NAME] [--no-fs\|--table-only] --yes` | 必须带 `:N` 或 `:last` | 必须（`--yes`）；`--dry-run` 不需要确认 | `--alias NAME`, `--align mib\|none`, `--allow-move`, `--chunk MiB`, `--dry-run`, `--grow-lv`, `--grow-to-end`, `--lv NAME`, `--no-fs`, `--sector-size N`, `--table-only`, `--yes` | 把分区扩到最后一个可用 LBA，随后在未给 --no-fs 或 --table-only 时调整内容；`--dry-run` 只预览 |
| `DiskEdit resize <TARGET>:N --fs-only --yes` | 必须带 `:N` 或 `:last` | 必须（`--yes`） | `--alias NAME`, `--fs-only`, `--sector-size N`, `--yes` | 把文件系统长满现有分区；不改表的任何字节 |
| `DiskEdit resize <MOUNTPOINT> [BYTES] --fs-only --yes` | 不带分区后缀 | 必须（`--yes`） | `--alias NAME`, `--fs-only`, `--yes` | 经挂载点扩已挂载文件系统；不改表的任何字节 |

说明：

- `--no-fs` 与 `--table-only` 完全等价：只改分区表。两者都与 `--fs-only` 互斥。
- `--lv NAME` 自动蕴含 `--grow-lv`；不蕴含其他选项。`--allow-move` 只是显式授权搬移阻挡分区，不是默认搬移。
- `--align mib|none`：对 `move`/`copy`/`add` 的显式起点向上取整到下一个 1 MiB 边界；对 `resize` 计算出的终点向下取整。
- 相对尺寸（`+N`、`-N`、`+N%`、`-N%`）在一次正常执行中相对当前尺寸；续跑同一条中断的 argv 时沿用首次意图绑定的绝对目标，不会按已变化的尺寸再次扩张。

示例：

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

平移一个分区

```text
DiskEdit move <TARGET>:N --start <LBA|end|align> [--align mib|none] [--chunk N] --yes
```

| 形态 | 目标后缀 | 确认 | 可用选项 | 效果 |
|---|---|---|---|---|
| `DiskEdit move <TARGET>:N --start <LBA\|end\|align> [--align mib\|none] [--chunk N] --yes` | 必须带 `:N` 或 `:last` | 必须（`--yes`） | `--alias NAME`, `--align mib\|none`, `--chunk MiB`, `--sector-size N`, `--start LBA\|end\|align`, `--yes` | 搬移分区数据并改写表项与文件系统起点元数据 |

说明：

- `--start end` 把分区末端紧贴最后一个可用 LBA 以反推起点；`--start align` 把当前起点向上取整到下一个 1 MiB 边界。显式起点在 `--align` 下向上取整。

示例：

```text
DiskEdit move disk.img:2 --start 2048 --yes
```

### `copy`

复制分区到新位置并新增分区

```text
DiskEdit copy <TARGET>:N --start <LBA|end> [--align mib|none] [--chunk N] [--name S] [--keep-partuuid] --yes
```

| 形态 | 目标后缀 | 确认 | 可用选项 | 效果 |
|---|---|---|---|---|
| `DiskEdit copy <TARGET>:N --start <LBA\|end> [--align mib\|none] [--chunk N] [--name S] [--keep-partuuid] --yes` | 必须带 `:N` 或 `:last` | 必须（`--yes`） | `--alias NAME`, `--align mib\|none`, `--chunk MiB`, `--keep-partuuid`, `--name S`, `--sector-size N`, `--start LBA\|end`, `--yes` | 把分区数据复制到新位置并新增一个表项 |

说明：

- `--start` 接受 LBA 或 `end`；`align` 在解析期被拒绝，因为复制没有既有起点可对齐。`--start end` 让新表项紧贴最后一个可用 LBA；显式起点在 `--align` 下向上取整。

示例：

```text
DiskEdit copy disk.img:1 --start 2048 --yes
```

### `delete`

删除一个分区

```text
DiskEdit delete <TARGET>:N --yes
```

| 形态 | 目标后缀 | 确认 | 可用选项 | 效果 |
|---|---|---|---|---|
| `DiskEdit delete <TARGET>:N --yes` | 必须带 `:N` 或 `:last` | 必须（`--yes`） | `--alias NAME`, `--sector-size N`, `--yes` | 删除分区表项 |

示例：

```text
DiskEdit delete disk.img:2 --yes
```

### `set`

修改分区或文件系统属性

```text
DiskEdit set <TARGET>:N name S --yes
DiskEdit set <TARGET>:N label S --yes
DiskEdit set <TARGET>:N uuid [U] --yes [--random]
DiskEdit set <TARGET>:N flag F on|off --yes [--type-guid GUID|0xNN]
DiskEdit set <TARGET>:N type GUID|0xNN --yes
```

| 形态 | 目标后缀 | 确认 | 可用选项 | 效果 |
|---|---|---|---|---|
| `DiskEdit set <TARGET>:N name S --yes` | 必须带 `:N` 或 `:last` | 必须（`--yes`） | `--alias NAME`, `--sector-size N`, `--yes` | 设置分区表项名称 |
| `DiskEdit set <TARGET>:N label S --yes` | 必须带 `:N` 或 `:last` | 必须（`--yes`） | `--alias NAME`, `--sector-size N`, `--yes` | 通过该族的写入模板设置文件系统标签 |
| `DiskEdit set <TARGET>:N uuid [U] --yes [--random]` | 必须带 `:N` 或 `:last` | 必须（`--yes`） | `--alias NAME`, `--random`, `--sector-size N`, `--yes` | 设置显式 UUID 或生成新值 |
| `DiskEdit set <TARGET>:N flag F on\|off --yes [--type-guid GUID\|0xNN]` | 必须带 `:N` 或 `:last` | 必须（`--yes`） | `--alias NAME`, `--sector-size N`, `--type-guid GUID\|0xNN`, `--yes` | 设置或清除分区旗标，未给 --type-guid 时保留类型 |
| `DiskEdit set <TARGET>:N type GUID\|0xNN --yes` | 必须带 `:N` 或 `:last` | 必须（`--yes`） | `--alias NAME`, `--sector-size N`, `--yes` | 只修改分区类型 |

说明：

- `--type-guid` 用于 `set flag`（以及 `add`）；`--random` 用于 `set uuid`，不能与显式 UUID 取值同时给出。

示例：

```text
DiskEdit set disk.img:1 name data --yes
DiskEdit set disk.img:1 label root --yes
DiskEdit set disk.img:1 uuid --random --yes
DiskEdit set disk.img:1 flag hidden on --yes
DiskEdit set disk.img:1 type 0x83 --yes
```

### `check`

检查一个分区的文件系统

```text
DiskEdit check <TARGET>:N [--json]
```

| 形态 | 目标后缀 | 确认 | 可用选项 | 效果 |
|---|---|---|---|---|
| `DiskEdit check <TARGET>:N [--json]` | 必须带 `:N` 或 `:last` | 无 | `--json`, `--sector-size N` | 通过该族登记的工具运行文件系统检查；不写任何字节 |

示例：

```text
DiskEdit check disk.img:1
DiskEdit check disk.img:1 --json
```

### `mkfs`

在分区上建卷

```text
DiskEdit mkfs <TARGET>:N <FS> --yes [--label S]
```

| 形态 | 目标后缀 | 确认 | 可用选项 | 效果 |
|---|---|---|---|---|
| `DiskEdit mkfs <TARGET>:N <FS> --yes [--label S]` | 必须带 `:N` 或 `:last` | 必须（`--yes`） | `--alias NAME`, `--label S`, `--sector-size N`, `--yes` | 新建文件系统，覆盖分区内既有内容 |

示例：

```text
DiskEdit mkfs disk.img:1 ext4 --yes
```

## 底层命令

### `new`

新建分区表

```text
DiskEdit new <TARGET> [--table gpt|mbr] --yes [--overwrite-data]
```

| 形态 | 目标后缀 | 确认 | 可用选项 | 效果 |
|---|---|---|---|---|
| `DiskEdit new <TARGET> [--table gpt\|mbr] --yes [--overwrite-data]` | 不带分区后缀 | 必须（`--yes`） | `--alias NAME`, `--overwrite-data`, `--sector-size N`, `--table gpt\|mbr`, `--yes` | 新建一张分区表 |

示例：

```text
DiskEdit new disk.img --table gpt --yes
```

### `add`

新增分区；`--type-guid` 必需

```text
DiskEdit add <TARGET> SIZE --type-guid GUID|0xNN [--start LBA] [--align mib|none] [--part-number N] [--name S] [--dry-run] --yes
```

| 形态 | 目标后缀 | 确认 | 可用选项 | 效果 |
|---|---|---|---|---|
| `DiskEdit add <TARGET> SIZE --type-guid GUID\|0xNN [--start LBA] [--align mib\|none] [--part-number N] [--name S] [--dry-run] --yes` | 不带分区后缀 | 必须（`--yes`）；`--dry-run` 不需要确认 | `--alias NAME`, `--align mib\|none`, `--dry-run`, `--name S`, `--part-number N`, `--sector-size N`, `--start LBA`, `--type-guid GUID\|0xNN`, `--yes` | 在指定或首个合适位置新增一个分区表项 |

说明：

- `--start` 只接受 LBA；需要对齐时使用 `--align mib|none`。`--type-guid` 必需：省略时由决策层拒绝，包括 `--dry-run`。

示例：

```text
DiskEdit add disk.img 1M --type-guid 0FC63DAF-8483-4772-8E79-3D69D8477DE4 --dry-run
```

## 选项

| 选项 | 取值 | 说明 |
|---|---|---|
| `--alias` | `NAME` | 为不带 WWN、EUI 或可重复序列号的块设备（nbd、rbd、dm、md）命名；写命令以及 records show/list/verify 用它定位与核对记录。镜像与自带身份的设备拒绝该选项 |
| `--align` | `mib\|none` | 放置对齐：`mib` 把显式起点向上取整到下一个 1 MiB 边界，或把计算出的 resize 终点向下取整；`none` 保留给定 LBA（默认） |
| `--allow-move` | — | 显式允许搬移阻挡操作的分区；没有阻挡区间时不会搬移任何东西 |
| `--chunk` | `MiB` | 恢复粒度，单位 MiB，1..=64；新任务默认 4 |
| `--discard-replay` | — | 放宽记录仍含可回放或未知区间、或持有未完结搬移游标时的拒绝条件；放弃游标即放弃自动游标续跑，放弃后须先检查现场再决定是否重跑，不得盲目从零重启自我重叠的搬移；它不删除归档，也不擦除目标 |
| `--dry-run` | — | 打印计划并在第一次写入前停止；不需要 --yes |
| `--end` | `LBA` | 就地扩容或收缩的新结束 LBA |
| `--fs-only` | — | 只动文件系统：离线把文件系统长满分区，或经挂载点在线扩容；与 --no-fs、--table-only 互斥 |
| `--grow-lv` | — | 同时扩容 LV：由 --lv 指定的一个，否则为唯一的 LV；`--lv` 隐含该选项 |
| `--grow-to-end` | — | 把末端固定在最后一个可用 LBA（填充语义） |
| `--json` | — | 输出结构化结果替代文本：layout 输出逐分区明细，check 输出检查结论 |
| `--keep-partuuid` | — | 复用源的 PARTUUID，而不是生成新的 |
| `--label` | `S` | 文件系统标签（省略即空标签，不是默认值） |
| `--lv` | `NAME` | 要扩容的 LV；隐含 --grow-lv |
| `--name` | `S` | 该命令创建的条目名 |
| `--no-fs` | — | 仅 resize：跳过扩容分区的文件系统步骤；等价于 --table-only，与 --fs-only 互斥 |
| `--overwrite-data` | — | 接受覆盖既有分区所占据的字节 |
| `--part-number` | `N` | 条目槽位，从 1 起；必须为空 |
| `--root` | `ROOT` | records list：扫描一个记录容器目录，而不是目标的记录；与 TARGET 互斥 |
| `--random` | — | 要求目标生成新值 |
| `--sector-size` | `N` | raw 镜像的逻辑扇区大小覆盖值（2 的幂，最大 65536 字节） |
| `--start` | `LBA\|end\|align` | 新起点：一个 LBA；`end` 把分区末端紧贴最后一个可用 LBA；`align` 把当前起点移到下一个 1 MiB 边界（仅 `move`；`copy` 接受 `end`，`add` 只接受 LBA） |
| `--table` | `gpt\|mbr` | 分区表类型：gpt（默认）或 mbr |
| `--table-only` | — | --no-fs 的正向别名：只改分区表；与 --fs-only 互斥 |
| `--type-guid` | `GUID\|0xNN` | `add` 必需：GPT 类型 GUID 文本或 MBR 类型字节 0xNN；用于 `set flag` 时，显式给出会在修改旗标的同时设置类型，省略则保留当前类型 |
| `--yes` | — | 写入开始前予以确认 |
