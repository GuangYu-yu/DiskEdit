# LICENSES

diskedit 本体：MIT（见 Cargo.toml `license`）

## 依赖许可证映射

表内只列 `Cargo.toml`（根 crate 与 `crates/core`）声明的外部直接依赖，由
`tests/dependency_licenses.rs` 按包名做集合双向对账；许可证列为人工登记，闸只核对
包名是否对得上直接依赖名单，不核对许可证文本本身。本仓库不把依赖锁文件入库，表内也
不登记版本号，换任意解析结果都不影响对账。

| 依赖 | 许可证 | 备注 |
|---|---|---|
| crc | MIT OR Apache-2.0 | crates/core 直接依赖；CRC32 计算 |
| libc | MIT OR Apache-2.0 | `cfg(unix)` 平台直接依赖（dependencies 与 dev-dependencies 各声明一次） |
| serde_json | MIT OR Apache-2.0 | 根 crate 直接依赖；JSON 解析 |
| sha2 | MIT OR Apache-2.0 | 根 crate 与 crates/core 直接依赖；根 dev-dependencies 同名重复声明 |
| syn | MIT OR Apache-2.0 | 根 crate dev-dependencies（features: full, visit） |
| trybuild | MIT OR Apache-2.0 | 根 crate dev-dependencies；编译失败样例夹具 |

传递依赖不单列：`crc-catalog` 是 `crc` 的传递依赖；block-buffer、digest、
generic-array 等其余传递包同理，均不由本仓库的 Cargo.toml 直接声明。

workspace 内 path 依赖：`diskedit-core`（crates/core）由根 crate 经
`path = "crates/core"` 引入，许可证随本仓库 MIT，不进本表。

本目录文本：MIT.txt、Apache-2.0.txt（标准全文）。

外部二进制工具（resize2fs/ntfsresize/mkfs.* 等）经 PATH 调用、不由本仓库
分发，许可义务归于其分发者。
