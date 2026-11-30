//! macOS 后端子树：预留端口。当前每个端口都显式返回"不支持"，
//! 接入能力时只在本子树内逐个实现，不改上层。

/// macOS 宿主端口。
///
/// 端口实现由父模块的 `unsupported_platform!` 生成；该宏在 `mod macos` 之前定义，
/// 子模块里按词法作用域直接可见。
pub struct MacOsPlatform;

unsupported_platform!(MacOsPlatform, "macOS");
