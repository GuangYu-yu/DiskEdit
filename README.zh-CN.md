# DiskEdit

把磁盘与磁盘镜像统一当作可按偏移读写的字节存储，在其上编辑分区表（GPT/MBR）、操作文件系统、搬移分区。

[English](README.md) | 简体中文

[![Ask DeepWiki](https://deepwiki.com/badge.svg)](https://deepwiki.com/GuangYu-yu/DiskEdit)
[![Ask Zread](https://img.shields.io/badge/Ask_Zread-_.svg?style=flat&color=00b0aa&labelColor=000000&logo=data%3Aimage%2Fsvg%2Bxml%3Bbase64%2CPHN2ZyB3aWR0aD0iMTYiIGhlaWdodD0iMTYiIHZpZXdCb3g9IjAgMCAxNiAxNiIgZmlsbD0ibm9uZSIgeG1sbnM9Imh0dHA6Ly93d3cudzMub3JnLzIwMDAvc3ZnIj4KPHBhdGggZD0iTTQuOTYxNTYgMS42MDAxSDIuMjQxNTZDMS44ODgxIDEuNjAwMSAxLjYwMTU2IDEuODg2NjQgMS42MDE1NiAyLjI0MDFWNC45NjAxQzEuNjAxNTYgNS4zMTM1NiAxLjg4ODEgNS42MDAxIDIuMjQxNTYgNS42MDAxSDQuOTYxNTZDNS4zMTUwMiA1LjYwMDEgNS42MDE1NiA1LjMxMzU2IDUuNjAxNTYgNC45NjAxVjIuMjQwMUM1LjYwMTU2IDEuODg2NjQgNS4zMTUwMiAxLjYwMDEgNC45NjE1NiAxLjYwMDFaIiBmaWxsPSIjZmZmIi8%2BCjxwYXRoIGQ9Ik00Ljk2MTU2IDEwLjM5OTlIMi4yNDE1NkMxLjg4ODEgMTAuMzk5OSAxLjYwMTU2IDEwLjY4NjQgMS42MDE1NiAxMS4wMzk5VjEzLjc1OTlDMS42MDE1NiAxNC4xMTM0IDEuODg4MSAxNC4zOTk5IDIuMjQxNTYgMTQuMzk5OUg0Ljk2MTU2QzUuMzE1MDIgMTQuMzk5OSA1LjYwMTU2IDE0LjExMzQgNS42MDE1NiAxMy43NTk5VjExLjAzOTlDNS42MDE1NiAxMC42ODY0IDUuMzE1MDIgMTAuMzk5OSA0Ljk2MTU2IDEwLjM5OTlaIiBmaWxsPSIjZmZmIi8%2BCjxwYXRoIGQ9Ik0xMy43NTg0IDEuNjAwMUgxMS4wMzg0QzEwLjY4NSAxLjYwMDEgMTAuMzk4NCAxLjg4NjY0IDEwLjM5ODQgMi4yNDAxVjQuOTYwMUMxMC4zOTg0IDUuMzEzNTYgMTAuNjg1IDUuNjAwMSAxMS4wMzg0IDUuNjAwMUgxMy43NTg0QzE0LjExMTkgNS42MDAxIDE0LjM5ODQgNS4zMTM1NiAxNC4zOTg0IDQuOTYwMVYyLjI0MDFDMTQuMzk4NCAxLjg4NjY0IDE0LjExMTkgMS42MDAxIDEzLjc1ODQgMS42MDAxWiIgZmlsbD0iI2ZmZiIvPgo8cGF0aCBkPSJNNCAxMkwxMiA0TDQgMTJaIiBmaWxsPSIjZmZmIi8%2BCjxwYXRoIGQ9Ik00IDEyTDEyIDQiIHN0cm9rZT0iI2ZmZiIgc3Ryb2tlLXdpZHRoPSIxLjUiIHN0cm9rZS1saW5lY2FwPSJyb3VuZCIvPgo8L3N2Zz4K&logoColor=ffffff)](https://zread.ai/GuangYu-yu/DiskEdit)

- **镜像与块设备走同一条代码路径**：`.img` 与 `/dev/sdX` 的差别只在目标的打开方式。
- **GPT/MBR 由本工具自己解析与写入**，不经过 libparted 或 sfdisk。GPT 提交依次写备条目数组、备头、主条目数组、主头，每步 `sync`，任意落点断电都至少留一份自洽副本，不一致由 CRC 检出。块设备上分区处于挂载状态时内核重读必然失败，该路径改用 `sfdisk --no-reread` 写表，再由 `partx -u` 同步内核。
- **文件系统交给各自的官方工具**：mkfs、fsck、resize、label、UUID 都在 offset loop（`losetup`）上执行。
- **长作业可续跑**：搬移、扩容或 mkfs 中途中断后，重跑同一条命令即按恢复记录续跑。`records show` 与 `records list` 报告现场，`undo` 回滚已记下的写入，`release` 放弃现场。
- **输出可被脚本读**：`layout --json`、`check --json` 以及 `records list|verify` 形成的 JSON 报告可供机器读取；`records show` 使用文本。

## 运行要求

- **写盘需要 Linux**。只有 Linux 承诺写盘；其他平台在打开目标之前就拒绝写命令，只读入口放行，并在宿主具备后端时运行——逐条答案见 [docs/zh/capability-matrix.md](docs/zh/capability-matrix.md)。
- **Rust**：需要支持 edition 2024 的工具链（1.85 及以上）才能构建。
- **root**：文件系统层命令需要，因为要经 `losetup` 映射分区。分区表写入只对块设备需要 root，对镜像文件不需要。

| 操作 | 镜像文件 | 块设备 |
|---|---|---|
| `layout` / `records` | 不需要 root | 不需要 root |
| 分区表写入（`new`/`add`/`delete`/`resize`/`copy`/`set`/`undo`/`replay`/`release`/`move`） | 不需要 root | 需要 root |
| 文件系统层（`mkfs`/`resize --fs-only`/`check`/`set label\|uuid`） | 需要 root，或由 VM 载体执行 | 需要 root |

`resize` 在含文件系统步骤时需要 root；`--no-fs` 表示不把文件系统增长算作后置条件，镜像上的扩容因此无需 root。目标文件系统无法识别（`unknown`）时，不带 `--no-fs` 一律拒绝——“认不出”不等于“里面没有东西”。

需要 root 的文件系统步骤可以改由 VM 执行：宿主能力不足时，`DISKEDIT_VM_BUNDLE` 指向一个通过校验的载体 bundle，整份计划移入 guest，记录、锁与退出码仍留在宿主。放置是自动的——见 [docs/zh/interop.md](docs/zh/interop.md#经-vm-载体免-root-运行)。

外部工具只在步骤需要时从固定的系统工具目录解析：`sfdisk`、`partx`、`losetup`、`mount`，以及各文件系统自己的工具（`mke2fs`/`e2fsck`/`resize2fs`、`mkfs.xfs`/`xfs_growfs` 等）。完整清单见 [docs/zh/internals.md](docs/zh/internals.md#外部工具)。

写命令直接修改目标本身，改错后原有内容可能无法恢复。原地修改的好处是不需要第二份镜像的空间，也不会留下需要清理的额外文件；数据重要时，请在执行写命令前先备份。

## 构建

```bash
cargo build --release
```

产物为 `target/release/DiskEdit`。

## 快速上手

```bash
truncate -s 8G disk.img
DiskEdit new disk.img --table gpt --yes
DiskEdit add disk.img 4G --type-guid 0FC63DAF-8483-4772-8E79-3D69D8477DE4 --yes
sudo DiskEdit mkfs disk.img:1 ext4 --yes
DiskEdit layout disk.img --json | jq .
```

`DiskEdit help` 给出的示例：

```bash
DiskEdit layout /dev/sdb --json
DiskEdit add /dev/sdb 10G --type-guid 0FC63DAF-8483-4772-8E79-3D69D8477DE4 --dry-run
DiskEdit resize /dev/sdb:1 +2G --yes
DiskEdit resize disk.img grow --allow-move --chunk 4 --yes
DiskEdit undo /dev/sdb --yes
```

`<TARGET>` 为镜像路径或块设备；`:N` 寻址第 N 个分区（1 起），`:last` 指最后一个可操作分区。`DiskEdit help <CMD>` 查看单命令详助。

目标解析只看词法，不检查路径是否存在。Windows 盘符后的第一个冒号属于路径，因此 `C:1`、`C:last` 是驱动器相对路径，不是分区选择器；带盘符的参数只有其后的另一个冒号才可能引入选择器。要选择名为 `C` 的镜像的第 1 个分区，写 `./C:1`。空后缀，或含非 ASCII 数字、任何非数字字符的后缀，按字面路径处理（因此 `+1` 不是分区号码）。纯 ASCII 数字串（包括 `0`、前导零和超出 `u32::MAX` 的值）进入号码解析：`0` 与溢出报用法错误，前导零按其数值接受；唯一的命名选择器是 `last`。数字或 `last` 前的路径为空是用法错误；完全为空的整个 `TARGET`（没有冒号后缀）不在解析期拒绝，而在打开目标阶段以退出码 3 失败。真实存在的 `disk.img:1` 这类冒号文件不会改变上述规则。

`SIZE` 接受绝对值（`10G`）、增量（`+2G`）、百分比（`+10%`）与关键字 `grow`。单位按 1024 进制；不落在扇区边界上的尺寸会被截断，并报告截断。

### 原地重排分区

目标被原地编辑，不生成新的整盘副本。重排由若干独立命令组成，每条命令各自确认、各自留记录；中途失败时，已完成的步骤保持已应用状态，未完成的可沿记录续跑。

- **先扩容器，再动分区。** raw 镜像的容量由文件本身决定：先用 `truncate -s 20G disk.img` 把文件放大，再调整其中的分区。扩展后的 GPT 备份头仍停在旧末端；下一条写表命令会把它随计划一起搬到新末端。
- **增长。** `DiskEdit resize disk.img:1 +2G --yes`；`resize ... grow` 吃满右侧连续空闲，`--grow-to-end` 把末端钉在 `last_usable_lba`。挡路的分区只有给出 `--allow-move` 才会搬移，且先打印计划。
- **收缩。** `DiskEdit resize disk.img:1 -500M --yes` 先离线缩文件系统、再收分区条目，GPT 与 MBR 主分区都支持。
- **搬移。** `DiskEdit move disk.img:2 --start <LBA> --yes` 把分区与数据一起搬到新起点，可沿其记录续跑。MBR 没有搬移能力。
- **把 A 的空间交给 B**（仅 GPT——MBR 没有搬移能力，空洞无法转交）：先缩 A 腾出空洞，把 B 搬进去，再让 B 向右吃满它腾出的位置：

  ```bash
  DiskEdit resize disk.img:1 -2G --yes
  DiskEdit move disk.img:2 --start <紧接 A 之后的 LBA> --yes
  DiskEdit resize disk.img:2 grow --yes
  ```

- **`--delete`。** `DiskEdit delete disk.img:2 --yes` 删掉条目，其后的分区留在原位；空洞用上面的配方回收。命令没有点到的分区，数据与位置都保持原样。
- **追加空分区。** `DiskEdit add disk.img <SIZE> --type-guid GUID|0xNN --yes` 按显式 GPT GUID 或 MBR 类型字节追加条目；类型没有默认值，`resize` 从不创建条目。
- **预览。** `--dry-run` 打印区间、文件系统步骤与可能的搬移计划，不写盘，也不需要 `--yes`。
- **起点对齐与 NTFS 引导扇区。** `move`（或因搬移而改变起点的 `resize`）把 NTFS 分区换到新起始 LBA 时，会把 VBR 偏移 0x1c 处的 hidden sectors 字段改写成新 LBA；起点超出 32 位字段时会给出警告。`resize` 保持原起点；`move :1 --start align` 把分区放到下一个 1 MiB 边界。右侧有邻居挡路时按范围重叠拒绝，不会替用户搬移邻居；MBR 分区没有搬移能力。
- **没有强制开关。** 文件系统无法报告出小于请求的尺寸时，收缩会在任何写表之前被拒绝（ext 的预查用 `resize2fs -P` 取最小尺寸）。
- **GPT 条目上限 128。** 主头声明超过 128 项的表按条目数组越界拒绝，而不是按盘上计数决定读取与分配的大小；见[读取边界](docs/zh/internals.md#gpt-分区表读取边界)。

## 支持的文件系统

识别（`layout`）：ext、xfs、btrfs、f2fs、ntfs、vfat、exfat、swap、squashfs、erofs、hfsplus、apfs、lvm2_pv、luks、bitlocker、bcachefs、jfs、reiserfs、udf；都不匹配则为 `unknown`。后六种只做识别，`mkfs`/`check`/`resize` 均未接线（bcachefs 可跨多块设备，成员列表也不读取）。每条命令按族的能力答案见[能力矩阵](docs/zh/capability-matrix.md)。

- `check` 对档案表接线的类型做只读检查（`e2fsck -n`、`ntfsfix -n`、`xfs_repair -n`、`btrfs check`、`fsck.vfat -n`、`fsck.exfat -n`）。已完成并报告问题的检查返回 3；工具已退出但没有可识别的问题证据、无法形成结论也返回 3；被信号、超时或等待故障打断同样返回 3，且不给出已认证结论。f2fs 没有只读检查模式，对 f2fs 执行 `check` 会被拒为不支持（退出码 6）。
- `resize` 按尺寸表达式扩缩 GPT 或 MBR 主分区（`+2G`、`-500M`、`10G`、`grow`）；收缩先离线跑文件系统步。MBR 覆盖 1..4，扩展容器与逻辑分区不在此列。`resize --dry-run` 只打印计划，不写盘。`resize --fs-only` 只扩文件系统（离线长满分区，或经挂载点在线扩容），在线 btrfs 形式也能缩。文件系统缩不动就不动表。
- `mkfs` 拒绝 LVM PV，重建请用 `pvcreate(8)` / `wipefs(8)`。
- `ntfs` 的 UUID 只能重新生成（`ntfslabel --new-serial`），不能指定；该序号不是 Windows 卷 UUID。
- `swap` 的扩容是改完表项后用 `mkswap` 重建，UUID、PARTUUID 与分区号保持。
- `lvm2_pv` 的扩容只到 PV 层；`resize --grow-lv` 才继续扩 LV 及其文件系统。镜像目标上的缩容在改表项之前先跑 `pvresize --setphysicalvolumesize`（块设备拒绝缩容），要求新末端之后没有已分配 extent（先用 `pvmove` 挪走），且 VG 不处于活动状态。临时 loop 可能让 udev 重新激活 VG，需同时 `lvchange -ky <vg/lv>`；`pvresize` 之后若出现持有者，表项保持不变。
- OpenWrt combined 布局（同一分区内只读 squashfs/erofs 根 + 尾部 RW overlay）只扩 RW 层，且内层文件系统须为 ext 或 f2fs。

## 输出与退出码

`layout --json` 与 `check --json` 在进入报告/工具执行后向 stdout 输出一份 JSON，包括形成结果后以 3 或 6 退出的 check；目标打开等采集失败发生在报告存在之前，仍只写 stderr。`records list` 与 `records verify` 不需要 `--json`，并在形成记录报告时输出 JSON；报告构造前的拒绝只写 stderr，`records show` 只有文本。已发现条目的部分记录扫描会先输出 JSON 报告，再因遍历不完整或条目读取失败以 4 退出；根目录/打开失败以及报告构造前的请求拒绝仍只写 stderr。文档完整之前 stdout 不输出任何内容。

| 退出码 | 含义 |
|---|---|
| 0 | 成功 |
| 1 | 意外的内部错误 |
| 2 | 用法或命令语法错误 |
| 3 | 策略拒绝，或请求的前置条件不成立 |
| 4 | 操作失败，未留下持久改动 |
| 5 | 部分完成、已应用但仍有后续步骤待收尾，或内核视图过期（补救援引会打印） |
| 6 | 平台或能力不支持 |

`--sector-size N` 只对镜像文件适用；给出时它就是权威值，分区表只按该扇区尺寸解释，在该尺寸下读不通的表会被拒绝。省略时镜像默认按 512 字节扇区处理；GPT 头会按全部允许的扇区尺寸探测，因为它的签名与 CRC 能定位所在扇区，而 MBR 签名不随扇区大小变化，因此 4Kn MBR 需要显式给出 `--sector-size`。块设备的逻辑扇区大小由内核报告，对它给出该选项会被拒绝。

## 文档

- [docs/zh/reference.md](docs/zh/reference.md) — 完整命令参考：每条命令的语法、选项、详助与退出状态。由命令 schema 生成，不要手改；英文版见 [docs/en/reference.md](docs/en/reference.md)。
- [docs/zh/capability-matrix.md](docs/zh/capability-matrix.md) — 每条命令与每项能力在“平台 × 介质”上的矩阵。生成物，不要手改；英文版见 [docs/en/capability-matrix.md](docs/en/capability-matrix.md)。
- [docs/zh/internals.md](docs/zh/internals.md) — 行为边界：能力门、占用与并发、目标身份、恢复记录、续跑语义、外部工具、验证范围。
- [docs/zh/interop.md](docs/zh/interop.md) — 在工具之外处理 qcow2/vmdk/vdi、远程目标与稀疏镜像：命令、接缝，以及哪些未经实测。
- [docs/policy.md](docs/policy.md) — 兜底与拒绝政策（英文）：何时继续是安全的、何时必须拒绝，以及哪些状态属于本工具的职责。
- [docs/zh/internals.md](docs/zh/internals.md#已知限制) — 当前承诺范围之外的行为：正文陈述每条限制的事实与可观察行为；实现处与本节各留一处 `accepted-residual` 或 `report-contract` 记号，由 `tests/declarations.rs` 核对一一对应。

## License

MIT，见 [LICENSES/](LICENSES/)。