# plan-v12 归档

本目录是 DiskEdit 根治计划第 12 轮的**冻结快照**，便于后续回看当时的约束、裁决、
闭合矩阵与证据。工作副本仍在 `tmp/plan/` 与 `tmp/evidence/plan/`；本目录不再更新。

- 代码锚点：`701b84e1862a19bf23e51a730668ce2b34cbb65b`（R10 提交后的产品树）
- 计划归档提交：见本目录所在提交
- 本轮收口内容：
  - `ledger.tsv` 全部 closed 行改锚到当前产品树；R6 环境级卡按 `D-ENV-QEMU`
    记为 `deferred(residual)`。
  - 本地 QEMU 以 TCG 跑通 `tests/real_kernel.rs` 的 24 个场景（来宾内 root，
    `evidence/final/root-qemu-final5.log`，24/24），并让来宾在测试结束后自行关机，
    脚本 `evidence/final/run-root-in-qemu.sh` 可复现地返回真实退出码。
  - 变异战役重跑：85/85 killed、0 survived、0 error，214 次 oracle 运行，
    mapped 覆盖 205/205（`evidence/mutation-final6.log`、
    `evidence/mutation-campaign-summary.json`）。
  - `candidate_digest` 改为逐文件按内容哈希：摘要只由 `src`、`crates`、`tests`、
    `docs`、`Cargo.*`、`build.rs` 的字节决定，提交本身不再改变摘要；
    `/workspace` 与候选树内容一致即相等。
- 门禁（本轮全部为 0）：`cargo test --workspace --all-targets --all-features`
  56 个目标 888 passed / 0 failed；`clippy -D warnings`；`fmt --check`；
  `check_test_contract.py`（mapped 205 / obsolete 152 / residual 49 / gap 0）；
  `check_process.sh`；`check_docs_claims.sh`；`check_ledger.py`（20 行）。
- QEMU carrier：按 CI 同款流程组装 bundle，`DISKEDIT_REQUIRE_CARRIER=1` 以 TCG
  运行 `tests/carrier`，9/9 通过（`evidence/final/qemu-carrier-final5.log`）。
- 未收口：CI 无常驻 root/QEMU 能力，环境级真机执行仍按 `D-ENV-QEMU` 记为 residual。
- 读法：先看 `ledger.tsv` 的状态，再看 `remediation.md` 的卡片与裁决点，最后按行
  到 `evidence/` 查红/绿/变异日志。
- 注意：本目录里的脚本 `ROOT` 按仓库根计算，运行请在 `tmp/plan/` 下用工作副本；
  归档副本用于阅读与追溯，不作为可执行入口。
