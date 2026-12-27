//! 窗口内非阻塞确认浮层（替代 `NSAlert::runModal`，避免 `winit` 回调重入）。

use super::*;
use crate::field::TextField;
use crate::i18n::tr;

/// 窗口内非阻塞确认浮层点确认后要执行的动作。
#[derive(Debug, Clone)]
pub(crate) enum ConfirmAction {
    /// 关闭指定编号的单个终端窗格。
    ClosePane(u16),
    /// 关闭包含指定窗格编号列表的整个标签。
    ClosePanes(Vec<u16>),
    /// 关闭当前窗口。
    CloseWindow,
    /// 确认粘贴多行文本到指定窗格。
    Paste { pane: u16, text: String },
    /// 确认运行通过 `⌘+点击` 触发的可执行文件。
    OpenExecutable(PathBuf),
    /// 确认将终端 `?` 快捷指令权限模式切换为「全部允许」。
    EnableAgentAllowAll,
    /// 确认下载并安装指定版本更新。
    InstallUpdate { version: String, release_url: String },
    /// 在默认浏览器中打开指定链接（如 GitHub Release 页面）。
    OpenUrl(String),
    /// 仅关闭浮层（无主操作按钮，如使用手册）。
    DismissOnly,
}

/// 产品使用手册的顶层章节标签页。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ManualTab {
    #[default]
    Agent,
    Terminal,
    Cli,
}

impl ManualTab {
    pub(crate) const ALL: [Self; 3] = [Self::Agent, Self::Terminal, Self::Cli];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Agent => tr("Agent 协作", "Agent"),
            Self::Terminal => tr("终端特性", "Terminal"),
            Self::Cli => tr("命令行", "CLI"),
        }
    }

    pub(crate) const fn prev(self) -> Self {
        match self {
            Self::Agent => Self::Cli,
            Self::Terminal => Self::Agent,
            Self::Cli => Self::Terminal,
        }
    }

    pub(crate) const fn next(self) -> Self {
        match self {
            Self::Agent => Self::Terminal,
            Self::Terminal => Self::Cli,
            Self::Cli => Self::Agent,
        }
    }
}

/// 确认浮层内可点击的按钮。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfirmHit {
    /// 确认按钮。
    Confirm,
    /// 取消按钮。
    Cancel,
    /// 使用手册搜索框。
    Search,
    /// 使用手册章节切换项。
    ManualTab(ManualTab),
}

/// 使用手册渲染行缓存键与内容：`(wrap_w_bits, detail_size_bits, tab, query, rows)`。
type ManualRowsCache = (u32, u32, ManualTab, String, std::sync::Arc<[ManualRow]>);

/// 窗口内非阻塞确认浮层状态（替代 `NSAlert::runModal`，避免 `winit` 回调重入）。
pub(crate) struct ConfirmDialog {
    /// 标题主句。
    pub title: String,
    /// 辅助说明。
    pub detail: String,
    /// 确认按钮文案。
    pub action_label: String,
    /// 是否为危险操作（关闭运行中终端时用错误色突出）。
    pub destructive: bool,
    /// 确认后执行的动作。
    pub action: ConfirmAction,
    /// 当前悬停按钮。
    pub hover: Option<ConfirmHit>,
    /// 当前键盘焦点按钮（危险操作默认 `Cancel`，防止误按回车直接强杀）。
    pub focused: ConfirmHit,
    /// 本帧绘制的确认按钮区域。
    pub confirm_rect: Rect,
    /// 本帧绘制的取消按钮区域。
    pub cancel_rect: Rect,
    /// 说明正文区当前纵向滚动偏移（逻辑像素）。
    pub detail_scroll: f32,
    /// 说明正文区最大可滚动偏移（逻辑像素）。
    pub detail_max_scroll: f32,
    /// 整卡缩放淡入/淡出动画状态。
    pub motion: ui_state::CardMotion,
    /// 正文单行最大宽度缓存 `(detail_size_bits, max_w)`（避免滚动时逐帧重复测量全篇）。
    pub cached_detail_max_w: Option<(u32, f32)>,
    /// 正文折行缓存 `(wrap_w_bits, detail_size_bits, lines)`（`Arc` 共享，滚动时零堆分配）。
    pub cached_detail_lines: Option<(u32, u32, std::sync::Arc<[String]>)>,
    /// 是否为信息展示型对话框（使用手册、更新日志等）：
    /// - `true`：右上角图标按钮（关闭 `X` + 语义操作图标）；
    /// - `false`：提问/确认型对话框，右下角文字按钮（`取消` + 主操作）。
    pub is_info: bool,
    /// 是否展示结构化产品使用手册（与普通说明文本互斥）。
    pub manual: bool,
    /// 当前选中的使用手册章节。
    pub manual_tab: ManualTab,
    /// 本帧绘制的 3 个使用手册章节按钮区域。
    pub manual_tab_rects: [Rect; 3],
    /// 是否把更新日志里的版本号渲染为章节标题。
    pub release_notes: bool,
    /// 使用手册搜索框（仅 `manual` 时使用）。
    pub search: TextField,
    /// 本帧绘制的搜索框区域。
    pub search_rect: Rect,
    /// 手册行缓存 `(wrap_w_bits, detail_size_bits, tab, query, rows)`。
    pub cached_manual_rows: Option<ManualRowsCache>,
    /// 更新日志行缓存 `(wrap_w_bits, detail_size_bits, rows)`。
    pub cached_release_rows: Option<(u32, u32, std::sync::Arc<[ManualRow]>)>,
}

