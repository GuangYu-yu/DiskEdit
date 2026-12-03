# 准备阶段状态

日期：2026-11-27
冻结提交：`ef98c15fb22ca51bd3642d762e37191cf36592c4`（工作树干净）
结论：**修改代码前的账本、冻结面、扫描器与门禁框架已建立；产品代码未改。**
当前仍不允许开始第一条代码改动，因为 438 条命中尚未裁定、34 行矩阵尚未闭合、证据账本为空。

## 1. 已就绪

| 产物 | 位置 | 状态 |
| --- | --- | --- |
| 命令面冻结 | `baseline/command-surface.json` | 已生成，32 个文件参与冻结 |
| 冻结元数据 | `baseline/freeze.json` | 提交、工作树、哈希、7 个退出码 |
| 全仓扫描 | `inventory/inventory.tsv` | 142 个文件，438 条命中 |
| 高置信清单 | `inventory/high-confidence.tsv` | 19 条 |
| 闭合矩阵 | `ledger/matrix.tsv` | 34 行（F14 + T8 + H12），全部未裁定 |
| 证据账本 | `ledger/claims.tsv` | 表头已建，0 条证据 |
| 静态自检 | `ledger/static-selfcheck.tsv` | 表头已建，0 条 |
| 未执行清单 | `ledger/unexecuted.tsv` | 4 项环境/复核缺口 |
| 约定登记 | `ledger/allowlist.tsv` | 表头已建，0 条 |
| 变异账本 | `ledger/mutations.tsv` | 表头已建，0 条 |
| 门禁记录 | `ledger/gate-last.json` | 最近一次运行结果 |
| 门禁校准 | `ledger/gate-calibration.tsv` | 平台/环境差异记录 |
| 改动协议 | `change-protocol.md` | 未走完协议不得改代码 |

仪器：

- `instruments/scan.py`：E1–E20 全仓扫描，33 条规则；
- `instruments/freeze.py`：命令面/文档/测试冻结与漂移检查；
- `instruments/matrix.py`：矩阵解析、状态校验、账本生成；
- `instruments/claims.py`：证据字段、自签、未知提交校验；
- `instruments/mutate.py`：补丁应用后必须变红的变异框架；
- `instruments/gate.py`：G0–G14 汇总，缺证据不按通过。

## 2. 普查结果

```text
files_scanned = 142
hits = 438
high = 19, medium = 139, low = 280
```

| 类 | 命中 | 类 | 命中 |
| --- | --- | --- | --- |
| E1 跨层约定 | 4 | E11 验证自欺 | 3 |
| E2 双份事实 | 74 | E12 第二写入路径 | 1 |
| E3 静默降级 | 28 | E13 未认领拒绝点 | 1 |
| E4 未检查算术/上界 | 56 | E15 生命周期/顺序 | 4 |
| E5 凭据复制 | 2 | E16 并发/锁 | 30 |
| E6 记录/帧/恢复 | 36 | E17 平台存根/能力 | 76 |
| E7 计划-执行窗口 | 39 | E19 文档/生成物 | 23 |
| E8 命令面/输出 | 11 | E20 panic/退出路径 | 5 |
| E9 错误三态折叠 | 28 | | |

## 3. 高置信命中（先裁定这 19 条）

