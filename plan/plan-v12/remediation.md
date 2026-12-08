# DiskEdit 根治计划

> 本文只写约束、裁决、形状、顺序与验收；**状态不在本文**，只在 `ledger.tsv`，
> 由 `check_ledger.py` 机查。本文与 `ledger.tsv` 冲突时以 `ledger.tsv` 为准，
> 但 `ledger.tsv` 的行必须能追溯到本文的卡片或裁决点。

## 0. 锚定（只读对账结论，附时点）

锚点时点：`f0c80cb39a38028a96ae57143138b140c6be736c`（2026-12-07 执行会话）。

- 当前 `tests/` 文件数 72；历史提交 `56bf4f7` 为 115；`git merge-base 56bf4f7 HEAD`
  为空，两者不同谱系。逐文件差分台账在 `/tmp/stage0_ledger.tsv`（115 行，分类：
  wsl 49 / other 29 / architecture 17 / cli 13 / vm 4 / recovery 3）。
- 抽查确认：`tests/recovery_crash.rs`、`tests/vm_crash.rs`、`tests/wsl/shrink_readback.sh`
  为行为/环境级测试；其函数名在当前树中零命中，不是重命名或搬迁。
- 现有 oracle 覆盖：`tests/online.rs` 覆盖在线 grow 回读成功/失败/短尺寸、btrfs
  grow、离线 ext shrink 的**判定与计划**、在线 btrfs shrink 顺序；`tests/real_kernel.rs`
  的 s02/s21/s22 只断言尺寸方向，需 root。**缺**：离线 ext/ntfs 收缩的**执行回读**、
  “实际落点 < 请求值”的接受、“回读不可得”的端到端、FS 收缩后的崩溃/续跑。
- 能力事实的重复表示（可导致两层结论分叉）：
  1. `crates/core/src/fs/catalog.rs:181,245` 声明 Ext 扩/缩程序为
     `[E2fsck, Resize2fs, Dumpe2fs]`；`src/app/execute/filesystem/resize.rs:27-30,115-121`
     实际只跑 `E2fsck + Resize2fs`，`Dumpe2fs` 在 `verify.rs` 单独回读。
  2. `catalog.rs:277` 判 F2fs grow 为 `Support::Tools`；`verify.rs:62-72` 把 F2fs 判为
     “无回读”；`resize.rs:88` 以 `matches!(kind, FsKind::Ext | FsKind::Ntfs)` 白名单
     决定是否回读。同一事实三处表达，新增/删除探针必然漏改一处。
  3. `resize.rs:275` 以 `kind == FsKind::Xfs` 决定探针读挂载点，而该事实属于族能力。
- 独立复核：一个未被告知本结论的干净子代理，用同一证据独立得到“整条测试线被替换、
  能力事实多处表示、现有 oracle 不足以支撑合并”的相同方向；其分歧点（F2fs 无回读
  是有意契约还是漂移）已收敛为裁决点 J5。
- 文档↔代码的第二处漂移（新发现）：`docs/en/internals.md` 与 `docs/zh/internals.md`
  的 “Resume boundary / 续跑边界” 声称收缩步骤记录“未收缩 / 已验证 / 未验证”三态、
  回读不可得时打印待办并以 5 退出，且 xfs 无回读；当前树中未找到该三态机制与对应
  输出，且 `XfsGrowfs -n` 明确有回读。`generated_docs.rs` 只校验生成物与段落数，
  `declarations.rs` 只校验 residual 编号，这段散文没有进入机查。登记为 `R7`。

## 1. 宪法（硬约束，逐条绑仪器）

1. **禁止重写与整树替换。** 任何提交不得删除并重建同一目录树；`git diff --stat`
   出现“删除旧文件 + 新增同名文件”即回炉。仪器：提交前人工核对 `git diff --name-status`。
2. **禁止孤儿重挂。** 新提交不得改变根提交/祖先链；`git merge-base HEAD <上一锚点>`
   必须非空。仪器：提交前 `git merge-base --is-ancestor <上一锚点> HEAD`。
3. **不做补丁链。** 同一形态在第二处出现时，先立类级闸并扫现库，再清残例；禁止逐实例修复。
   仪器：每张卡必须先提交“红”的闸/用例，再提交实现。
4. **不做行为变化搭车。** 结构卡只做行为等价变换；外部行为变化必须出现在裁决点表并
   签字后才写代码。仪器：结构卡的验收必须包含“改前改后同一测试集全绿”。