/// 结构化命令行手册中的单行类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ManualRowKind {
    /// 分组标题。
    Section,
    /// 等宽命令语法。
    Usage,
    /// 说明文字。
    Description,
    /// 更新日志正文行。
    Body,
    /// 空行。
    Blank,
}

/// 结构化命令行手册中的一行。
#[derive(Debug, Clone)]
pub(crate) struct ManualRow {
    pub(crate) kind: ManualRowKind,
    pub(crate) text: String,
}

impl ConfirmDialog {
    /// 命中测试确认浮层内的按钮。
    pub(crate) fn hit_at(&self, x: f32, y: f32) -> Option<ConfirmHit> {
        if self.confirm_rect.contains(x, y) {
            Some(ConfirmHit::Confirm)
        } else if self.cancel_rect.contains(x, y) {
            Some(ConfirmHit::Cancel)
        } else if self.manual {
            for (i, rect) in self.manual_tab_rects.iter().enumerate() {
                if rect.contains(x, y) {
                    return Some(ConfirmHit::ManualTab(ManualTab::ALL[i]));
                }
            }
            self.search_rect.contains(x, y).then_some(ConfirmHit::Search)
        } else {
            None
        }
    }

    /// 切换使用手册章节并复位滚动与行缓存，实际变化时返回 `true`。
    pub(crate) fn set_manual_tab(&mut self, tab: ManualTab) -> bool {
        if !self.manual || self.manual_tab == tab {
            return false;
        }
        self.manual_tab = tab;
        self.detail_scroll = 0.0;
        self.cached_manual_rows = None;
        true
    }

    /// 按逻辑像素增量滚动说明正文区（供滚轮与方向键/翻页键共用），偏移变化时返回 `true`。
    pub(crate) fn scroll_detail(&mut self, delta: f32) -> bool {
        if self.detail_max_scroll <= 0.5 {
            return false;
        }
        let next = (self.detail_scroll + delta).clamp(0.0, self.detail_max_scroll);
        if (next - self.detail_scroll).abs() > 0.1 {
            self.detail_scroll = next;
            true
        } else {
            false
        }
    }
}

impl TincApp {
    /// 打开窗口内非阻塞确认浮层（提问/确认型：右下角文字按钮）。
    pub(super) fn open_confirm(
        &mut self,
        title: String,
        detail: String,
        action_label: String,
        destructive: bool,
        action: ConfirmAction,
    ) {
        self.open_confirm_dialog(title, detail, action_label, destructive, action, false);
    }

    /// 打开窗口内非阻塞确认浮层底层构造。
    pub(super) fn open_confirm_dialog(
        &mut self,
        title: String,
        detail: String,
        action_label: String,
        destructive: bool,
        action: ConfirmAction,
        is_info: bool,
    ) {
        self.dismiss_tooltip();
        self.dismiss_popover(false);
        self.ime.preedit.clear();
        self.ime.preedit_cursor = None;
        self.ime.field_preedit.clear();
        if self.ime.allowed != Some(false) {
            self.ime.allowed = Some(false);
            if let Some(window) = &self.window_host.window {
                window.set_ime_allowed(false);
            }
        }
        let animations = self.animations_enabled();
        self.window_host.confirm_leaving = None;
        self.runtime_caches.render_cache.scrollbars
            .reset_target(geometry::ScrollbarTarget::Confirm, true, animations);
        self.window_host.confirm = Some(Box::new(ConfirmDialog {
            title,
            detail,
            action_label,
            destructive,
            action,
            hover: None,
            focused: if destructive {
                ConfirmHit::Cancel
            } else {
                ConfirmHit::Confirm
            },
            confirm_rect: Rect::new(0.0, 0.0, 0.0, 0.0),
            cancel_rect: Rect::new(0.0, 0.0, 0.0, 0.0),
            detail_scroll: 0.0,
            detail_max_scroll: 0.0,
            motion: ui_state::CardMotion::new(),
            cached_detail_max_w: None,
            cached_detail_lines: None,
            is_info,
            manual: false,
            manual_tab: ManualTab::Agent,
            manual_tab_rects: [Rect::new(0.0, 0.0, 0.0, 0.0); 3],
            release_notes: false,
            search: TextField::default(),
            search_rect: Rect::new(0.0, 0.0, 0.0, 0.0),
            cached_manual_rows: None,
            cached_release_rows: None,
        }));
        self.update_cursor_icon();
        self.request_redraw();
    }

