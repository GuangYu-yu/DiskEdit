# plan-v11 归档

本目录是 DiskEdit 根治计划第 11 轮的**冻结快照**，便于后续回看当时的约束、裁决、
闭合矩阵与证据。工作副本仍在 `tmp/plan/` 与 `tmp/evidence/plan/`；本目录不再更新。

- 代码锚点：`99e9a4707ae0b9cbe97446753715228aa83dee70`（R9 全部单源化与闸收口后的产品树）
- 计划归档提交：见本目录所在提交
- 论证主线：同一能力事实在档案（`crates/core/src/fs/catalog.rs`）之外不得有第二份表示；
  外部程序身份收为不透明句柄，只能由 core 产生或选择；判定层与执行层只消费档案。
- 本轮收口内容：
  - 建卷、在线扩缩、swap 重建的程序身份与参数模板进入档案；
  - LVM 观测/写链、挂载/卸载、检查器退出码策略进入 core；
  - 来宾 carrier 改为消费 `online_grow(...).step()` 与档案里的尺寸探针；
  - `Program` 改为私有字段的不透明句柄，`ProgramKind` 仅供平台做名称翻译；
  - 能力单点闸覆盖全部 `src`（平台只查身份构造，bin 只读档案），先折叠空白再匹配，
    禁 `ProgramKind`/`from_kind`/别名/类型别名/通配/turbofish。
- QEMU 实测：本地按 CI 同款流程组装 bundle，`DISKEDIT_REQUIRE_CARRIER=1` 以 TCG
  运行 `tests/carrier`，两份 JSON 证据记录 `acceleration=tcg`、`no_network=true`。
- 未收口：R6 的环境级/CI root 真机执行仍为 `open`；本地 QEMU 证据只覆盖 carrier 路径，
  不等于 CI 常驻 root 能力。
- 读法：先看 `ledger.tsv` 的状态，再看 `remediation.md` 的卡片与裁决点，最后按行
  到 `evidence/` 查红/绿/变异日志。
- 注意：本目录里的脚本 `ROOT` 按仓库根计算，运行请在 `tmp/plan/` 下用工作副本；
  归档副本用于阅读与追溯，不作为可执行入口。