5. **先红后绿 + 变异自证。** 每张卡至少一条红日志、一条绿日志、一次“造回旧形状→红”
   的变异日志；缺一不算闭合。仪器：`tmp/evidence/plan/<card>-{red,green,mutation}.log`。
6. **状态唯一承载。** 卡片状态只写 `tmp/plan/ledger.tsv`；文档、提交信息不得另写状态。
   仪器：`python3 tmp/plan/check_ledger.py`。
7. **账本字段机查。** 已闭合行里的文件路径、测试名、锚点时点必须机器可查；引不出的
   一律降为 `open` 并把字段写成 `TBD:`。仪器：`check_ledger.py` 对 `closed` 行逐个核。
8. **环境相关必须目标环境。** 需要 root/QEMU 的验证只有在 CI root job 跑出的绿才算数；
   本地非 root 的绿只能记为“编译档通过”，不得写成“闭合”。仪器：证据文件里的
   `executor` 字段与 `tests/support/evidence.rs` 的 `gate` 分类。
9. **注释只写现在。** 禁词：原实现、改为、兼容、迁移、不再、原先、旧写法、修复了、
   历史、版本号指代。仪器：`tests/residue.rs` 与人工冷读。
10. **不新增依赖、不改 CI yml、不跟踪 `Cargo.lock`、不建 `.gitignore`。** 仪器：提交前
    `git diff --name-status` 与 `git ls-files Cargo.lock`（须为空）。

## 2. 裁决点表

只有会改变外部行为（参数、输出、错误语义、退出码、副作用、可逆性）的点才必须签字。
本轮行为等价卡不在此表；`J1` 是唯一触碰外部行为的点，**未签，不执行**。

| ID | 变化内容 | 为什么可能值得 | 撤回条件 | 签字 |
| --- | --- | --- | --- | --- |
| J1 | 恢复旧版收缩回读的用户可见语义：成功行给出 `fs shrunk to <实际> bytes (requested <请求>)`；回读不可得时报“待人工处理的未完成交易”而非失败退出 | 旧测试曾断言它；对用户更可诊断 | 若无法从冻结基线给出这两种输出的实际样例，或与 `docs/policy.md` “读不到必须拒绝/停止”冲突，则撤回为现状（失败/部分完成） | 待签 |
| J2 | 把“该族有没有尺寸回读、读哪个对象、用什么解析”从 `verify.rs`/`resize.rs` 移入 `core::fs::catalog::Profile` | 消灭“白名单与探针表分叉”这一类缺陷；类型层强制穷尽 | 若 `core` 无法在不反向依赖 app 的前提下承载解析策略（当前 `LabelReadback` 已先例），则撤回 | 待签（行为等价，按预先授权执行） |
| J3 | 是否逐文件恢复 `56bf4f7` 的 115 个测试文件 | 名称上最接近“恢复 oracle” | 若某缺失文件承载现库无对端的不可替代断言，则改为逐项恢复该断言；否则不逐文件恢复 | 待签（按“按行为契约重写、不照搬旧文件”执行） |
| J4 | Stage 1 环境级用例是否要求 CI 必跑（`DISKEDIT_REQUIRE_ROOT=1`） | 环境差异是静态审查射程外的事实 | 若 CI 无常驻 root/QEMU 能力，则降级为 local-only 并在 `docs/en/internals.md` 登记 residual | 待签 |
| J5 | F2fs 扩容“无尺寸回读、以工具退出码为结果”定级为**有意契约**还是缺陷 | 独立复核对此不确定；它决定 `Profile` 是否需要 `ExitCode` 变体 | 若拿到 `resize.f2fs` 只读尺寸查询的官方用法与样例输出，则改为 `Probe` | 待签（暂按有意契约，`Profile::ExitCode` 携带原因） |
| J6 | 旧恢复/续跑 CLI 文案是否逐字冻结：`resuming at entry N chunk M`、`unfinished operation still owns this target`、`mount cleanup`、`run manually: umount …`、`resize already committed` | 旧脚本按这些串断言；现库有同语义状态机但文案不同（`transaction.rs` 的 resumed/pending、`undo.rs` 的 release 提示、`relocate.rs` 的 Resume） | 若用户不要求逐字兼容、且现库状态机与退出码已覆盖同一语义，则撤回“恢复旧文案”，只补缺失的状态断言；若要求兼容，则作为外部行为变化单独立卡并附旧输出基线 | 待签（暂按“不逐字兼容、只补状态断言”） |
| J7 | 旧 `recover` 子命令名与三处退出码/准入差异是否恢复：`recover`→现库 `undo`/`release`；pending 记录冲突旧为 5 现为 3；committed 记录旧阻塞新命令、现忽略 | 差异由 R3 对账发现（`tmp/plan/R3-mapping.tsv`）；现库退出码表、`RecordConflict` 与「committed 记录只剩清理」各自自洽 | 若用户要求逐字命令面或旧退出码，则按旧基线单独立卡；否则保持现库语义，R3 只保留状态/写入效果断言，不恢复旧命令名与旧码 | 待签（暂按“保持现库语义”） |

