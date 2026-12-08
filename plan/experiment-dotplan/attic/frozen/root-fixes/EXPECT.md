# EXPECT：整改的红例

| id | 命令/构造 | 期望 |
| --- | --- | --- |
| S1 | `cargo test --test plan_contract the_remediation_plan_is_present` | 1 passed |
| S2 | `cargo test -p DiskEdit --lib an_aligned_grow_that_would_shrink_is_refused` | 1 passed |
| S3 | `cargo test -p DiskEdit --lib an_attribute_without_readback_is_refused_before_writing` | 1 passed |
| S4 | `cargo test --test refusal_surface` | 1 passed |

## 边界

- S1 在写入 `.plan` 之前运行过一次，因缺文件失败；S2/S3 在对应守卫落地前失败，S4 在拒绝变体拆分前失败。
- 每条只验一件事；红了先改实现，不改期望。
