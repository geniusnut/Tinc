//! `acp-tty` 终端输出状态机、流式 Markdown 渲染、权限审批与提示词执行队列。

#![allow(unsafe_code)]

use std::collections::VecDeque;
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use winc_json::Json;

use super::acp::{
    AcpBridge, SessionModes, format_mode_label, format_model_label, resolve_mode_label_for_id,
};
use super::format::{format_tool_input_block, summarize_tool_input_plain};
use super::i18n::{tr, tr_fmt};
use super::osc::{
    display_width, format_osc7_cwd, format_osc7501, hairline_rule, preview_text, sanitize_inline,
    sanitize_multiline, sanitize_title, terminal_cols, truncate_display_width,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum StreamMode {
    #[default]
    None,
    Thought,
    Message,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum BusyDockShown {
    #[default]
    None,
    /// 绘制在全新空行起始处（挂起时只需上移 1 行清屏）。
    FreshLine,
    /// 绘制在未换行输出行下方（挂起时清掉 Dock 后还需回到原输出行 `col` 列）。
    MidLine { col: usize },
}

/// 将运行中输入草稿压平为单行并围绕光标按可视列宽 `budget` 滑动裁切，
/// 确保持久底部 Dock 的输入行严格不折行（恒占 4 行）。
fn fit_dock_input(text: &str, cursor_char_idx: usize, budget: usize) -> (String, usize) {
    let budget = budget.max(1);
    let chars: Vec<(char, usize)> = text
        .chars()
        .map(|c| {
            let ch = if matches!(c, '\n' | '\r' | '\t') {
                ' '
            } else {
                c
            };
            (ch, crate::tty::char_display_width(ch).max(1))
        })
        .collect();
    let cursor = cursor_char_idx.min(chars.len());
    let total_w: usize = chars.iter().map(|&(_, w)| w).sum();
    if total_w <= budget {
        let s: String = chars.iter().map(|&(c, _)| c).collect();
        let col: usize = chars[..cursor].iter().map(|&(_, w)| w).sum();
        return (s, col);
    }

    // 若光标不在末尾，先为光标下字符预留显示宽度，再尽量向左保留上下文并向右补齐剩余列宽。
    let right_min = if cursor < chars.len() {
        chars[cursor].1.min(budget)
    } else {
        0
    };
    let left_budget = budget - right_min;
    let mut start = cursor;
    let mut used = 0usize;
    while start > 0 {
        let w = chars[start - 1].1;
        if used + w > left_budget {
            break;
        }
        start -= 1;
        used += w;
    }
    let mut end = cursor;
    while end < chars.len() {
        let w = chars[end].1;
        if used + w > budget {
            break;
        }
        used += w;
        end += 1;
    }
    let s: String = chars[start..end].iter().map(|&(c, _)| c).collect();
    let col: usize = chars[start..cursor].iter().map(|&(_, w)| w).sum();
    (s, col)
}

/// 按可见显示列宽更新当前不完整输出行的光标列：跳过 CSI/OSC ANSI 转义序列，遇到 `\n`/`\r` 归零。
fn advance_display_col(col: &mut usize, text: &str) {
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    let mut prev = '\0';
                    for c in chars.by_ref() {
                        if c == '\x07' || (prev == '\x1b' && c == '\\') {
                            break;
                        }
                        prev = c;
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => break,
            }
            continue;
        }
        if matches!(ch, '\n' | '\r') {
            *col = 0;
        } else if !ch.is_control() {
            *col = col.saturating_add(crate::tty::char_display_width(ch));
        }
    }
}

const BUSY_DOCK_COALESCE: Duration = Duration::from_millis(25);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BusyDockAction {
    None,
    WakeForDeferred,
    ResumeNow,
}

#[derive(Default)]
struct OutputState {
    stream_mode: StreamMode,
    need_newline: bool,
    tool_started_at: Option<Instant>,
    /// 当前是否打开着整轮对话的 `OSC 133` 可折叠区块（`emit_prompt` 发出 `133;A/B`，提交后 `133;C`，整轮结束统一 `133;D`）。
    osc133_turn_open: bool,
    /// 当前是否应显示运行中持久底部 Dock（仅 `is_tty && interactive && busy && !perm_pending` 为真）。
    busy_dock_active: bool,
    /// 当前终端最底部是否正显示着 4 行持久 Dock 及其锚定方式。
    busy_dock_shown: BusyDockShown,
    /// 上次绘制运行中持久底部 Dock 的时刻（用于高频流式 chunk 合并重绘）。
    busy_dock_last_drawn: Option<Instant>,
    /// 被合并延后的运行中底部 Dock 计划补绘时刻（`None` 表示当前无待补绘任务）。
    busy_dock_resume_at: Option<Instant>,
    /// 运行中（`busy`）用户正在编辑的追问草稿文本。
    busy_draft_text: String,
    /// 运行中追问草稿的光标字符下标。
    busy_draft_cursor: usize,
    /// 当前未换行流式输出行的累计显示列宽。
    stream_col: usize,
    md: crate::md_render::StreamAnsiRenderer,
}

impl OutputState {
    fn suspend_busy_dock(&mut self, stdout: &mut impl Write) {
        match self.busy_dock_shown {
            BusyDockShown::None => {}
            BusyDockShown::FreshLine => {
                let _ = stdout.write_all(b"\x1b[1A\r\x1b[J");
            }
            BusyDockShown::MidLine { col } => {
                let _ = stdout.write_all(b"\x1b[1A\r\x1b[J\x1b[1A\r");
                if col > 0 {
                    let _ = write!(stdout, "\x1b[{col}C");
                }
            }
        }
        self.busy_dock_shown = BusyDockShown::None;
    }

    fn deactivate_busy_dock(&mut self) {
        self.busy_dock_active = false;
        self.busy_dock_resume_at = None;
        self.busy_dock_last_drawn = None;
    }

    fn resume_busy_dock_opt(
        &mut self,
        stdout: &mut impl Write,
        dock_meta: Option<&(usize, String)>,
    ) {
        self.busy_dock_resume_at = None;
        if let Some((cols, footer)) = dock_meta {
            self.resume_busy_dock(stdout, true, *cols, footer);
        }
    }

    fn plan_stream_dock_resume(
        &mut self,
        is_tty: bool,
        now: Instant,
        allow_coalesce: bool,
    ) -> BusyDockAction {
        if !is_tty || !self.busy_dock_active || self.busy_dock_shown != BusyDockShown::None {
            return BusyDockAction::None;
        }
        if allow_coalesce
            && let Some(last) = self.busy_dock_last_drawn
            && now.saturating_duration_since(last) < BUSY_DOCK_COALESCE
        {
            if self.busy_dock_resume_at.is_none() {
                self.busy_dock_resume_at = Some(last + BUSY_DOCK_COALESCE);
                return BusyDockAction::WakeForDeferred;
            }
            return BusyDockAction::None;
        }
        self.busy_dock_resume_at = None;
        BusyDockAction::ResumeNow
    }

    fn resume_busy_dock(
        &mut self,
        stdout: &mut impl Write,
        is_tty: bool,
        cols: usize,
        footer: &str,
    ) {
        // 即使因右边界延迟折行提前返回，也先清零待补绘时刻，防止 `select` 0ms 忙等。
        self.busy_dock_resume_at = None;
        if !is_tty || !self.busy_dock_active || self.busy_dock_shown != BusyDockShown::None {
            return;
        }
        let width = cols.max(1);
        let shown = if self.need_newline {
            let col = self.stream_col % width;
            // 恰好停在终端右边界延迟折行点时暂不挂 Dock，避免上移行数歧义。
            if self.stream_col > 0 && col == 0 {
                return;
            }
            let _ = stdout.write_all(b"\n");
            BusyDockShown::MidLine { col }
        } else {
            BusyDockShown::FreshLine
        };
        let rule = hairline_rule(cols, true);
        let budget = cols.saturating_sub(3).max(1);
        let (input_disp, target_col) = if self.busy_draft_text.is_empty() {
            let ph = truncate_display_width(TerminalUI::busy_input_placeholder(), budget);
            (format!("\x1b[2m{ph}\x1b[0m"), 2)
        } else {
            let (fit, cursor_col) =
                fit_dock_input(&self.busy_draft_text, self.busy_draft_cursor, budget);
            (fit, 2 + cursor_col)
        };
        let _ = write!(
            stdout,
            "{rule}\n\x1b[1;36m❯\x1b[0m {input_disp}\n{rule}\n{footer}\x1b[2A\r\x1b[{target_col}C"
        );
        self.busy_dock_shown = shown;
        self.busy_dock_last_drawn = Some(Instant::now());
    }

    fn flush_markdown(&mut self, stdout: &mut impl Write, reset_state: bool) {
        let tail = self.md.flush(reset_state);
        if !tail.is_empty() {
            let _ = stdout.write_all(tail.as_bytes());
            self.need_newline = !tail.ends_with('\n');
            if self.need_newline {
                advance_display_col(&mut self.stream_col, &tail);
            } else {
                self.stream_col = 0;
            }
        }
    }

