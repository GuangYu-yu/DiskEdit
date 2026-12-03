# inventory

`inventory.tsv` 是全仓逐条命中账本，由 `scan.py` 生成，初始全部为 `未裁定`。

字段：

- `class`：E1–E20，必须单选；
- `rule`：命中的扫描规则；
- `confidence`：high/medium/low，只表示规则可信度，不表示缺陷严重度；
- `disposition`：`未裁定` / `机制化` / `登记` / `缺陷` / `不适用`；
- `owner`、`status`：处置人与状态。

规则：

- 低置信命中也要处置，不能因为"看起来像误报"就跳过；
- `不适用` 必须附基线或规范证据；
- 未裁定为零之前，G14 红，不得进入交付；
- 新增命中必须先归类，再改代码（见 `change-protocol.md`）。

重新扫描：

```sh
python tmp/plan-v2/instruments/scan.py --summary
python tmp/plan-v2/instruments/scan.py --only E14 --strict
```