    /// 打开带滚动正文的信息浮层（更新说明、使用手册等共用）：右上角图标按钮。
    pub(super) fn open_info_dialog(
        &mut self,
        title: String,
        detail: String,
        action_label: String,
        action: ConfirmAction,
    ) {
        self.open_confirm_dialog(title, detail, action_label, false, action, true);
    }

    /// 打开内置「使用手册」浮层（Agent 协作 / 终端特性 / 命令行），复用信息卡片与正文滚动。
    pub(crate) fn open_cli_manual(&mut self) {
        self.open_info_dialog(
            tr("Tinc 使用手册", "Tinc User Guide").to_owned(),
            String::new(),
            String::new(),
            ConfirmAction::DismissOnly,
        );
        if let Some(confirm) = self.window_host.confirm.as_mut() {
            confirm.manual = true;
            confirm.manual_tab = ManualTab::Agent;
            confirm.focused = ConfirmHit::Search;
        }
    }

    /// 弹出「全部允许」权限模式的安全确认浮层（用户确认后再生效）。
    pub(super) fn confirm_agent_allow_all(&mut self) {
        self.open_confirm(
            tr(
                "启用「全部允许」权限模式？",
                "Enable \"Allow All\" Permission Mode?",
            )
            .to_owned(),
            tr(
                "将跳过安全沙箱与操作确认，允许 Agent 直接修改文件并执行任意命令。仅建议在可信环境中使用。",
                "This bypasses safety sandboxes and confirmation prompts, allowing the agent to edit files and run arbitrary commands. Use only in trusted environments.",
            )
            .to_owned(),
            tr("确认启用", "Enable Anyway").to_owned(),
            true,
            ConfirmAction::EnableAgentAllowAll,
        );
    }

    /// 取消并关闭当前确认浮层。
    pub(super) fn dismiss_confirm(&mut self) {
        self.dismiss_tooltip();
        if let Some(dialog) = self.window_host.confirm.take() {
            self.window_host.confirm_leaving = dialog.motion.into_ghost(self.animations_enabled());
            self.update_cursor_icon();
            self.request_redraw();
        }
    }

    /// 确认并执行当前确认浮层挂起的动作。
    pub(super) fn accept_confirm(&mut self) {
        self.dismiss_tooltip();
        let Some(dialog) = self.window_host.confirm.take() else {
            return;
        };
        self.window_host.confirm_leaving = dialog.motion.into_ghost(self.animations_enabled());
        self.update_cursor_icon();
        self.request_redraw();
        match dialog.action {
            ConfirmAction::ClosePane(id) => self.close_pane_by_id(id),
            ConfirmAction::ClosePanes(ids) => {
                for id in ids {
                    self.close_pane_by_id(id);
                }
            }
            ConfirmAction::CloseWindow => {
                self.window_host.flags.should_close = true;
            }
            ConfirmAction::Paste { pane, text } => {
                if self.active_tab_broadcast().is_some() && self.is_pane_in_active_tab(pane) {
                    self.paste_text_to_active(&text);
                } else {
                    let modes = self.pane_by_id(pane).map(|p| p.modes);
                    if let Some(modes) = modes {
                        let mut bytes = Vec::new();
                        input::paste(&text, modes, &mut bytes);
                        if !bytes.is_empty() {
                            self.reset_blink();
                            self.send_bytes_to_pane(pane, bytes);
                            self.request_redraw_with(perf::RedrawCause::Input);
                        }
                    }
                }
            }
            ConfirmAction::OpenExecutable(path) => {
                open_paths_with_system(&[path]);
            }
            ConfirmAction::EnableAgentAllowAll => {
                if self.prefs_state.prefs.inline_agent_permission
                    != crate::agent::AgentPermissionMode::AllowAll
                {
                    self.prefs_state.prefs.inline_agent_permission =
                        crate::agent::AgentPermissionMode::AllowAll;
                    self.apply_prefs_change(false);
                }
            }
            ConfirmAction::InstallUpdate {
                version,
                release_url,
            } => self.trigger_install_update(version, release_url),
            ConfirmAction::OpenUrl(url) => {
                links::open_url(&url);
            }
            ConfirmAction::DismissOnly => {}
        }
    }

}