    /// 冲刷待输出的流式 Markdown 尾部并在需要时补齐换行，为新一行状态/工具/权限输出做准备。
    fn begin_block_line(&mut self, stdout: &mut impl Write, is_tty: bool) {
        self.suspend_busy_dock(stdout);
        if is_tty {
            self.flush_markdown(stdout, false);
        }
        if self.need_newline {
            let _ = stdout.write_all(b"\n");
            self.need_newline = false;
            self.stream_col = 0;
        }
    }

    /// 流式输出思考片段（`agent_thought_chunk`）：仅在进入思考段时输出前缀，连续片段同行拼接。
    fn write_thought_chunk(
        &mut self,
        stdout: &mut impl Write,
        is_tty: bool,
        raw_text: &str,
    ) -> bool {
        let text = sanitize_multiline(raw_text);
        if text.is_empty() {
            return false;
        }
        if self.stream_mode != StreamMode::Thought {
            let trimmed_start = text.trim_start_matches('\n');
            if trimmed_start.trim().is_empty() {
                return false;
            }
            self.begin_block_line(stdout, is_tty);
            if is_tty {
                let _ = write!(stdout, "\x1b[2m◌ {trimmed_start}\x1b[0m");
                self.stream_col = 2;
            } else {
                let _ = write!(stdout, "[thought] {trimmed_start}");
                self.stream_col = 10;
            }
            advance_display_col(&mut self.stream_col, trimmed_start);
            self.need_newline = !trimmed_start.ends_with('\n');
            if !self.need_newline {
                self.stream_col = 0;
            }
            self.stream_mode = StreamMode::Thought;
        } else {
            self.suspend_busy_dock(stdout);
            if is_tty {
                let _ = write!(stdout, "\x1b[2m{text}\x1b[0m");
            } else {
                let _ = stdout.write_all(text.as_bytes());
            }
            advance_display_col(&mut self.stream_col, &text);
            self.need_newline = !text.ends_with('\n');
            if !self.need_newline {
                self.stream_col = 0;
            }
        }
        true
    }

    /// 闭合当前整轮对话的 `OSC 133` 可折叠区块（彻底擦除运行中 Dock，避免污染折叠块内容）。
    fn close_osc133_turn(&mut self, stdout: &mut impl Write, exit_code: i32) {
        self.deactivate_busy_dock();
        self.suspend_busy_dock(stdout);
        if self.osc133_turn_open {
            if self.need_newline {
                let _ = stdout.write_all(b"\n");
                self.need_newline = false;
                self.stream_col = 0;
            }
            let _ = write!(stdout, "\x1b]133;D;{exit_code}\x07");
            self.osc133_turn_open = false;
        }
    }
}

struct PermPending {
    slot: Arc<(Mutex<Option<Option<String>>>, Condvar)>,
}

/// 待执行的提示词入队项。
pub(super) struct QueuedPrompt {
    pub(super) text: String,
    /// 是否为运行中排队的追问：出队时由 `worker_loop` 补发 `❯ <text>` 与 `OSC 133;A/B`，
    /// 确保每轮追问各自独立成块且视觉清晰。
    pub(super) queued_followup: bool,
}

pub(super) struct PromptQueue {
    items: Mutex<VecDeque<Option<QueuedPrompt>>>,
    cvar: Condvar,
}

impl PromptQueue {
    fn new() -> Self {
        Self {
            items: Mutex::new(VecDeque::new()),
            cvar: Condvar::new(),
        }
    }

    pub(super) fn push(&self, item: Option<QueuedPrompt>) -> usize {
        if let Ok(mut q) = self.items.lock() {
            q.push_back(item);
            let len = q.iter().filter(|x| x.is_some()).count();
            self.cvar.notify_one();
            len
        } else {
            0
        }
    }

    /// 清空尚未执行的排队追问（保留 `None` 退出哨兵），返回丢弃条数。
    pub(super) fn clear_pending(&self) -> usize {
        if let Ok(mut q) = self.items.lock() {
            let before = q.len();
            q.retain(Option::is_none);
            before.saturating_sub(q.len())
        } else {
            0
        }
    }

    fn pop_timeout(&self, timeout: Duration) -> Option<Option<QueuedPrompt>> {
        let mut q = self.items.lock().ok()?;
        if let Some(item) = q.pop_front() {
            return Some(item);
        }
        let (mut q, _) = self.cvar.wait_timeout(q, timeout).ok()?;
        q.pop_front()
    }

    fn is_empty(&self) -> bool {
        self.items.lock().map(|q| q.is_empty()).unwrap_or(true)
    }

    pub(super) fn pending_count(&self) -> usize {
        self.items
            .lock()
            .map(|q| q.iter().filter(|x| x.is_some()).count())
            .unwrap_or(0)
    }
}

/// ACP 服务端通过 `available_commands_update` 声明的动态斜杠命令。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RemoteSlashCommand {
    pub(super) name: String,
    pub(super) desc: String,
    pub(super) input_hint: Option<String>,
}

pub(super) struct TerminalUI {
    app_name: String,
    skip_permissions: AtomicBool,
    is_tty: bool,
    quiet: bool,
    /// 是否为交互模式（非 `--once`）：控制是否由 `acp-tty` 自身发出 `OSC 133` 命令块与交互提示符，
    /// 以及是否允许在 TTY 中阻塞等待权限审批输入（`--once` 模式下无 stdin 读循环，未放权时直接拒绝以防死锁）。
    interactive: bool,
    out: Mutex<OutputState>,
    pub(super) stop: AtomicBool,
    pub(super) busy: AtomicBool,
    /// 记录 TTY 输入循环是否正在运行（仅此时启用流式 Dock 延后合并唤醒）。
    tty_loop_active: AtomicBool,
    /// 记录本会话中是否有 prompt 请求失败（供 `--once` 模式返回非零退出码）。
    pub(super) had_error: AtomicBool,
    pub(super) queue: PromptQueue,
    perm: Mutex<Option<PermPending>>,
    /// 串行化并发权限请求：同一时刻只展示并占用一个 `perm` 槽，后续请求排队等前一个结束。
    perm_gate: Mutex<()>,
    session_id: Mutex<String>,
    status_model: Mutex<String>,
    status_mode: Mutex<Option<String>>,
    config_opts: Mutex<Vec<Json>>,
    session_modes: Mutex<SessionModes>,
    status_usage: Mutex<Option<String>>,
    remote_commands: Mutex<Vec<RemoteSlashCommand>>,
    #[cfg(unix)]
    pub(super) wake_r: libc::c_int,
    #[cfg(unix)]
    pub(super) wake_w: libc::c_int,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PermissionDecision {
    AllowOnce,
    AllowAlways,
    Reject,
}

/// 从 ACP `session/request_permission` 的 `params.options` 中按语义 `kind` 挑选服务端实际定义的 `optionId`。
/// 只接受与用户选择语义完全一致的 kind，不把“本次允许”替换为更持久的 `allow_always`，也不臆造未公布的 optionId。
fn pick_permission_option(params: &Json, decision: PermissionDecision) -> Option<String> {
    let wanted = match decision {
        PermissionDecision::AllowOnce => "allow_once",
        PermissionDecision::AllowAlways => "allow_always",
        PermissionDecision::Reject => "reject_once",
    };
    params
        .get("options")
        .and_then(Json::as_array)?
        .iter()
        .find_map(|opt| {
            (opt.get("kind").and_then(Json::as_str) == Some(wanted))
                .then(|| opt.get("optionId").and_then(Json::as_str))
                .flatten()
                .map(str::to_owned)
        })
}

/// 自动审批模式：优先 `allow_always`；服务端未提供时仅对当前请求回退 `allow_once`，不扩大授权范围。
fn pick_auto_approve_option(params: &Json) -> Option<String> {
    pick_permission_option(params, PermissionDecision::AllowAlways)
        .or_else(|| pick_permission_option(params, PermissionDecision::AllowOnce))
}

/// 将用户选择映射到服务端实际公布且语义一致的 optionId；
/// 只有确实选中 `allow_always` 时才允许开启会话级自动审批。
fn decide_permission(params: &Json, choice: Option<&str>) -> (Option<String>, bool) {
    let Some(choice) = choice else {
        return (None, false);
    };
    let decision = match choice {
        "allow-once" => PermissionDecision::AllowOnce,
        "allow-always" => PermissionDecision::AllowAlways,
        _ => PermissionDecision::Reject,
    };
    let option = pick_permission_option(params, decision);
    let enable_auto = decision == PermissionDecision::AllowAlways && option.is_some();
    (option, enable_auto)
}

fn json_u64(v: &Json) -> Option<u64> {
    v.as_number()
        .filter(|n| n.is_finite() && *n >= 0.0)
        .map(|n| n.round() as u64)
}

/// 从 ACP `usage_update` / `session_info_update` / `session/prompt` 结果中提取总 token 用量。
fn extract_usage_tokens(val: &Json) -> Option<u64> {
    let target = val.get("usage").unwrap_or(val);
    for key in ["totalTokens", "total_tokens", "used", "contextUsed", "tokens"] {
        if let Some(n) = target.get(key).and_then(json_u64) {
            return Some(n);
        }
    }
    let input = target
        .get("inputTokens")
        .or_else(|| target.get("input_tokens"))
        .and_then(json_u64);
    let output = target
        .get("outputTokens")
        .or_else(|| target.get("output_tokens"))
        .and_then(json_u64);
    match (input, output) {
        (Some(i), Some(o)) => Some(i.saturating_add(o)),
        (Some(i), None) => Some(i),
        (None, Some(o)) => Some(o),
        (None, None) => None,
    }
}

/// 统一格式化输出给终端的标题：`<Agent> - <会话名>`（避免重复拼接前缀）。
pub(super) fn format_session_title(app_name: &str, session_name: &str) -> String {
    let prefix = format!("{app_name} - ");
    if session_name.starts_with(&prefix) {
        session_name.to_owned()
    } else {
        format!("{prefix}{session_name}")
    }
}

/// 解析 ACP `available_commands_update` 中的 `availableCommands` 数组。
fn parse_available_commands(arr: &[Json]) -> Vec<RemoteSlashCommand> {
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(raw_name) = item.get("name").and_then(Json::as_str) else {
            continue;
        };
        let name = sanitize_inline(raw_name.trim().trim_start_matches('/'));
        if name.is_empty() || name.chars().any(char::is_whitespace) {
            continue;
        }
        let desc = item
            .get("description")
            .and_then(Json::as_str)
            .map(|s| sanitize_inline(s.trim()))
            .unwrap_or_default();
        let input_hint = item
            .get("input")
            .and_then(|v| v.get("hint"))
            .and_then(Json::as_str)
            .map(|s| sanitize_inline(s.trim()))
            .filter(|s| !s.is_empty());
        out.push(RemoteSlashCommand {
            name,
            desc,
            input_hint,
        });
    }
    out
}