## 3. 闭合矩阵

见 `tmp/plan/ledger.tsv`。列：`机制 / 红用例 / 变异验证 / 闸 / 证据 / 状态`。
本表只定义口径：

- `closed`：五列齐，且 `check_ledger.py` 能机查到红/绿/变异三份证据与测试名。
- `open`：可判定、已挂裁决卡（若有外部行为变化），尚未实现。红用例字段可为
  `TBD:<描述>`，校验器只要求非空。
- `deferred(residual)`：不可判定或超出静态/安全半径；必须同时在该行给出
  `docs/en/internals.md` 的 `accepted-residual` 编号。
- `stale`：锚定时点与证据对象不是同一棵树；验收时不得存在。
- `ledger`：只登记、尚未排期。

## 4. 改动设计（形状册，只写落地后的形状）

### 4.1 `core::fs::catalog` 增尺寸回读维度

```rust
pub enum ProbeTarget { Device, MountPoint }
pub enum SizeParse { ExtGeometry, NtfsVolume, BtrfsSuperblock, XfsDataGeometry }

pub enum SizeReadback {
    Probe {
        program: Program,
        flags: &'static [&'static str],
        parse: SizeParse,
        target: ProbeTarget,
    },
    /// 本实现没有尺寸回读出口；写类工具的退出码即结果，原因随变体携带。
    ExitCode(&'static str),
}

impl SizeReadback {
    pub const fn probe(self) -> Option<(Program, &'static [&'static str], SizeParse, ProbeTarget)>;
    pub const fn is_probe(self) -> bool;
    pub const fn reason(self) -> Option<&'static str>;
}

pub struct Profile {
    // ...既有字段...
    pub size_readback: SizeReadback,
}
```

各行取值与现状一一对应：Ext `Dumpe2fs -h` + `ExtGeometry` + Device；Ntfs
`Ntfsresize --info --force` + `NtfsVolume` + Device；Btrfs `btrfs inspect-internal
dump-super -f` + `BtrfsSuperblock` + Device；Xfs `xfs_growfs -n` + `XfsDataGeometry` +
MountPoint；其余 `ExitCode(<原因>)`。F2fs 的原因引用 `D-F2FS-SIZE` 残留编号（见 4.4）。

### 4.2 `execute::filesystem::verify`

- `verify_size` 不再按 `FsKind` 分支取探针，改为读
  `catalog::profile(ContentKind::Filesystem(kind)).size_readback`。
- `SizeReadback::Probe` → 以 `target` 选设备或挂载点，运行 `program`，按 `parse`
  调用既有的 `verify_ext_size` / `verify_ntfs_size` / `verify_btrfs_size` /
  `verify_xfs_size`。`ExitCode` → 维持现状：`ExecError::Unsupported`，绝不返回成功。
- 生产代码里不再出现 `FsKind::`（测试模块除外）。

### 4.3 `execute::filesystem::resize`

- 删除 `matches!(kind, FsKind::Ext | FsKind::Ntfs)` 白名单：是否回读由
  `profile.size_readback.is_probe()` 决定。
- `run_while_mounted` 删除 `kind == FsKind::Xfs`：探针对象由
  `size_readback` 的 `ProbeTarget` 决定。
- 各族写类程序序列的合并（消除 `grow_plan` 与 `catalog::Support::Tools` 的第二份
  表示）见 `R4`；本卡只做尺寸回读，避免卡面过大。

### 4.4 声明

