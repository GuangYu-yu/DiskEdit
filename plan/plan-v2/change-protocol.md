# 修改代码前的协议

本文件是"改动准入"。没有走完这里的步骤，不允许改产品代码；否则就是补丁式修改。

## 1. 准入条件

任何代码改动必须同时具备：

1. **账本行**：`matrix.tsv` 中有对应行（F/T/H）或 `inventory.tsv` 中有对应命中，且已归类到 E1–E20。
2. **先红用例**：从生产入口喂入的用例，先跑出失败，保存命令、退出码、stdout/stderr 哈希。
3. **机制方案**：类型、唯一入口、边界重核或扫描器，不能是注释或约定。
4. **变异方案**：说明删掉机制的哪一处后，哪条用例必须红。
5. **门禁方案**：该行由哪个门（G0–G14）判定，证据写到哪里。
6. **复核人**：实现者之外的人/代理，负责在干净检出重跑与抽查。

缺一项，改动不得开始。

## 2. 改动请求模板

每次开工前在 `ledger/changes/` 下建一个文件，内容固定：

```text
id: CH-0001
matrix_row: F3
inventory_ids: X-0123, X-0124
class: E4
invariant: I11
current: 载体协议不校验 offset+bytes 上界
target: 协议/worker/write_at/通道四层各自拒绝越界
test: tests/fault_injection.rs::carrier_rejects_out_of_range_write
red_first: <命令与输出哈希>
mechanism: 四层 checked 边界
mutation: 删除 worker 层判断后该用例必须红
gate: G4, G11
evidence: ledger/claims.tsv 新增 C-00xx
verifier: <独立复核人>
```

## 3. 禁止的做法

- 没有账本行就直接改代码；
- 先改实现，再补用例；
- 一条改动同时"顺手"修多个不相关行；
- 用 `allow`、跳过、注释解释代替机制；
- 用"旧版也这样"作为保留理由；
- 在用例未红、证据未记录时声称完成；
- 把"未执行"写成"通过"；
- 在矩阵行未闭合时合并到 `main`。

## 4. 新发现的处理

改动过程中发现新问题：

1. 停止当前改动；
2. 在 `inventory.tsv` 新增命中并归类；
3. 若无法归类，按 `00-范围与冻结面` §7 扩类；
4. 回到准入条件第 1 条。

不允许"先修完这个再说"。

## 5. 本次准备阶段的完成条件

准备阶段只做不改产品代码的工作，完成条件：

- `baseline/freeze.json` 存在，命令面、测试、文档哈希已冻结；
- `inventory/inventory.tsv` 已生成，按 E1–E20 有命中与统计；
- `ledger/matrix.tsv` 已生成，F/T/H 行齐全；
- `ledger/claims.tsv`、`static-selfcheck.tsv`、`unexecuted.tsv`、`allowlist.tsv`、`mutations.tsv` 已有表头与规则；
- `gate.py` 可运行，G0 通过，其余门禁能给出红/绿而不是空转；
- 本文与 `07`、`08` 的字段一致。

只有以上成立，才允许进入第一条代码改动。