/// 将 token 数量格式化为紧凑字符串（如 `850 tok`、`12.4k tok`、`1.2M tok`）。
fn format_tokens_compact(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M tok", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k tok", tokens as f64 / 1_000.0)
    } else {
        format!("{tokens} tok")
    }
}

impl TerminalUI {
    pub(super) fn new(
        app_name: String,
        skip_permissions: bool,
        is_tty: bool,
        quiet: bool,
        interactive: bool,
    ) -> Result<Self, String> {
        #[cfg(unix)]
        let (wake_r, wake_w) = {
            let mut fds = [0 as libc::c_int; 2];
            // SAFETY: `fds` 为有效的 2 元素栈数组，由 `libc::pipe` 写入读写端 fd。
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return Err("failed to create wake pipe".to_owned());
            }
            for &fd in &fds {
                // SAFETY: `fd` 为刚创建成功的合法管道描述符，设置非阻塞标志无内存别名风险。
                unsafe {
                    let flags = libc::fcntl(fd, libc::F_GETFL);
                    if flags >= 0 {
                        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                    }
                }
            }
            (fds[0], fds[1])
        };
        Ok(Self {
            app_name,
            skip_permissions: AtomicBool::new(skip_permissions),
            is_tty,
            quiet,
            interactive,
            out: Mutex::new(OutputState::default()),
            stop: AtomicBool::new(false),
            busy: AtomicBool::new(false),
            tty_loop_active: AtomicBool::new(false),
            had_error: AtomicBool::new(false),
            queue: PromptQueue::new(),
            perm: Mutex::new(None),
            perm_gate: Mutex::new(()),
            session_id: Mutex::new(String::new()),
            status_model: Mutex::new("default".to_owned()),
            status_mode: Mutex::new(None),
            config_opts: Mutex::new(Vec::new()),
            session_modes: Mutex::new(SessionModes::default()),
            status_usage: Mutex::new(None),
            remote_commands: Mutex::new(Vec::new()),
            #[cfg(unix)]
            wake_r,
            #[cfg(unix)]
            wake_w,
        })
    }

    pub(super) fn wake(&self) {
        #[cfg(unix)]
        // SAFETY: `wake_w` 在 `TerminalUI` 存活期间有效，写入单字节栈变量安全。
        unsafe {
            let b: u8 = b'x';
            let _ = libc::write(self.wake_w, (&raw const b).cast(), 1);
        }
    }

    #[cfg(unix)]
    pub(super) fn drain_wake(&self) {
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: `wake_r` 为非阻塞有效 fd，`buf` 指向有效可写栈缓冲区。
            let n = unsafe { libc::read(self.wake_r, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }

    pub(super) fn write_stdout(&self, text: &str) {
        if let Ok(_guard) = self.out.lock() {
            let mut stdout = io::stdout().lock();
            let _ = stdout.write_all(text.as_bytes());
            let _ = stdout.flush();
        }
    }

    pub(super) fn emit_status(
        &self,
        state: &str,
        kind: Option<&str>,
        title: Option<&str>,
        msg: Option<&str>,
    ) {
        self.write_stdout(&format_osc7501(&self.app_name, state, kind, title, msg));
    }

    pub(super) fn emit_title(&self, title: &str) {
        let clean = sanitize_title(title);
        self.write_stdout(&format!("\x1b]2;{clean}\x07"));
    }

    pub(super) fn emit_cwd(&self, path: &Path) {
        self.write_stdout(&format_osc7_cwd(path));
    }

    pub(super) fn input_placeholder() -> &'static str {
        tr(
            "输入指令，或键入 / 打开命令面板…",
            "Enter a prompt, or type / for commands…",
        )
    }

    pub(super) fn skip_permissions(&self) -> bool {
        self.skip_permissions.load(Ordering::SeqCst)
    }

    pub(super) fn set_skip_permissions(&self, enabled: bool) {
        self.skip_permissions.store(enabled, Ordering::SeqCst);
    }

    pub(super) fn set_session_id(&self, sid: &str) {
        if let Ok(mut g) = self.session_id.lock() {
            *g = sid.to_owned();
        }
    }

    pub(super) fn current_session_id(&self) -> String {
        self.session_id
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub(super) fn update_usage_from_json(&self, val: &Json) {
        if let Some(tokens) = extract_usage_tokens(val)
            && let Ok(mut g) = self.status_usage.lock()
        {
            *g = Some(format_tokens_compact(tokens));
        }
    }

    pub(super) fn reset_usage(&self) {
        if let Ok(mut g) = self.status_usage.lock() {
            *g = None;
        }
    }

    pub(super) fn status_usage_label(&self) -> Option<String> {
        self.status_usage.lock().ok().and_then(|g| g.clone())
    }

    pub(super) fn set_remote_commands(&self, cmds: Vec<RemoteSlashCommand>) {
        if let Ok(mut g) = self.remote_commands.lock() {
            *g = cmds;
        }
    }

    #[cfg(unix)]
    pub(super) fn clear_remote_commands(&self) {
        if let Ok(mut g) = self.remote_commands.lock() {
            g.clear();
        }
    }

    #[cfg(unix)]
    pub(super) fn remote_commands(&self) -> Vec<RemoteSlashCommand> {
        self.remote_commands
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(super) fn set_status_model(&self, label: &str) {
        if let Ok(mut g) = self.status_model.lock() {
            *g = label.to_owned();
        }
    }

    pub(super) fn status_model_label(&self) -> String {
        self.status_model
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| "default".to_owned())
    }

    pub(super) fn set_session_state(&self, config_opts: Vec<Json>, modes: SessionModes) {
        let model_label = format_model_label(&config_opts);
        let mode_label = format_mode_label(&config_opts, &modes);
        if let Ok(mut g) = self.config_opts.lock() {
            *g = config_opts;
        }
        if let Ok(mut g) = self.session_modes.lock() {
            *g = modes;
        }
        if let Ok(mut g) = self.status_model.lock() {
            *g = model_label;
        }
        if let Ok(mut g) = self.status_mode.lock() {
            *g = mode_label;
        }
    }

    pub(super) fn set_config_opts(&self, config_opts: Vec<Json>) {
        let modes = self.session_modes();
        let model_label = format_model_label(&config_opts);
        let mode_label = format_mode_label(&config_opts, &modes);
        if let Ok(mut g) = self.config_opts.lock() {
            *g = config_opts;
        }
        if let Ok(mut g) = self.status_model.lock() {
            *g = model_label;
        }
        if let Ok(mut g) = self.status_mode.lock() {
            *g = mode_label;
        }
    }

    #[cfg(any(unix, test))]
    pub(super) fn config_opts(&self) -> Vec<Json> {
        self.config_opts
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub(super) fn session_modes(&self) -> SessionModes {
        self.session_modes
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub(super) fn set_current_mode_id(&self, mode_id: &str) {
        let clean = sanitize_inline(mode_id.trim());
        if clean.is_empty() {
            return;
        }
        let opts = self
            .config_opts
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let modes = if let Ok(mut g) = self.session_modes.lock() {
            g.current_mode_id = Some(clean.clone());
            g.clone()
        } else {
            return;
        };
        let mode_label = resolve_mode_label_for_id(&opts, &modes, &clean);
        if let Ok(mut g) = self.status_mode.lock() {
            *g = Some(mode_label);
        }
    }

    pub(super) fn status_mode_label(&self) -> Option<String> {
        self.status_mode.lock().ok().and_then(|g| g.clone())
    }

    /// 格式化任意底部 1 行微状态栏（按终端视觉列宽截断，避免窄窗格或宽字符折行导致光标错位；供就绪/命令/选择底栏共用）。
    pub(super) fn format_status_footer(
        color: &str,
        badge: &str,
        rest: &str,
        cols: usize,
    ) -> String {
        let max_cols = cols.saturating_sub(1);
        let badge_cols = display_width(badge);
        if max_cols <= badge_cols {
            let short = truncate_display_width(badge, max_cols);
            return format!("{color}{short}\x1b[0m");
        }
        let rest_fit = truncate_display_width(rest, max_cols - badge_cols);
        format!("{color}{badge}\x1b[0m\x1b[2m{rest_fit}\x1b[0m")
    }

    /// 底部运行中输入框占位提示文案（中英双语）。
    pub(super) fn busy_input_placeholder() -> &'static str {
        tr(
            "正在运行，输入可排队追问…",
            "Working — type to queue a follow-up…",
        )
    }

    fn footer_meta_prefix(&self) -> String {
        let model = self.status_model_label();
        let mut meta = format!(" · {model}");
        if let Some(mode) = self.status_mode_label()
            && !mode.is_empty()
        {
            meta.push_str(" · ");
            meta.push_str(&mode);
        }
        if let Some(usage) = self.status_usage_label() {
            meta.push_str(" · ");
            meta.push_str(&usage);
        }
        if self.skip_permissions() {
            meta.push_str(tr(" · 自动审批", " · auto"));
        }
        meta
    }

    /// 格式化底部 1 行就绪微状态栏。
    pub(super) fn format_ready_footer(&self, cols: usize) -> String {
        let mut meta = self.footer_meta_prefix();
        meta.push_str(tr(
            "   Enter 发送 · / 命令 · ! 本地 · @ 文件 · ^D 退出",
            "   Enter send · / commands · ! local · @ files · ^D quit",
        ));
        Self::format_status_footer("\x1b[32m", tr("● 就绪", "● Ready"), &meta, cols)
    }

    /// 格式化底部 1 行运行中微状态栏（在获取 `self.out` 锁之前调用）。
    pub(super) fn format_busy_footer(&self, cols: usize) -> String {
        let mut meta = self.footer_meta_prefix();
        let queued = self.queue.pending_count();
        if queued > 0 {
            meta.push_str(&tr_fmt!(" · 已排队 {queued} 条", " · {queued} queued"));
        }
        meta.push_str(tr(
            "   Enter 排队追问 · ^C 取消",
            "   Enter queue · ^C cancel",
        ));
        Self::format_status_footer("\x1b[33m", tr("● 运行中", "● Working"), &meta, cols)
    }

    /// 输出极简 1 行会话头；`with_rule` 为 `true` 时附带细分隔线（避免与紧随其后的 `emit_prompt` 叠出双横线）。
    pub(super) fn emit_session_header(&self, cwd: &Path, with_rule: bool) {
        let cwd_short = crate::registry::shorten_home(&cwd.to_string_lossy());
        if self.is_tty {
            let head = format!(
                "\x1b[1;36m◆\x1b[0m \x1b[1m{}\x1b[0m \x1b[2m· {cwd_short}\x1b[0m",
                self.app_name
            );
            if with_rule {
                let rule = hairline_rule(terminal_cols(), true);
                self.print_line(&format!("{head}\n{rule}"));
            } else {
                self.print_line(&head);
            }
        } else {
            self.print_line(&format!("{} · {cwd_short}", self.app_name));
        }
    }

    /// 输出底部固定输入区（上细分隔线 + `❯ ` 提示符 + 下细分隔线 + 底部微状态栏，并将光标移回输入行）。
    pub(super) fn emit_prompt(&self) {
        if !self.is_tty {
            self.write_stdout("\x1b]133;A\x07❯ \x1b]133;B\x07");
            self.emit_status("idle", None, None, None);
            return;
        }
        let cols = terminal_cols();
        let rule = hairline_rule(cols, true);
        let placeholder =
            truncate_display_width(Self::input_placeholder(), cols.saturating_sub(3));
        let footer = self.format_ready_footer(cols);
        self.write_stdout(&format!(
            "{rule}\n\x1b]133;A\x07\x1b[1;36m❯\x1b[0m \x1b]133;B\x07\x1b[2m{placeholder}\x1b[0m\n{rule}\n{footer}\x1b[2A\r\x1b[2C"
        ));
        // `OSC 133;A` 会清空 `winc-pty` 的瞬态状态，提示符后补发 `idle` 保持 `app` 标识与远端存活识别。
        self.emit_status("idle", None, None, None);
    }

    #[cfg(unix)]
    pub(super) fn set_tty_loop_active(&self, active: bool) {
        self.tty_loop_active.store(active, Ordering::Release);
    }

    fn busy_footer_for_tty(&self) -> Option<(usize, String)> {
        if !self.is_tty {
            return None;
        }
        let cols = terminal_cols();
        Some((cols, self.format_busy_footer(cols)))
    }

    fn resume_busy_dock_now(&self) {
        let dock_meta = self.busy_footer_for_tty();
        if let Ok(mut st) = self.out.lock() {
            let mut stdout = io::stdout().lock();
            st.resume_busy_dock_opt(&mut stdout, dock_meta.as_ref());
            let _ = stdout.flush();
        }
    }

    #[cfg(unix)]
    pub(super) fn next_busy_dock_deadline(&self) -> Option<Instant> {
        self.out
            .lock()
            .ok()
            .and_then(|st| st.busy_dock_active.then_some(st.busy_dock_resume_at).flatten())
    }

    #[cfg(unix)]
    pub(super) fn flush_due_busy_dock(&self) {
        if self
            .next_busy_dock_deadline()
            .is_some_and(|at| Instant::now() >= at)
        {
            self.resume_busy_dock_now();
        }
    }

    fn emit_stream_output(&self, write_fn: impl FnOnce(&mut OutputState, &mut io::StdoutLock<'_>) -> bool) {
        let dock_action = {
            let Ok(mut st) = self.out.lock() else {
                return;
            };
            let mut stdout = io::stdout().lock();
            if write_fn(&mut st, &mut stdout) {
                let action = st.plan_stream_dock_resume(
                    self.is_tty,
                    Instant::now(),
                    self.tty_loop_active.load(Ordering::Relaxed),
                );
                if action != BusyDockAction::ResumeNow {
                    let _ = stdout.flush();
                }
                action
            } else {
                BusyDockAction::None
            }
        };
        match dock_action {
            BusyDockAction::None => {}
            BusyDockAction::WakeForDeferred => self.wake(),
            BusyDockAction::ResumeNow => self.resume_busy_dock_now(),
        }
    }

    pub(super) fn print_line(&self, line: &str) {
        let dock_meta = self.busy_footer_for_tty();
        if let Ok(mut st) = self.out.lock() {
            let mut stdout = io::stdout().lock();
            st.begin_block_line(&mut stdout, self.is_tty);
            let _ = writeln!(stdout, "{line}");
            st.stream_col = 0;
            st.stream_mode = StreamMode::None;
            st.resume_busy_dock_opt(&mut stdout, dock_meta.as_ref());
            let _ = stdout.flush();
        }
    }

    pub(super) fn on_update(&self, params: &Json) {
        let Some(upd) = params.get("update") else {
            return;
        };
        let Some(kind) = upd.get("sessionUpdate").and_then(Json::as_str) else {
            return;
        };
        match kind {
            "agent_thought_chunk" => {
                if self.quiet {
                    return;
                }
                let text = upd
                    .get("content")
                    .and_then(|c| c.get("text"))
                    .and_then(Json::as_str)
                    .unwrap_or("");
                if text.is_empty() {
                    return;
                }
                self.emit_stream_output(|st, stdout| st.write_thought_chunk(stdout, self.is_tty, text));
            }
            "tool_call" => {
                let dock_meta = self.busy_footer_for_tty();
                let Ok(mut st) = self.out.lock() else {
                    return;
                };
                let mut stdout = io::stdout().lock();
                let title = sanitize_title(
                    upd.get("title").and_then(Json::as_str).unwrap_or("tool"),
                );
                let raw_input = upd.get("rawInput");
                let osc_msg = raw_input
                    .map(|v| summarize_tool_input_plain(v, 140))
                    .unwrap_or_default();
                let osc = format_osc7501(
                    &self.app_name,
                    "working",
                    None,
                    Some(&title),
                    (!osc_msg.is_empty()).then_some(osc_msg.as_str()),
                );
                st.tool_started_at = Some(Instant::now());
                if !self.quiet {
                    st.begin_block_line(&mut stdout, self.is_tty);
                    let marker = super::TOOL_BLOCK_PREFIX;
                    let block = raw_input
                        .map(|v| format_tool_input_block(v, self.is_tty))
                        .unwrap_or_default();
                    if self.is_tty {
                        let _ = writeln!(stdout, "\x1b[36m{marker}\x1b[0m \x1b[1;36m{title}\x1b[0m{block}");
                    } else {
                        let _ = writeln!(stdout, "{marker} {title}{block}");
                    }
                    st.stream_mode = StreamMode::None;
                } else if st.stream_mode == StreamMode::Message {
                    // 静默模式下仍需在工具调用前冲刷已有正文并换行，避免工具前后的回复粘在同一行。
                    st.begin_block_line(&mut stdout, self.is_tty);
                    st.stream_mode = StreamMode::None;
                }
                let _ = stdout.write_all(osc.as_bytes());
                st.stream_col = 0;
                st.resume_busy_dock_opt(&mut stdout, dock_meta.as_ref());
                let _ = stdout.flush();
            }
            "tool_call_update" => {
                if self.quiet {
                    return;
                }
                let status = sanitize_inline(
                    upd.get("status").and_then(Json::as_str).unwrap_or(""),
                );
                let mut extra = String::new();
                if status == "failed"
                    && let Some(items) = upd.get("content").and_then(Json::as_array)
                {
                    let mut parts = Vec::new();
                    for item in items {
                        if let Some(c) = item.get("content")
                            && c.get("type").and_then(Json::as_str) == Some("text")
                            && let Some(t) = c.get("text").and_then(Json::as_str)
                            && !t.is_empty()
                        {
                            parts.push(t);
                        }
                    }
                    if !parts.is_empty() {
                        extra.push(' ');
                        extra.push_str(&preview_text(&parts.join(" "), 180));
                    }
                }
                if status.is_empty() && extra.is_empty() {
                    return;
                }
                let dock_meta = self.busy_footer_for_tty();
                let Ok(mut st) = self.out.lock() else {
                    return;
                };
                let mut stdout = io::stdout().lock();
                let is_terminal = matches!(status.as_str(), "completed" | "failed");
                let elapsed = if is_terminal {
                    st.tool_started_at
                        .take()
                        .map(|t| format!(" {:.1}s", t.elapsed().as_secs_f64()))
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                st.begin_block_line(&mut stdout, self.is_tty);
                if self.is_tty {
                    match status.as_str() {
                        "completed" => {
                            let label = tr("完成", "completed");
                            let _ = writeln!(stdout, "\x1b[2;32m  ✓ {label}{elapsed}\x1b[0m");
                        }
                        "failed" => {
                            let label = tr("失败", "failed");
                            let _ = writeln!(stdout, "\x1b[31m  ✗ {label}{elapsed}{extra}\x1b[0m");
                        }
                        _ => {
                            let _ = writeln!(stdout, "\x1b[2m  · {status}{extra}\x1b[0m");
                        }
                    }
                } else {
                    let _ = writeln!(stdout, "[tool {status}]{elapsed}{extra}");
                }
                st.need_newline = false;
                st.stream_col = 0;
                st.stream_mode = StreamMode::None;
                st.resume_busy_dock_opt(&mut stdout, dock_meta.as_ref());
                let _ = stdout.flush();
            }
            "agent_message_chunk" => {
                let Some(content) = upd.get("content") else {
                    return;
                };
                if content.get("type").and_then(Json::as_str) != Some("text") {
                    return;
                }
                let Some(text) = content.get("text").and_then(Json::as_str) else {
                    return;
                };
                if text.is_empty() {
                    return;
                }
                let text = sanitize_multiline(text);
                if text.is_empty() {
                    return;
                }
                self.emit_stream_output(|st, stdout| {
                    let wrote = if self.is_tty {
                        let rendered = st.md.push(&text);
                        if rendered.is_empty() {
                            false
                        } else {
                            st.suspend_busy_dock(stdout);
                            if st.stream_mode != StreamMode::Message && st.need_newline {
                                let _ = stdout.write_all(b"\n");
                                st.need_newline = false;
                                st.stream_col = 0;
                            }
                            let _ = stdout.write_all(rendered.as_bytes());
                            st.need_newline = !rendered.ends_with('\n');
                            if st.need_newline {
                                advance_display_col(&mut st.stream_col, &rendered);
                            } else {
                                st.stream_col = 0;
                            }
                            true
                        }
                    } else {
                        if st.stream_mode != StreamMode::Message && st.need_newline {
                            let _ = stdout.write_all(b"\n");
                            st.need_newline = false;
                            st.stream_col = 0;
                        }
                        let _ = stdout.write_all(text.as_bytes());
                        st.need_newline = !text.ends_with('\n');
                        true
                    };
                    st.stream_mode = StreamMode::Message;
                    wrote
                });
            }
            "plan" => {
                if !self.quiet
                    && let Some(entries) = upd.get("entries").and_then(Json::as_array)
                    && !entries.is_empty()
                {
                    let dock_meta = self.busy_footer_for_tty();
                    let Ok(mut st) = self.out.lock() else {
                        return;
                    };
                    let mut stdout = io::stdout().lock();
                    st.begin_block_line(&mut stdout, self.is_tty);
                    if self.is_tty {
                        let _ = writeln!(stdout, "\x1b[1;36m{}\x1b[0m", tr("◆ 计划", "◆ Plan"));
                    } else {
                        let _ = writeln!(stdout, "{}", tr("计划:", "Plan:"));
                    }
                    for entry in entries {
                        let content = sanitize_inline(
                            entry
                                .get("content")
                                .and_then(Json::as_str)
                                .unwrap_or("")
                                .trim(),
                        );
                        if content.is_empty() {
                            continue;
                        }
                        let status = entry
                            .get("status")
                            .and_then(Json::as_str)
                            .unwrap_or("pending");
                        if self.is_tty {
                            let (icon, style) = match status {
                                "completed" => ("\x1b[32m✓\x1b[0m", "\x1b[2m"),
                                "in_progress" => ("\x1b[36m◐\x1b[0m", ""),
                                _ => ("\x1b[2m○\x1b[0m", "\x1b[2m"),
                            };
                            let _ = writeln!(stdout, "  {icon} {style}{content}\x1b[0m");
                        } else {
                            let icon = match status {
                                "completed" => "[x]",
                                "in_progress" => "[~]",
                                _ => "[ ]",
                            };
                            let _ = writeln!(stdout, "  {icon} {content}");
                        }
                    }
                    st.need_newline = false;
                    st.stream_col = 0;
                    st.stream_mode = StreamMode::None;
                    st.resume_busy_dock_opt(&mut stdout, dock_meta.as_ref());
                    let _ = stdout.flush();
                }
            }
            "available_commands_update" => {
                if let Some(arr) = upd.get("availableCommands").and_then(Json::as_array) {
                    let cmds = parse_available_commands(arr);
                    self.set_remote_commands(cmds);
                    self.wake();
                }
            }
            "current_mode_update" => {
                if let Some(mode_id) = upd
                    .get("currentModeId")
                    .or_else(|| upd.get("modeId"))
                    .and_then(Json::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    self.set_current_mode_id(mode_id);
                    self.wake();
                }
            }
            "config_option_update" => {
                if let Some(arr) = upd.get("configOptions").and_then(Json::as_array) {
                    self.set_config_opts(arr.to_vec());
                    self.wake();
                }
            }
            "usage_update" | "usage" => {
                self.update_usage_from_json(upd);
            }
            "session_info_update" => {
                self.update_usage_from_json(upd);
                if let Some(title) = upd
                    .get("title")
                    .and_then(Json::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let formatted = format_session_title(&self.app_name, title);
                    let clean = sanitize_title(&formatted);
                    self.write_stdout(&format!("\x1b]2;{clean}\x07"));
                }
            }
            _ => {}
        }
    }

    pub(super) fn on_permission(&self, params: &Json) -> Option<String> {
        if self.skip_permissions() {
            return pick_auto_approve_option(params);
        }
        if !self.is_tty || !self.interactive {
            return pick_permission_option(params, PermissionDecision::Reject);
        }
        // ACP 服务端可以并发发起多个 `session/request_permission`；串行展示并依次占用
        // `perm` 槽，避免后到的请求覆盖前一个线程的等待槽使其永久悬挂。
        let _permission_gate = match self.perm_gate.lock() {
            Ok(gate) => gate,
            Err(poisoned) => poisoned.into_inner(),
        };
        if self.stop.load(Ordering::SeqCst)
            || !self.is_tty
            || !self.interactive
        {
            return pick_permission_option(params, PermissionDecision::Reject);
        }
        if self.skip_permissions() {
            return pick_auto_approve_option(params);
        }
        let tc = params.get("toolCall");
        let summary = sanitize_title(tc
            .and_then(|t| t.get("title").and_then(Json::as_str))
            .or_else(|| tc.and_then(|t| t.get("toolCallId").and_then(Json::as_str)))
            .unwrap_or_else(|| tr("工具权限", "tool permission")));
        let raw_block = tc
            .and_then(|t| t.get("rawInput"))
            .map(|v| format_tool_input_block(v, self.is_tty))
            .unwrap_or_default();
        let slot = Arc::new((Mutex::new(None), Condvar::new()));
        if let Ok(mut guard) = self.perm.lock() {
            *guard = Some(PermPending {
                slot: Arc::clone(&slot),
            });
        }
        if let Ok(mut st) = self.out.lock() {
            let mut stdout = io::stdout().lock();
            st.deactivate_busy_dock();
            st.begin_block_line(&mut stdout, self.is_tty);
            let osc = format_osc7501(
                &self.app_name,
                "blocked",
                Some("permission"),
                Some(&summary),
                None,
            );
            let _ = stdout.write_all(osc.as_bytes());
            let perm_title = tr("▲ 权限确认", "▲ Permission");
            let _ = writeln!(stdout, "\x1b[J\x1b[1;33m{perm_title} · {summary}\x1b[0m{raw_block}");
            let _ = write!(
                stdout,
                "{}",
                tr(
                    "\x1b[33m│\x1b[0m \x1b[1;32m[y]\x1b[0m 允许一次   \x1b[1;36m[a]\x1b[0m 始终允许   \x1b[1;31m[n]\x1b[0m 拒绝   \x1b[2m(单键确认 · ^C 取消)\x1b[0m ",
                    "\x1b[33m│\x1b[0m \x1b[1;32m[y]\x1b[0m Allow once   \x1b[1;36m[a]\x1b[0m Always allow   \x1b[1;31m[n]\x1b[0m Reject   \x1b[2m(single key · ^C cancel)\x1b[0m ",
                )
            );
            let _ = stdout.flush();
            st.stream_mode = StreamMode::None;
        }
        self.wake();

        let (lock, cvar) = &*slot;
        let choice: Option<String> = if let Ok(mut g) = lock.lock() {
            loop {
                if let Some(v) = g.take() {
                    break v;
                }
                g = match cvar.wait(g) {
                    Ok(v) => v,
                    Err(_) => break None,
                };
            }
        } else {
            None
        };
        let (option_id, enable_auto) = decide_permission(params, choice.as_deref());
        if enable_auto {
            self.set_skip_permissions(true);
        }
        if let Some(choice) = choice.as_deref() {
            if option_id.is_some() {
                match choice {
                    "allow-once" => {
                        self.write_stdout(tr("\x1b[32m✓ 已允许\x1b[0m\n", "\x1b[32m✓ allowed\x1b[0m\n"))
                    }
                    "allow-always" => self.write_stdout(tr(
                        "\x1b[36m✓ 已始终允许\x1b[0m\n",
                        "\x1b[36m✓ always allowed\x1b[0m\n",
                    )),
                    _ => self.write_stdout(tr("\x1b[31m✗ 已拒绝\x1b[0m\n", "\x1b[31m✗ rejected\x1b[0m\n")),
                }
            } else {
                self.write_stdout(tr(
                    "\x1b[31m✗ 已拒绝（无可用选项）\x1b[0m\n",
                    "\x1b[31m✗ rejected (option unavailable)\x1b[0m\n",
                ));
            }
        }
        let next_state = if self.busy.load(Ordering::SeqCst) {
            if self.interactive
                && let Some(dock_meta) = self.busy_footer_for_tty()
                && let Ok(mut st) = self.out.lock()
            {
                let mut stdout = io::stdout().lock();
                st.busy_dock_active = true;
                st.stream_col = 0;
                st.resume_busy_dock_opt(&mut stdout, Some(&dock_meta));
                let _ = stdout.flush();
            }
            "working"
        } else {
            "idle"
        };
        self.emit_status(next_state, None, None, None);
        option_id
    }

    pub(super) fn has_pending_permission(&self) -> bool {
        self.perm.lock().map(|g| g.is_some()).unwrap_or(false)
    }

    pub(super) fn resolve_permission_input(&self, answer: &str) -> bool {
        let pending = self.perm.lock().ok().and_then(|mut g| g.take());
        let Some(p) = pending else {
            return false;
        };
        let ans = answer.trim().to_ascii_lowercase();
        let choice = match ans.as_str() {
            "y" | "yes" => "allow-once",
            "a" | "always" => "allow-always",
            _ => "reject-once",
        };
        let (lock, cvar) = &*p.slot;
        if let Ok(mut g) = lock.lock() {
            *g = Some(Some(choice.to_owned()));
            cvar.notify_one();
        }
        true
    }

    pub(super) fn cancel_pending_permission(&self) {
        let pending = self.perm.lock().ok().and_then(|mut g| g.take());
        if let Some(p) = pending {
            let (lock, cvar) = &*p.slot;
            if let Ok(mut g) = lock.lock() {
                *g = Some(None);
                cvar.notify_one();
            }
        }
    }

    pub(super) fn on_process_exit(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.cancel_pending_permission();
        self.queue.push(None);
        self.wake();
    }

    pub(super) fn submit(&self, text: &str) {
        let cleaned = text.trim();
        if !cleaned.is_empty() {
            self.queue.push(Some(QueuedPrompt {
                text: cleaned.to_owned(),
                queued_followup: false,
            }));
        }
    }

    /// 更新运行中（`busy`）底部持久 Dock 的输入草稿与光标位置；传空字符串时重置为空占位。
    pub(super) fn set_busy_draft(&self, text: &str, cursor: usize) {
        let Some(dock_meta) = self.busy_footer_for_tty() else {
            return;
        };
        if let Ok(mut st) = self.out.lock() {
            let mut stdout = io::stdout().lock();
            st.suspend_busy_dock(&mut stdout);
            st.busy_draft_text.clear();
            st.busy_draft_text.push_str(text);
            st.busy_draft_cursor = cursor.min(st.busy_draft_text.chars().count());
            st.resume_busy_dock_opt(&mut stdout, Some(&dock_meta));
            let _ = stdout.flush();
        }
    }

    /// 运行中排队一条追问，返回当前队列中的位置（1-based）；空文本返回 0。
    pub(super) fn enqueue_followup(&self, text: &str) -> usize {
        self.set_busy_draft("", 0);
        let cleaned = text.trim();
        if cleaned.is_empty() {
            return 0;
        }
        let pos = self.queue.push(Some(QueuedPrompt {
            text: cleaned.to_owned(),
            queued_followup: true,
        }));
        let preview = preview_text(cleaned, 80);
        if self.is_tty {
            self.print_line(&tr_fmt!(
                "\x1b[2m↳ [已排队 #{pos}] {preview}\x1b[0m",
                "\x1b[2m↳ [queued #{pos}] {preview}\x1b[0m"
            ));
        } else {
            self.print_line(&tr_fmt!(
                "[已排队 #{pos}] {preview}",
                "[queued #{pos}] {preview}"
            ));
        }
        pos
    }

    pub(super) fn finish_active_block(&self, exit_code: i32) {
        if !self.interactive {
            return;
        }
        if let Ok(mut st) = self.out.lock() {
            let mut stdout = io::stdout().lock();
            st.deactivate_busy_dock();
            st.close_osc133_turn(&mut stdout, exit_code);
            let _ = stdout.flush();
        }
    }

    pub(super) fn worker_loop(self: Arc<Self>, bridge: Arc<AcpBridge>) {
        while !self.stop.load(Ordering::SeqCst) {
            let Some(item) = self.queue.pop_timeout(Duration::from_millis(200)) else {
                continue;
            };
            let Some(QueuedPrompt {
                text,
                queued_followup,
            }) = item
            else {
                break;
            };
            let session_id = self.current_session_id();
            self.busy.store(true, Ordering::SeqCst);
            let prompt_preview = preview_text(&text, 80);
            if self.interactive {
                let dock_meta = self.busy_footer_for_tty();
                if let Ok(mut st) = self.out.lock() {
                    let mut stdout = io::stdout().lock();
                    if queued_followup {
                        st.begin_block_line(&mut stdout, self.is_tty);
                        let display = text.replace('\n', "\n  ");
                        if self.is_tty {
                            let _ = write!(
                                stdout,
                                "\x1b]133;A\x07\x1b[1;36m❯\x1b[0m {display}\x1b]133;B\x07\n\x1b]133;C\x07"
                            );
                        } else {
                            let _ = write!(
                                stdout,
                                "\x1b]133;A\x07❯ {display}\x1b]133;B\x07\n\x1b]133;C\x07"
                            );
                        }
                    } else {
                        let _ = stdout.write_all(b"\x1b]133;C\x07");
                    }
                    st.osc133_turn_open = true;
                    st.need_newline = false;
                    st.stream_col = 0;
                    st.busy_dock_active = self.is_tty;
                    st.resume_busy_dock_opt(&mut stdout, dock_meta.as_ref());
                    let _ = stdout.flush();
                }
            }
            self.emit_status("working", None, Some(&prompt_preview), None);
            let res = bridge.request(
                "session/prompt",
                |w| {
                    w.field_str("sessionId", &session_id);
                    w.field_array("prompt", |w| {
                        w.object(|w| {
                            w.field_str("type", "text");
                            w.field_str("text", &text);
                        });
                    });
                },
                None,
            );
            let final_status: (&str, Option<&str>, Option<String>) = match res {
                Ok(resp) => {
                    if let Some(err) = resp.get("error") {
                        let msg = err
                            .get("message")
                            .and_then(Json::as_str)
                            .map(str::to_owned)
                            .unwrap_or_else(|| err.compact());
                        let msg = sanitize_multiline(&msg);
                        self.had_error.store(true, Ordering::SeqCst);
                        if let Ok(mut st) = self.out.lock() {
                            st.deactivate_busy_dock();
                        }
                        self.print_line(&tr_fmt!("\n[错误] {msg}", "\n[error] {msg}"));
                        self.finish_active_block(1);
                        let err_preview = preview_text(&msg, 180);
                        ("error", Some(tr("错误", "Error")), Some(err_preview))
                    } else {
                        if let Some(result) = resp.get("result") {
                            self.update_usage_from_json(result);
                        }
                        let stop_reason = resp
                            .get("result")
                            .and_then(|r| r.get("stopReason"))
                            .and_then(Json::as_str);
                        if stop_reason == Some("cancelled") {
                            if let Ok(mut st) = self.out.lock() {
                                st.deactivate_busy_dock();
                            }
                            self.print_line(tr("[已取消]", "[cancelled]"));
                            self.finish_active_block(130);
                            ("idle", None, None)
                        } else {
                            if let Ok(mut st) = self.out.lock() {
                                let mut stdout = io::stdout().lock();
                                st.deactivate_busy_dock();
                                st.suspend_busy_dock(&mut stdout);
                                if self.is_tty {
                                    st.flush_markdown(&mut stdout, true);
                                }
                                if st.need_newline {
                                    let _ = stdout.write_all(b"\n");
                                    st.need_newline = false;
                                    st.stream_col = 0;
                                }
                                let _ = stdout.flush();
                            }
                            self.finish_active_block(0);
                            ("done", None, None)
                        }
                    }
                }
                Err(err) => {
                    let err = sanitize_multiline(&err);
                    self.had_error.store(true, Ordering::SeqCst);
                    if let Ok(mut st) = self.out.lock() {
                        st.deactivate_busy_dock();
                    }
                    self.print_line(&tr_fmt!("\n[错误] {err}", "\n[error] {err}"));
                    self.finish_active_block(1);
                    let err_preview = preview_text(&err, 180);
                    ("error", Some(tr("错误", "Error")), Some(err_preview))
                }
            };
            self.busy.store(false, Ordering::SeqCst);
            if let Ok(mut st) = self.out.lock() {
                let mut stdout = io::stdout().lock();
                st.deactivate_busy_dock();
                st.suspend_busy_dock(&mut stdout);
                if self.is_tty {
                    st.flush_markdown(&mut stdout, true);
                }
                let _ = stdout.flush();
                st.tool_started_at = None;
                st.stream_mode = StreamMode::None;
                st.stream_col = 0;
            }
            let emitted_prompt =
                self.interactive && self.queue.is_empty() && !self.stop.load(Ordering::SeqCst);
            if emitted_prompt {
                if let Ok(mut st) = self.out.lock() {
                    st.busy_draft_text.clear();
                    st.busy_draft_cursor = 0;
                    st.busy_dock_shown = BusyDockShown::None;
                }
                self.emit_prompt();
                // 唤醒 TTY 输入循环：若用户在运行中已输入半截草稿，可立即回显到新的 `❯ ` 输入框中。
                self.wake();
            }
            // 在 `emit_prompt`（含 `OSC 133;A`）之后发送最终状态，避免 `done`/`error` 被 `133;A` 清空；
            // 若刚在 `emit_prompt` 里发过 `idle` 则避免重复发送。
            if !(emitted_prompt && final_status.0 == "idle") {
                self.emit_status(
                    final_status.0,
                    None,
                    final_status.1,
                    final_status.2.as_deref(),
                );
            }
        }
    }
}

#[cfg(unix)]
impl Drop for TerminalUI {
    fn drop(&mut self) {
        // SAFETY: `wake_r` 与 `wake_w` 仅归本实例独占，析构时各关闭一次。
        unsafe {
            libc::close(self.wake_r);
            libc::close(self.wake_w);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_interactive_once_mode_never_blocks_on_permission_in_tty() {
        let ui = TerminalUI::new("dsh".to_owned(), false, true, true, false).expect("ui");
        // 服务端未公布任何选项时不臆造 optionId，也不会因等待确认而阻塞。
        assert_eq!(ui.on_permission(&Json::Null), None);

        let approved_ui =
            TerminalUI::new("dsh".to_owned(), true, true, true, false).expect("approved ui");
        assert_eq!(approved_ui.on_permission(&Json::Null), None);

        let custom = Json::parse(
            r#"{"options":[{"optionId":"opt_yes","kind":"allow_once"},{"optionId":"opt_no","kind":"reject_once"}]}"#,
        )
        .expect("valid json");
        assert_eq!(ui.on_permission(&custom).as_deref(), Some("opt_no"));
        assert_eq!(
            approved_ui.on_permission(&custom).as_deref(),
            Some("opt_yes")
        );

        let with_always = Json::parse(
            r#"{"options":[{"optionId":"opt_once","kind":"allow_once"},{"optionId":"opt_always","kind":"allow_always"}]}"#,
        )
        .expect("valid json");
        assert_eq!(
            pick_permission_option(&with_always, PermissionDecision::AllowOnce),
            Some("opt_once".to_owned())
        );
        assert_eq!(
            pick_permission_option(&with_always, PermissionDecision::AllowAlways),
            Some("opt_always".to_owned())
        );

        // 只公布 allow_always 时，"Allow once" 不得被静默升级为持久允许。
        let only_always = Json::parse(
            r#"{"options":[{"optionId":"opt_always","kind":"allow_always"},{"optionId":"opt_no","kind":"reject_once"}]}"#,
        )
        .expect("valid json");
        assert_eq!(
            pick_permission_option(&only_always, PermissionDecision::AllowOnce),
            None
        );
        assert_eq!(
            pick_auto_approve_option(&only_always),
            Some("opt_always".to_owned())
        );

        // 仅当语义一致的 allow_always 真正被选中时才开启会话级自动审批。
        assert_eq!(
            decide_permission(&only_always, Some("allow-once")),
            (None, false)
        );
        assert_eq!(
            decide_permission(&with_always, Some("allow-once")),
            (Some("opt_once".to_owned()), false)
        );
        assert_eq!(
            decide_permission(&with_always, Some("allow-always")),
            (Some("opt_always".to_owned()), true)
        );
        assert_eq!(
            decide_permission(&custom, Some("allow-always")),
            (None, false)
        );
        assert_eq!(pick_auto_approve_option(&custom), Some("opt_yes".to_owned()));
        assert_eq!(pick_auto_approve_option(&with_always), Some("opt_always".to_owned()));
    }

    #[test]
    fn remote_command_metadata_is_sanitized() {
        let raw = Json::parse(
            r#"[{"name":"/rev\u001b\u0007iew","description":"do\u001b]0;evil\u0007 it","input":{"hint":"t\u009b2J"}}]"#,
        )
        .expect("valid json");
        let cmds = parse_available_commands(raw.as_array().expect("array"));
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].name, "review");
        assert_eq!(cmds[0].desc, "do]0;evil it");
        assert_eq!(cmds[0].input_hint.as_deref(), Some("t2J"));
        assert!(!cmds[0].desc.chars().any(char::is_control));
    }

    #[test]
    fn usage_extraction_formatting_and_footer_badges() {
        let j1 = Json::parse(r#"{"totalTokens":12450}"#).expect("json");
        assert_eq!(extract_usage_tokens(&j1), Some(12450));
        assert_eq!(format_tokens_compact(850), "850 tok");
        assert_eq!(format_tokens_compact(12450), "12.4k tok");
        assert_eq!(format_tokens_compact(1_250_000), "1.2M tok");

        let j2 = Json::parse(r#"{"usage":{"input_tokens":300,"output_tokens":700}}"#).expect("json");
        assert_eq!(extract_usage_tokens(&j2), Some(1000));

        let ui = TerminalUI::new("DeepSeek".to_owned(), false, true, false, true).expect("ui");
        ui.set_status_model("r1");
        ui.update_usage_from_json(&j1);
        ui.set_skip_permissions(true);
        let footer = ui.format_ready_footer(120);
        assert!(footer.contains("r1"));
        assert!(footer.contains("12.4k tok"));
        assert!(footer.contains(tr("自动审批", "auto")));
        assert!(footer.contains(tr("● 就绪", "● Ready")));

        let narrow = TerminalUI::format_status_footer("\x1b[32m", "● 就绪", " · model", 6);
        assert!(narrow.contains("● 就"));
    }

    #[test]
    fn prompt_queue_tracks_followups_and_clears_pending_without_dropping_shutdown() {
        let q = PromptQueue::new();
        assert_eq!(
            q.push(Some(QueuedPrompt {
                text: "first".to_owned(),
                queued_followup: true,
            })),
            1
        );
        assert_eq!(
            q.push(Some(QueuedPrompt {
                text: "second".to_owned(),
                queued_followup: true,
            })),
            2
        );
        assert_eq!(q.push(None), 2);
        assert_eq!(q.clear_pending(), 2);
        // Shutdown sentinel `None` is preserved
        assert!(matches!(q.pop_timeout(Duration::from_millis(10)), Some(None)));
        assert!(q.is_empty());
    }

    #[test]
    fn thought_chunks_stream_inline_without_per_chunk_newlines() {
        // TTY 模式：跳过开头空白/换行，连续片段同行拼接且仅首次输出 `◌ ` 前缀，保留模型换行
        let mut st = OutputState::default();
        let mut buf = Vec::new();
        assert!(!st.write_thought_chunk(&mut buf, true, "\n  \n"));
        assert!(buf.is_empty());
        assert_eq!(st.stream_mode, StreamMode::None);

        assert!(st.write_thought_chunk(&mut buf, true, "\nLet's "));
        assert!(st.write_thought_chunk(&mut buf, true, "check "));
        assert!(st.write_thought_chunk(&mut buf, true, "this.\n"));
        assert!(!st.need_newline);
        assert!(st.write_thought_chunk(&mut buf, true, "Next line"));
        assert!(st.need_newline);
        assert_eq!(
            String::from_utf8(buf).expect("utf8"),
            "\x1b[2m◌ Let's \x1b[0m\x1b[2mcheck \x1b[0m\x1b[2mthis.\n\x1b[0m\x1b[2mNext line\x1b[0m"
        );

        // 切换到块输出时自动补齐换行，下一段思考重新输出前缀
        let mut next = Vec::new();
        st.begin_block_line(&mut next, true);
        st.stream_mode = StreamMode::None;
        assert!(st.write_thought_chunk(&mut next, true, "Second turn"));
        assert_eq!(
            String::from_utf8(next).expect("utf8"),
            "\n\x1b[2m◌ Second turn\x1b[0m"
        );

        // 非 TTY 模式：使用 `[thought] ` 前缀，同样同行流式拼接
        let mut plain_st = OutputState::default();
        let mut plain = Vec::new();
        assert!(plain_st.write_thought_chunk(&mut plain, false, "Step 1: "));
        assert!(plain_st.write_thought_chunk(&mut plain, false, "inspect"));
        assert_eq!(
            String::from_utf8(plain).expect("utf8"),
            "[thought] Step 1: inspect"
        );
    }

    #[test]
    fn busy_dock_suspends_and_resumes_cleanly_on_fresh_and_mid_line() {
        let mut st = OutputState {
            osc133_turn_open: true,
            busy_dock_active: true,
            busy_draft_text: "hi".to_owned(),
            busy_draft_cursor: 2,
            ..OutputState::default()
        };

        // FreshLine: draws 4-line dock and suspends with `\x1b[1A\r\x1b[J`
        let mut buf = Vec::new();
        st.resume_busy_dock(&mut buf, true, 40, "BUSY");
        assert_eq!(st.busy_dock_shown, BusyDockShown::FreshLine);
        let drawn = String::from_utf8(buf).expect("utf8");
        assert!(drawn.contains("❯\x1b[0m hi"));
        assert!(drawn.contains("BUSY"));
        assert!(drawn.ends_with("\x1b[2A\r\x1b[4C"));

        let mut erase = Vec::new();
        st.suspend_busy_dock(&mut erase);
        assert_eq!(st.busy_dock_shown, BusyDockShown::None);
        assert_eq!(erase, b"\x1b[1A\r\x1b[J");

        // MidLine: suspends back to exact column of incomplete line
        st.need_newline = true;
        st.stream_col = 7;
        let mut mid = Vec::new();
        st.resume_busy_dock(&mut mid, true, 40, "BUSY");
        assert_eq!(st.busy_dock_shown, BusyDockShown::MidLine { col: 7 });
        assert!(mid.starts_with(b"\n"));

        let mut close_buf = Vec::new();
        st.close_osc133_turn(&mut close_buf, 0);
        assert_eq!(st.busy_dock_shown, BusyDockShown::None);
        assert!(!st.osc133_turn_open);
        assert_eq!(
            String::from_utf8(close_buf).expect("utf8"),
            "\x1b[1A\r\x1b[J\x1b[1A\r\x1b[7C\n\x1b]133;D;0\x07"
        );
    }

    #[test]
    fn fit_dock_input_slides_window_around_cursor_without_wrapping() {
        let (s, col) = fit_dock_input("你好世界abcd", 4, 8);
        assert_eq!(s, "好世界ab");
        assert_eq!(col, 6);

        let (s2, col2) = fit_dock_input("abcdefghij", 9, 5);
        assert_eq!(s2, "fghij");
        assert_eq!(col2, 4);

        let (s3, col3) = fit_dock_input("line1\nline2", 11, 20);
        assert_eq!(s3, "line1 line2");
        assert_eq!(col3, 11);

        // `advance_display_col` skips CSI & OSC escapes and counts only visible width
        let mut col = 0;
        advance_display_col(
            &mut col,
            "\x1b[1;36m你好\x1b[0m\x1b]8;;https://example.com\x07ab\x1b]8;;\x07",
        );
        assert_eq!(col, 6);
        advance_display_col(&mut col, "!\nxy");
        assert_eq!(col, 2);
    }

    #[test]
    fn session_update_handles_current_mode_and_config_option_updates() {
        let ui = TerminalUI::new("dsh".to_owned(), false, false, true, false).expect("ui");
        let init_modes = crate::acp::SessionModes {
            current_mode_id: Some("code".to_owned()),
            available_modes: vec![
                crate::acp::SessionMode {
                    id: "code".to_owned(),
                    name: "Code".to_owned(),
                    description: String::new(),
                },
                crate::acp::SessionMode {
                    id: "plan".to_owned(),
                    name: "Plan".to_owned(),
                    description: String::new(),
                },
            ],
        };
        ui.set_session_state(Vec::new(), init_modes);
        assert_eq!(ui.status_mode_label().as_deref(), Some("Code"));
        assert!(ui.format_ready_footer(120).contains("Code"));

        let mode_upd = Json::parse(
            r#"{"update":{"sessionUpdate":"current_mode_update","currentModeId":"plan"}}"#,
        )
        .unwrap();
        ui.on_update(&mode_upd);
        assert_eq!(ui.status_mode_label().as_deref(), Some("Plan"));

        let cfg_upd = Json::parse(
            r#"{"update":{"sessionUpdate":"config_option_update","configOptions":[
                {"id":"model","currentValue":"m2","options":[{"value":"m2","name":"Model Two"}]},
                {"id":"mode","category":"mode","currentValue":"review","options":[{"value":"review","name":"Review"}]}
            ]}}"#,
        )
        .unwrap();
        ui.on_update(&cfg_upd);
        assert_eq!(ui.config_opts().len(), 2);
        assert_eq!(ui.status_model_label(), "Model Two");
        assert_eq!(ui.status_mode_label().as_deref(), Some("Review"));
        let footer = ui.format_ready_footer(120);
        assert!(footer.contains("Model Two"));
        assert!(footer.contains("Review"));

        // 即使 configOptions 中仍保留旧 mode currentValue，current_mode_update 也应立即刷新状态栏模式
        let mode_upd_after_cfg = Json::parse(
            r#"{"update":{"sessionUpdate":"current_mode_update","currentModeId":"plan"}}"#,
        )
        .unwrap();
        ui.on_update(&mode_upd_after_cfg);
        assert_eq!(ui.status_mode_label().as_deref(), Some("Plan"));
    }

    #[test]
    fn stream_dock_coalescing_defers_within_window_and_resumes_after_interval() {
        let mut st = OutputState {
            osc133_turn_open: true,
            busy_dock_active: true,
            ..OutputState::default()
        };
        let t0 = Instant::now();

        // 未绘制过：立即绘制。
        assert_eq!(
            st.plan_stream_dock_resume(true, t0, true),
            BusyDockAction::ResumeNow
        );
        assert!(st.busy_dock_resume_at.is_none());

        // 刚绘制后 25ms 窗口内：首次请求唤醒并记录补绘时刻，后续忽略。
        st.busy_dock_last_drawn = Some(t0);
        assert_eq!(
            st.plan_stream_dock_resume(true, t0 + Duration::from_millis(5), true),
            BusyDockAction::WakeForDeferred
        );
        assert_eq!(st.busy_dock_resume_at, Some(t0 + BUSY_DOCK_COALESCE));
        assert_eq!(
            st.plan_stream_dock_resume(true, t0 + Duration::from_millis(10), true),
            BusyDockAction::None
        );

        // 禁用合并时始终立即绘制并清零待补绘时刻。
        assert_eq!(
            st.plan_stream_dock_resume(true, t0 + Duration::from_millis(12), false),
            BusyDockAction::ResumeNow
        );
        assert!(st.busy_dock_resume_at.is_none());

        // 超过 25ms 后立即绘制并清零待补绘时刻。
        st.busy_dock_resume_at = Some(t0 + BUSY_DOCK_COALESCE);
        assert_eq!(
            st.plan_stream_dock_resume(true, t0 + BUSY_DOCK_COALESCE, true),
            BusyDockAction::ResumeNow
        );
        assert!(st.busy_dock_resume_at.is_none());
    }
}