- **不新增 residual 编号。** F2fs 无尺寸回读已由既有 `D-DECIDABLE` 覆盖
  （`docs/{en,zh}/internals.md` 的 Accepted residuals 与 `tests/declarations.rs`
  的登记）。本卡只把该事实的承载点移到 `catalog::Profile::size_readback`，并在
  `F2FS_SIZE_READ` 的原因串里指向 `D-DECIDABLE`。
- 若 J5 最终改判为“缺陷”并拿到 `resize.f2fs` 只读查询证据，则把该行改为 `Probe`
  并重开 `D-DECIDABLE` 中对应的半句。

### 4.5 `catalog::Support::Tools` 携带步骤模板（R4）

```rust
pub enum Arg {
    Literal(&'static str),
    Device,
    MountPoint,
    Bytes,
    Sectors,    // 目标字节数 / 512，带 `s`
    Kilobytes,  // 目标字节数 / 1024，带 `k`
}

pub enum ArgSpec {
    Caller,                      // 非 resize 能力：参数由调用点在运行时构造
    Template(&'static [Arg]),
}

pub struct Step { pub program: Program, pub args: ArgSpec }

pub enum Support { Tools(&'static [Step]), NotApplicable, Unsupported(&'static str) }
```

`Profile` 的 grow/shrink 行给出各族写类序列；`xfs`/`btrfs` 的模板含 `MountPoint`，
执行层据此决定走临时挂载而非按族名判断。执行层不再出现任何 resize 工具身份：
`resize.rs` 只允许 `Program::Mount`/`Program::Umount` 这两个框架步骤。
`Profile::required_programs(verb)` 由步骤程序与 `size_readback` 探针合成，预检的
“必需程序”不再单独维护。参数来源为 `Caller` 的步骤（swap/LVM 等专用执行器）不经过
`resize` 路径，`step_args` 遇到即拒绝而不是静默空参数。

## 5. 执行手册

顺序：先检查后结构，单根推进；每卡停止判据是“红/绿/变异三份证据落盘 + 校验器该行可闭合”。

- **卡 R1（Stage 1，行为 oracle）**：在 `tests/online.rs` 增加离线 Ext 收缩的执行回读：
  `a_offline_ext_shrink_rereads_the_landing`（回读 < 请求值 → `Committed`，表已缩）、
  `a_offline_ext_shrink_that_stayed_large_keeps_the_table`（回读 > 请求值 →
  `NeedsRecovery`，`live_calls` 为空）、`an_unreadable_offline_shrink_landing_is_partial`
  （探针退出非零 → `NeedsRecovery`，表不缩）。**停止判据**：若基线为绿，必须做
  “去掉 `verify_size` 调用”的变异——变异后三条新用例红，才证明它们补上了现有
  测试未覆盖的 oracle；变异后仍绿才算重复覆盖，降为 `ledger` 并记录对端。
  所需平台是现有 `LivePlatform`，不依赖 root；表写是否发生由测试平台的
  `target_writes()` 观测，不靠推断。
- **卡 R2（Stage 2，单源）**：按 4.1–4.3 落地；先在
  `tests/capability_single_source.rs` 增闸：`verify.rs` 生产代码不得出现 `FsKind::`，
  `resize.rs` 不得出现 `FsKind::Ext | FsKind::Ntfs` 与 `kind == FsKind::Xfs` 的探针选择。
  先跑闸成红，再改实现；最后全量测试与裁决点等价性核对。
- **卡 R3（Stage 1，崩溃/续跑）**：旧脚本的**逐字文案**不是缺口证据——现库
  `transaction.rs`（resumed/pending）、`undo.rs`（release 提示）、`relocate.rs`
  （Resume::Continue/Mismatch）已有同语义状态机。先把每个旧断言拆成“状态/退出码/
  写盘效果/文案”四部分，逐项找现库对端：状态与写盘效果有对端即记 `ledger`；
  只有文案不同则挂 `J6`，不按缺口补。真正缺的（若存在）应能用故障注入在本地
  复现，不依赖 root；root/QEMU 专属部分留给 R6 的 CI 证据。
  初步对端：部分写/中断→`fault_injection.rs` 的 `a_write_failure_after_the_first_block_reports_partial`、
  `the_table_preimage_is_recorded_before_the_table_write`；续跑→`relocate_session`/`transaction`
  的 resumed 用例与 `a_resumed_move_with_a_mismatched_prefix_is_refused_without_writing`；
  release→`undo/tests.rs` 的 `an_unfinished_irreversible_record_is_not_reported_as_rollback`。
  **结论**：26 条旧断言的对账见 `tmp/plan/R3-mapping.tsv`。状态与写盘效果有对端者记
  `ledger`；仅文案/命令名/退出码不同者挂 `J6`/`J7`（默认保持现库）；两处旧的重叠
  判定已被"记录表区写后字节"取代，属更严的等价物；真正缺的是"中断后重跑收敛"的
  端到端 oracle，拆出 `R3a`。
