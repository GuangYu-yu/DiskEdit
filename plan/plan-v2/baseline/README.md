# baseline

冻结当前对外面，防止"改着改着把契约改了"。

- `command-surface.json`：由 `cargo test --test contract_surface` 导出，来自 `target/command-surface.json`。
- `freeze.json`：提交、工作树、命令面哈希、测试/文档哈希、退出码。
- `exit-codes.tsv`：从 `src/app/report/exit.rs` 提取的码与来源。

重新生成：

```sh
cargo test --test contract_surface
python tmp/plan-v2/instruments/freeze.py
```

检查漂移：

```sh
python tmp/plan-v2/instruments/freeze.py --check
```

`freeze.py --check` 只证明冻结文件未被改动，不证明行为正确；行为由 G4/G7/G8 负责。
