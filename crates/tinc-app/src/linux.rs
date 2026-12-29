//! Linux / 非 macOS 平台集成：无边框窗口控制、X11/XIM、Wayland 拖放与阴影、
//! XDG 桌面门户（与 `macos/` 目录对称组织；单实例唤醒统一复用 `$TINC_SOCKET`）。

/// 非 macOS 无边框窗口控制按钮、GTK `button-layout` 解析与边缘缩放。
pub(crate) mod chrome;

/// Wayland 协议辅助（`xdg-activation-v1` 与 `xdg-foreign-unstable-v2`，内化自 Winc `winc-app`）。
#[cfg(all(unix, not(target_os = "macos")))]
#[allow(dead_code, missing_docs)]
pub(crate) mod wayland;

/// XDG 桌面门户文件/目录选择器（`org.freedesktop.portal.FileChooser` 与 `ParentWindow`，内化自 Winc `winc-app`）。
#[cfg(all(unix, not(target_os = "macos")))]
#[allow(dead_code, missing_docs)]
pub(crate) mod portal;

/// X11 窗口辅助（`XQueryPointer` 落点查询 + 零拷贝挂载 `winc-app` 的直接 XIM 输入法候选框定位）。
#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) mod x11;

/// Wayland 客户端四边同步外阴影子表面（`wl_subsurface` + `wl_shm` `ARGB8888`）。
#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) mod wayland_shadow;

/// Wayland 原生文件/目录拖放接收（`wl_data_device` `text/uri-list`）。
#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) mod wayland_dnd;