- **卡 R3a（Stage 1，崩溃→续跑 oracle）**：在 `tests/fault_injection.rs` 增
  `an_interrupted_self_overlapping_move_resumes_to_the_uninterrupted_bytes`：两次数据块
  已写、表写失败后，把目标字节与记录搬到无故障宿主重跑同一计划，断言成功、记录清理、
  全目标字节等于未中断运行。**停止判据**：变异为"把续跑游标强制成 0"后必须红；
  夹具的搬移区间落在摘要取样窗口（首尾各 1 MiB）之外，否则数据步会改掉计划表摘要。
- **卡 R4（Stage 2，程序序列单源）**：把 `grow_plan`/`shrink` 的写类序列并入
  `Profile` 的步骤模板（`Step { program, args: ArgSpec }`），删第二份表示。
- **卡 R5（Stage 3，过程入宪）**：把宪法 1/2/9 落成可执行检查（提交钩子或 CI 步骤
  的**等价物**，不改现有 CI yml 时用本地脚本 + 评审清单），并登记到
  `docs/policy.md` 的维护段。
- **卡 R6（Stage 1，环境级）**：按旧 `tests/wsl` 的高风险组（`record_tree_partial_write`、
  `interrupt_resume`、`mount_cleanup_pending`、`resize_end_fault_paths`、`pv_shrink`、
  `lvm_gate`、`blockdev_4kn`）逐项确认现库对端；无对端者在 CI root job 恢复。
  **对账结论**：七项均能找到可判定的现库对端（`tmp/plan/R6-mapping.tsv`）。六项已有
  现成用例；唯一缺口 `lvm_gate` 的“一块 PV 多个顶层 LV 且未给 `--lv` 必须拒绝”补为
  `src/app/lvm/mod.rs::a_pv_with_multiple_lvs_requires_an_explicit_selection`
  （FakePlatform 喂 pvs/lvs 报表，断言拒绝且未运行 `pvresize`）。
  **不主张**：本地 QEMU 来宾以 TCG 跑通 `tests/real_kernel.rs` 的 24 个场景
  （`tmp/evidence/plan/final/root-qemu-final5.log`，24/24，来宾内 root），但这不是
  CI 常驻 root/QEMU 能力，故本行按 `D-ENV-QEMU` 记 `deferred(residual)`；上述对端
  只证明状态机/解析层的可判定断言。
- **卡 R7（声明对账）**：先裁决 `internals.md` “续跑边界”与现状的漂移：要么把该段
  改成当前事实（收缩回读不可得按失败/部分完成、xfs 有回读），要么把缺失的三态与
  待办语义按 `J1` 签字后实现。未裁决前该段视为不可信声明，不计入验收依据。
  F2fs 无回读已由既有 `D-DECIDABLE` 覆盖，不新增编号。

- **卡 R8（Stage 2，类级残例，审计后补）**：把"能力事实只在档案"扩到应用层全域。
  `tests/capability_single_source.rs::app_does_not_hardcode_family_capability` 已先扫现库，
  红日志 `tmp/evidence/plan/R8-gate-red.log` 即残例清单：
  - **R8a 最小尺寸探针**：`ShrinkFloor::Probed` 携带 `programs` 与 `MinSizeParse`；
    `src/app/observe/resize.rs::offline_min_bytes` 按档案分发，删 `FsKind` 匹配。
  - **R8b 内容属性**：标签/UUID 的写、读命令与 UUID 输出解析策略移入 `core::fs`
    （`attrs` 或新模块）；`src/app/execute/filesystem/property.rs` 只做委托，删
    `attr_invocation`/`uuid_read_invocation`/UUID 解析里的族名分支。
  - **R8c 表修复与占用前提**：档案增 `MoveRepair { None, NtfsHiddenSectors }`，
    `edit.rs:129`、`table.rs:208` 改读档案；档案增
    `ShrinkOccupancy { None, IdleOnly }`，`execute/filesystem/resize.rs:119` 改读档案。
  - **R8d LVM 观测程序**：`observe/resize.rs:353` 的
    `Pvs/Pvresize/Lvs/Lvextend/Losetup` 集合移入档案或 core 的 LVM 观测描述。
  - **R8e 闸收口**：`[Program::` 检查只放行 `Mount`/`Umount` 框架程序；allowlist 为空；
    `check_ledger.py` 要求 `closed` 行证据被 git 跟踪，锚定 diff 排除 `tmp`；
    R3a 的红线由 `cursor=0` 变异承担（等价修复前形态），在 R3a 卡写明。
  **停止判据**：闸绿；每个子卡造回旧形状（重新引入一条 `FsKind::` 或程序表）必须红；
  全量测试与 fmt/clippy 全绿；R8 各行 `closed`。