| 命中 | 类 | 位置 | 对应矩阵行（建议） |
| --- | --- | --- | --- |
| `Recorded` 派生 `Copy` | E5 | [token.rs:10](file:///d:/Desktop/代码/diskedit/src/app/execute/token.rs#L10) | F12 / I4 |
| `ConfirmedPlan` 派生 `Clone` | E5 | [confirmed.rs:13](file:///d:/Desktop/代码/diskedit/src/app/decide/confirmed.rs#L13) | F12 / I4 |
| 扇区取不到回退 512（4 处） | E3 | [filesystem.rs:429](file:///d:/Desktop/代码/diskedit/src/app/execute/filesystem.rs#L429)、[814](file:///d:/Desktop/代码/diskedit/src/app/execute/filesystem.rs#L814)、[snapshot.rs:135](file:///d:/Desktop/代码/diskedit/src/app/observe/snapshot.rs#L135)、[session.rs:30](file:///d:/Desktop/代码/diskedit/src/platform/linux/carrier/session.rs#L30) | F14 / I5 |
| 决策层 `saturating_*`（8 处） | E4 | [edit.rs:562](file:///d:/Desktop/代码/diskedit/src/app/decide/edit.rs#L562)、[resize.rs:132](file:///d:/Desktop/代码/diskedit/src/app/decide/resize.rs#L132)、[207](file:///d:/Desktop/代码/diskedit/src/app/decide/resize.rs#L207)、[344](file:///d:/Desktop/代码/diskedit/src/app/decide/resize.rs#L344)、[570](file:///d:/Desktop/代码/diskedit/src/app/decide/resize.rs#L570)、[806](file:///d:/Desktop/代码/diskedit/src/app/decide/resize.rs#L806)、[1664](file:///d:/Desktop/代码/diskedit/src/app/decide/resize.rs#L1664)、[lvm.rs:761](file:///d:/Desktop/代码/diskedit/src/app/lvm.rs#L761) | F9 / F14 / I14 |
| `undo` 在写通道外直接 `write_at` | E12 | [undo.rs:445](file:///d:/Desktop/代码/diskedit/src/app/execute/undo.rs#L445) | F3 / F11 / I11 |
| 缩 PV 前置条件写成注释 | E1 | [lvm.rs:810](file:///d:/Desktop/代码/diskedit/src/app/lvm.rs#L810) | F4 / I13 |
| 表项名字由调用方校验 | E1 | [table/edit.rs:411](file:///d:/Desktop/代码/diskedit/crates/core/src/table/edit.rs#L411) | E1 / I16 |
| 测试丢弃 `Result`（3 处） | E11 | `tests/` | E11 / G10 |
| 其余 E1 文档说明（2 处） | E1 | [evidence.rs:90](file:///d:/Desktop/代码/diskedit/crates/core/src/evidence.rs#L90)、[cli/mod.rs:151](file:///d:/Desktop/代码/diskedit/src/app/cli/mod.rs#L151) | 待裁定：可能是合理接口约定 |

说明：高置信只表示规则明确，不表示一定是缺陷；每条都要在 `inventory.tsv` 写 `机制化 / 登记 / 缺陷 / 不适用`，`不适用` 必须附证据。

## 4. 门禁现状

| 门 | 结果 | 说明 |
| --- | --- | --- |
| G0 仪器自检 | 绿 | 5 个仪器 selftest 全过 |
| G1 宿主构建/静态 | 绿 | fmt + clippy `-D warnings` 通过（仅宿主） |
| G2 架构守卫 | 绿 | 13 个守卫测试通过 |
| G3 不变量编译失败 | 绿 | 3 个测试通过 |
| G6 命令面/拒绝点 | 绿 | 命令面导出 + 18 个拒侧通过 |
| G9 生成物 | 红 | 仅 `docs/catalogue.json` 的 CRLF/LF 差异；Linux 未复核 |
| G10 证据复核 | 红（设计） | 0 条证据 |
| G11 闭合矩阵 | 红（设计） | 34 行全部未闭合 |
| G12 约定登记 | 红（设计） | E1/E14 未裁定 |
| G13 静态自检 | 红（设计） | 账本为空 |
| G14 全仓普查 | 红（设计） | 438 条未裁定 |
| G4/G5/G7/G8 | 未执行 | 缺 root/设备/QEMU/基线二进制 |

G9 的红不能当成代码缺陷：断言失败的两侧只有行尾不同。需要 Linux CI 复核，或在冻结前统一生成物行尾。

## 5. 仍未完成

- 438 条命中逐条裁定（先 19 条高置信，再 139 条中置信）；
- 34 行矩阵从"未裁定"推进到有机制、用例、变异、门禁；
- `claims.tsv` 写入真实证据并完成独立复核；
- `mutations.tsv` 为每条闭合行补变异补丁；
- 六目标 clippy、Linux/root、QEMU、等价基线；
- `G9` 行尾校准；
- 独立复核人。

## 6. 下一步顺序

1. 裁定 19 条高置信命中，写入 `inventory.tsv` 的 `disposition/owner`；
2. 把其中成立的条目挂到 `matrix.tsv` 的 F/T/H 行；
3. 对每条先写生产入口失败用例，保存先红输出；
4. 按 `change-protocol.md` 建 `CH-xxxx`，再改代码；
5. 每条闭合必须过 `mutate.py --run` 与对应门禁；
6. 全部闭合后跑 G0–G14，由独立复核人签字。

在上述完成前，`main` 不应有产品代码改动。
