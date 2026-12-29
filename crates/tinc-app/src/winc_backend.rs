//! `tinc-app` 内部精简的 `winc_backend` 模块（原 `shims/winc-backend` 合并而来，仅保留实际使用的接口）。

use std::borrow::Cow;
use std::path::{Path, PathBuf};

/// 远端主机标识。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Target(String);

impl Target {
    /// 构造远端主机标识。
    pub fn new(host: impl Into<String>) -> Self {
        Self(host.into())
    }

    /// 返回主机文本。
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// 返回主机名。
    pub fn host(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.0)
    }

    /// 返回用于界面显示的主机名。
    pub fn display_name(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.0)
    }
}

/// 路径是否属于远端主机；纯本地模式恒为 `false`。
pub fn is_remote(_path: &Path) -> bool {
    false
}

/// 文本是否指向其他网络主机；纯本地模式恒为 `false`。
pub fn names_host(_text: &str) -> bool {
    false
}

/// 拼接目录与子路径。
pub fn join(dir: &Path, child: &str) -> PathBuf {
    dir.join(child)
}