每卡只允许一个纵切；不得按文件并行；不得在同一提交里混入另一张卡。

## 6. 验收与不主张

### 验收（全部机查）

1. `cargo +1.100.1 fmt --all --check` 退出 0。
2. `cargo +1.100.1 clippy --workspace --all-targets --all-features -- -D warnings` 退出 0。
3. `cargo +1.100.1 test --workspace --all-targets --all-features` 全绿；新增用例
   在改前/改后各有一份日志。
4. `python3 tmp/plan/check_ledger.py` 退出 0，且不存在 `stale` 行。
5. 每张 `closed` 行：`机制/红用例/变异/闸/证据` 五列非空，红/绿/变异三份证据文件存在，
   红用例与闸指向的 `path::symbol` 在树内可查，`anchor_head` 与证据对象同一棵树。
6. 宪法 1/2 的提交面检查：`git diff --name-status` 无“删同名再建同名”，
   `git merge-base --is-ancestor <上一锚点> HEAD` 为真。
7. 环境级卡：证据的 `executor` 为 CI root/QEMU 才可 `closed`；否则最多 `open`。

### 不主张

- 不承诺把 115 个缺失文件逐份恢复；只恢复被判定为“不可替代的行为契约”的部分。
- 不承诺覆盖所有运行时事实（掉电时机、并发交错、外部工具真实行为、不同内核）；
  这些停在 `deferred(residual)`，只能靠 CI 仪器缩小窗口。
- 不承诺性能、完备性或与旧版本逐字输出兼容；`J1` 未签即不做。
- 不承诺 `tmp/plan` 之外的文档同步；本计划的完成状态由 `ledger.tsv` +
  `check_ledger.py` + 提交历史回答，不由本文叙述回答。
- 不主张文本闸是对抗性沙箱：外部程序身份已收为不透明句柄（`Program` 私有字段，
  只能由 core 构造），能力选择只此一处；`tests/capability_single_source.rs`
  是防普通回潮的文本不变量（折叠空白、禁 `ProgramKind`/`from_kind`/别名/
  类型别名/通配/turbofish）。刻意混淆若出现新形态，按"发现一条、验证一条、
  登记一条"扩充闸，不把它记作类型封闭已完成。
- 不主张来宾的 `dumpe2fs -h` 文本解析与 core 的 `SizeParse::ExtGeometry`
  共用同一份解析器；这是输出格式的解释，不是能力身份事实，暂不在本轮合并范围。

### 返工判据

出现下列任一形态即闸失职、计划回炉：

- 同一能力事实在第二处出现，且既没有类型层合并（如不透明身份句柄与档案单源）
  也没有闸；只有闸没有类型合并，同样回炉；
- 新增用例在改动前就是绿的（说明没有证明问题存在）；
- 闸没有变异验证，或变异后仍绿；
- 账本行引用的测试名/路径在树内查不到；
- 结构卡夹带外部行为变化而未进裁决点表。

## 7. 六件套互查

- 验收口径 ↔ 状态枚举：`closed` 要求五列 + 三份证据 + 机查测试名，与第 6 节一致。
- residual 制度 ↔ 状态枚举：`deferred(residual)` 必须带 `accepted-residual` 编号，
  与 `tests/declarations.rs` 的核对一致。
- 裁决表 ↔ 验收：`J1` 未签，验收中“不承诺逐字兼容”与之相容；`J2` 行为等价，
  验收第 3 条的全绿等价性核对覆盖它。
- 形状册 ↔ 执行手册：R2 只做 4.1–4.3，R4 才做 4.3 末尾的程序序列合并，不重叠。
