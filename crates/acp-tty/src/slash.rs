//! `acp-tty` 交互斜杠命令（`/new`、`/model`、`/thinking`、`/mode`、`/config`、`/skills`、`/approve`、`/clear`、`/help`、`/quit`）与内联键盘选择器。

#![cfg(unix)]

use std::fmt::Write as _;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use winc_json::Json;

use super::acp::{
    AcpBridge, PickerOption, authenticate_acp, create_session, find_mode_config_id,
    list_config_picker_options, list_effort_picker_options, list_extra_config_options,
    list_model_picker_options, list_sessions, resolve_config_option, resolve_effort_value,
    resolve_model_value, resolve_picker_option, restore_session, restore_session_config,
    set_acp_config_option, set_acp_mode,
};
use super::i18n::{tr, tr_fmt};
use super::osc::{display_width, sanitize_inline, terminal_cols, truncate_display_width};
use super::ui::{RemoteSlashCommand, TerminalUI};

/// 交互式会话上下文（供 `/new` 重建会话、`/skills` 扫描与 `!cmd` 本地命令共用）。
pub(super) struct SessionContext {
    pub(super) agent_id: String,
    pub(super) cwd: PathBuf,
    pub(super) default_title: String,
    pub(super) tinc_mcp_bin: Option<PathBuf>,
}

const MAX_PICKER_ROWS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SlashItem {
    pub(super) cmd: &'static str,
    pub(super) insert: &'static str,
    pub(super) desc_zh: &'static str,
    pub(super) desc_en: &'static str,
}

impl SlashItem {
    pub(super) fn desc(&self) -> &'static str {
        tr(self.desc_zh, self.desc_en)
    }
}

pub(super) const SLASH_COMMANDS: &[SlashItem] = &[
    SlashItem {
        cmd: "/new",
        insert: "/new",
        desc_zh: "新建 ACP 会话（重置上下文）",
        desc_en: "Start a new ACP session (reset context)",
    },
    SlashItem {
        cmd: "/resume [id]",
        insert: "/resume ",
        desc_zh: "列出或恢复历史 ACP 会话",
        desc_en: "List or resume a previous ACP session",
    },
    SlashItem {
        cmd: "/model [name]",
        insert: "/model ",
        desc_zh: "查看或切换当前 ACP 模型",
        desc_en: "View or switch the active ACP model",
    },
    SlashItem {
        cmd: "/thinking [level]",
        insert: "/thinking ",
        desc_zh: "查看或切换思考/推理强度",
        desc_en: "View or switch reasoning effort",
    },
    SlashItem {
        cmd: "/mode [name]",
        insert: "/mode ",
        desc_zh: "查看或切换会话模式",
        desc_en: "View or switch session mode",
    },
    SlashItem {
        cmd: "/config [id] [val]",
        insert: "/config ",
        desc_zh: "切换其他 ACP 配置项",
        desc_en: "Switch other ACP config options",
    },
    SlashItem {
        cmd: "/skills [name]",
        insert: "/skills",
        desc_zh: "浏览或调用本地 Skill",
        desc_en: "Browse or invoke a local Skill",
    },
    SlashItem {
        cmd: "/approve [on|off]",
        insert: "/approve",
        desc_zh: "切换会话内自动审批工具调用",
        desc_en: "Toggle auto-approval for tool calls",
    },
    SlashItem {
        cmd: "/thought [full|compact]",
        insert: "/thought ",
        desc_zh: "切换思考过程（单行/完整）",
        desc_en: "Toggle thought display (compact/full)",
    },
    SlashItem {
        cmd: "/retry",
        insert: "/retry",
        desc_zh: "重新发送上一条提示",
        desc_en: "Resend the last prompt",
    },
    SlashItem {
        cmd: "/login [method]",
        insert: "/login",
        desc_zh: "执行 ACP 认证登录",
        desc_en: "Authenticate with the ACP agent",
    },
    SlashItem {
        cmd: "/debug [lines]",
        insert: "/debug",
        desc_zh: "查看最近 ACP RPC 诊断日志",
        desc_en: "Show recent ACP RPC diagnostic logs",
    },
    SlashItem {
        cmd: "/clear",
        insert: "/clear",
        desc_zh: "清屏并重绘输入区 (Ctrl-L)",
        desc_en: "Clear screen and redraw input (Ctrl-L)",
    },
    SlashItem {
        cmd: "/help",
        insert: "/help",
        desc_zh: "显示快捷键与命令速查",
        desc_en: "Show shortcuts and command reference",
    },
    SlashItem {
        cmd: "/quit",
        insert: "/quit",
        desc_zh: "关闭 ACP 会话并退出 (Ctrl-D)",
        desc_en: "Close ACP session and exit (Ctrl-D)",
    },
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SlashEntry {
    pub(super) cmd: String,
    pub(super) insert: String,
    pub(super) desc: String,
}

pub(super) fn scrolling_window(selected: usize, total: usize, max_rows: usize) -> (usize, usize) {
    if total <= max_rows {
        return (0, total);
    }
    let start = selected
        .saturating_sub(max_rows / 2)
        .min(total - max_rows);
    (start, start + max_rows)
}

fn is_builtin_slash_cmd(full: &str) -> bool {
    SLASH_COMMANDS
        .iter()
        .any(|b| b.insert.trim().eq_ignore_ascii_case(full))
}

fn format_remote_cmd_label(full: &str, hint: Option<&str>) -> String {
    match hint {
        Some(h) if h.starts_with('[') || h.starts_with('<') => format!("{full} {h}"),
        Some(h) => format!("{full} <{h}>"),
        None => full.to_owned(),
    }
}

fn format_remote_slash_entry(rc: &RemoteSlashCommand) -> (String, String, String) {
    let raw_full = format!("/{}", rc.name);
    let is_collision = is_builtin_slash_cmd(&raw_full);
    let full = if is_collision {
        format!("//{}", rc.name)
    } else {
        raw_full
    };
    let label = format_remote_cmd_label(&full, rc.input_hint.as_deref());
    let desc = if is_collision {
        let base = if rc.desc.is_empty() {
            tr("透传给 ACP 服务端", "Forward to ACP server")
        } else {
            &rc.desc
        };
        format!("[ACP] {base}")
    } else if rc.desc.is_empty() {
        tr("ACP 服务端命令", "ACP server command").to_owned()
    } else {
        rc.desc.clone()
    };
    (full, label, desc)
}

pub(super) fn filter_slash_commands(
    input: &str,
    remote: &[RemoteSlashCommand],
) -> Vec<SlashEntry> {
    if !input.starts_with('/') || input.contains(char::is_whitespace) {
        return Vec::new();
    }
    let q = input.to_ascii_lowercase();
    let mut out: Vec<SlashEntry> = SLASH_COMMANDS
        .iter()
        .filter(|item| item.insert.trim().to_ascii_lowercase().starts_with(&q))
        .map(|item| SlashEntry {
            cmd: item.cmd.to_owned(),
            insert: item.insert.to_owned(),
            desc: item.desc().to_owned(),
        })
        .collect();

    for rc in remote {
        let (full, cmd, desc) = format_remote_slash_entry(rc);
        let full_lower = full.to_ascii_lowercase();
        if !full_lower.starts_with(&q) {
            continue;
        }
        if out
            .iter()
            .any(|e| e.insert.trim().eq_ignore_ascii_case(&full))
        {
            continue;
        }
        let insert = if rc.input_hint.is_some() {
            format!("{full} ")
        } else {
            full
        };
        out.push(SlashEntry { cmd, insert, desc });
    }
    out
}

enum PickerKind {
    ConfigOption {
        config_id: String,
        kind_label: String,
    },
    Mode,
    ConfigCategory,
    Skill,
    Login,
    Resume,
}

pub(super) enum PickerConfirmOutcome {
    Done,
    Prefill(String),
    OpenPicker(ActivePicker),
}

/// 内联键盘交互选择器（供 `/model`、`/thinking`、`/mode`、`/config` 与 `/skills` 共用）。
pub(super) struct ActivePicker {
    kind: PickerKind,
    title: String,
    pub(super) options: Vec<PickerOption>,
    pub(super) selected: usize,
}

impl ActivePicker {
    pub(super) fn new_config(
        config_id: impl Into<String>,
        title: impl Into<String>,
        kind_label: impl Into<String>,
        options: Vec<PickerOption>,
    ) -> Self {
        let selected = options.iter().position(|o| o.is_current).unwrap_or(0);
        Self {
            kind: PickerKind::ConfigOption {
                config_id: config_id.into(),
                kind_label: kind_label.into(),
            },
            title: title.into(),
            options,
            selected,
        }
    }

    pub(super) fn new_mode(options: Vec<PickerOption>) -> Self {
        let selected = options.iter().position(|o| o.is_current).unwrap_or(0);
        Self {
            kind: PickerKind::Mode,
            title: tr("模式", "Mode").to_owned(),
            options,
            selected,
        }
    }

    pub(super) fn new_config_category(options: Vec<PickerOption>) -> Self {
        Self {
            kind: PickerKind::ConfigCategory,
            title: tr("配置项", "Config Options").to_owned(),
            options,
            selected: 0,
        }
    }

    pub(super) fn new_skills(options: Vec<PickerOption>) -> Self {
        Self {
            kind: PickerKind::Skill,
            title: tr("技能", "Skills").to_owned(),
            options,
            selected: 0,
        }
    }

    pub(super) fn new_login(options: Vec<PickerOption>) -> Self {
        Self {
            kind: PickerKind::Login,
            title: tr("登录方式", "Auth Method").to_owned(),
            options,
            selected: 0,
        }
    }

    pub(super) fn new_resume(options: Vec<PickerOption>) -> Self {
        let selected = options.iter().position(|o| o.is_current).unwrap_or(0);
        Self {
            kind: PickerKind::Resume,
            title: tr("恢复会话", "Resume Session").to_owned(),
            options,
            selected,
        }
    }

    pub(super) fn move_up(&mut self) {
        if !self.options.is_empty() {
            self.selected = (self.selected + self.options.len() - 1) % self.options.len();
        }
    }

    pub(super) fn move_down(&mut self) {
        if !self.options.is_empty() {
            self.selected = (self.selected + 1) % self.options.len();
        }
    }

    pub(super) fn visible_window(&self) -> (usize, usize) {
        scrolling_window(self.selected, self.options.len(), MAX_PICKER_ROWS)
    }

    /// 渲染内联键盘选择列表（保留原生回滚、按列宽截断防折行、支持长列表滚动窗口）。
    pub(super) fn redraw(&self, ui: &Arc<TerminalUI>) {
        let cols = terminal_cols();
        let row_budget = cols.saturating_sub(1);
        let total = self.options.len();
        let (start, end) = self.visible_window();

        let mut out = String::with_capacity(512);
        let head_meta = format!(" ({}/{total})", self.selected + 1);
        let _ = write!(
            out,
            "\x1b[?25l\r\x1b[J\x1b[1;36m◆ {}\x1b[0m\x1b[2m{}\x1b[0m",
            self.title,
            truncate_display_width(
                &head_meta,
                row_budget.saturating_sub(display_width(&self.title) + 2)
            )
        );

        let mut down_lines = 0usize;
        if start > 0 {
            down_lines += 1;
            let up_hint = truncate_display_width(
                &tr_fmt!("↑ 还有 {start} 项", "↑ {start} more"),
                row_budget.saturating_sub(2),
            );
            let _ = write!(out, "\n  \x1b[2m{up_hint}\x1b[0m");
        }

        for (idx, opt) in self.options.iter().enumerate().take(end).skip(start) {
            down_lines += 1;
            let cur_badge = if opt.is_current { " ●" } else { "" };
            let full_text = if opt.detail.is_empty() {
                format!("{}{cur_badge}", opt.label)
            } else {
                format!("{}{cur_badge}  {}", opt.label, opt.detail)
            };
            let full_text = sanitize_inline(&full_text);
            let fitted = truncate_display_width(&full_text, row_budget.saturating_sub(4));
            if idx == self.selected {
                let _ = write!(out, "\n  \x1b[1;36m▸ {fitted}\x1b[0m");
            } else if opt.is_current {
                let _ = write!(out, "\n    \x1b[32m{fitted}\x1b[0m");
            } else {
                let _ = write!(out, "\n    \x1b[2m{fitted}\x1b[0m");
            }
        }

        if end < total {
            down_lines += 1;
            let remain = total - end;
            let down_hint = truncate_display_width(
                &tr_fmt!("↓ 还有 {remain} 项", "↓ {remain} more"),
                row_budget.saturating_sub(2),
            );
            let _ = write!(out, "\n  \x1b[2m{down_hint}\x1b[0m");
        }

        down_lines += 1;
        out.push('\n');
        out.push_str(&TerminalUI::format_status_footer(
            "\x1b[36m",
            tr("● 选择", "● Select"),
            tr(
                " · ↑↓/j/k 选择 · Enter 确认 · Esc 取消",
                " · ↑↓/j/k select · Enter confirm · Esc cancel",
            ),
            cols,
        ));
        let _ = write!(out, "\x1b[{down_lines}A\r");
        ui.write_stdout(&out);
    }

    /// 确认当前选择；返回后续动作（完成、回填 Skill 提示词或打开二级选择器）。
    pub(super) fn confirm(
        self,
        ui: &Arc<TerminalUI>,
        bridge: &Arc<AcpBridge>,
        session_id: &str,
        ctx: &SessionContext,
    ) -> PickerConfirmOutcome {
        ui.write_stdout("\r\x1b[J\x1b[?25h");
        let chosen = self.options.get(self.selected);
        match self.kind {
            PickerKind::ConfigOption {
                config_id,
                kind_label,
            } => {
                if let Some(chosen) = chosen {
                    if chosen.is_current {
                        let shown = sanitize_inline(&chosen.label);
                        ui.print_line(&tr_fmt!(
                            "\x1b[2m{kind_label} 保持为 {shown}\x1b[0m",
                            "\x1b[2m{kind_label} unchanged: {shown}\x1b[0m"
                        ));
                    } else {
                        apply_acp_config_option(
                            ui,
                            bridge,
                            ctx,
                            session_id,
                            &config_id,
                            &kind_label,
                            &chosen.value,
                            Some(&chosen.label),
                        );
                    }
                }
                ui.emit_prompt();
                PickerConfirmOutcome::Done
            }
            PickerKind::Mode => {
                if let Some(chosen) = chosen {
                    if chosen.is_current {
                        let shown = sanitize_inline(&chosen.label);
                        let kind_label = tr("模式", "mode");
                        ui.print_line(&tr_fmt!(
                            "\x1b[2m{kind_label} 保持为 {shown}\x1b[0m",
                            "\x1b[2m{kind_label} unchanged: {shown}\x1b[0m"
                        ));
                    } else {
                        apply_acp_mode(ui, bridge, session_id, &chosen.value, Some(&chosen.label));
                    }
                }
                ui.emit_prompt();
                PickerConfirmOutcome::Done
            }
            PickerKind::ConfigCategory => {
                let Some(chosen) = chosen else {
                    ui.emit_prompt();
                    return PickerConfirmOutcome::Done;
                };
                let config_opts = ui.config_opts();
                let options = list_config_picker_options(&config_opts, &chosen.value);
                if options.is_empty() {
                    ui.print_line(&tr_fmt!(
                        "\x1b[2m配置项 {} 当前无可选值。\x1b[0m",
                        "\x1b[2mConfig option {} has no selectable values.\x1b[0m";
                        sanitize_inline(&chosen.label)
                    ));
                    ui.emit_prompt();
                    PickerConfirmOutcome::Done
                } else {
                    PickerConfirmOutcome::OpenPicker(ActivePicker::new_config(
                        chosen.value.clone(),
                        chosen.label.clone(),
                        chosen.label.clone(),
                        options,
                    ))
                }
            }
            PickerKind::Skill => {
                ui.emit_prompt();
                chosen
                    .map(|opt| format_skill_prefill(&opt.label, &opt.value))
                    .map_or(PickerConfirmOutcome::Done, PickerConfirmOutcome::Prefill)
            }
            PickerKind::Login => {
                if let Some(chosen) = chosen {
                    apply_acp_authenticate(ui, bridge, &chosen.value, &chosen.label);
                }
                ui.emit_prompt();
                PickerConfirmOutcome::Done
            }
            PickerKind::Resume => {
                if let Some(chosen) = chosen {
                    apply_restore_session(ui, bridge, ctx, &chosen.value);
                }
                ui.emit_prompt();
                PickerConfirmOutcome::Done
            }
        }
    }
}

pub(super) enum SlashOutcome {
    NotHandled,
    Handled,
    Forward(String),
    OpenPicker(ActivePicker),
    Prefill(String),
    Exit,
}

fn format_skill_prefill(name: &str, path: &str) -> String {
    tr_fmt!(
        "使用 skill {name} ({path}): ",
        "Use skill {name} ({path}): "
    )
}

/// 按当前 Agent ID 返回其用户级 `skills` 相对 `$HOME` 路径段。
fn user_skill_dir_for_agent(agent_id: &str) -> Option<&'static [&'static str]> {
    match agent_id.to_ascii_lowercase().as_str() {
        "dsh" | "deepseek" => Some(&[".dsh", "skills"]),
        "claude-acp" | "claude" => Some(&[".claude", "skills"]),
        "codex-acp" | "codex" => Some(&[".codex", "skills"]),
        "opencode" => Some(&[".config", "opencode", "skills"]),
        "gemini" => Some(&[".gemini", "skills"]),
        "goose" => Some(&[".config", "agents", "skills"]),
        "kiro" => Some(&[".kiro", "skills"]),
        "kimi" => Some(&[".kimi", "skills"]),
        "qwen" => Some(&[".qwen", "skills"]),
        "copilot" => Some(&[".copilot", "skills"]),
        _ => None,
    }
}

/// 轻量解析 `SKILL.md` 头部 YAML frontmatter 中的 `name` 与 `description`（仅读取前 4 KiB，零外部依赖）。
fn parse_skill_frontmatter(path: &Path) -> Option<(String, String)> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut buf = [0u8; 4096];
    let n = file.read(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf[..n]);
    let fallback_name = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("skill")
        .to_owned();
    let mut lines = text.trim_start_matches('\u{feff}').lines();
    if lines.next().map(str::trim) != Some("---") {
        return Some((fallback_name, String::new()));
    }
    let mut name = None;
    let mut desc = None;
    for line in lines {
        let trimmed = line.trim();
        if trimmed == "---" {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let val = v.trim().trim_matches('"').trim_matches('\'').trim();
            if val.is_empty() || val == "|" || val == ">" {
                continue;
            }
            match k.trim() {
                "name" if name.is_none() => name = Some(val.to_owned()),
                "description" if desc.is_none() => desc = Some(val.to_owned()),
                _ => {}
            }
        }
    }
    Some((name.unwrap_or(fallback_name), desc.unwrap_or_default()))
}

/// 扫描项目级与当前 Agent / 共享用户级目录下的 `*/SKILL.md`，返回按名称排序、去重后的选项列表。
fn discover_local_skills(cwd: &Path, agent_id: &str) -> Vec<PickerOption> {
    let mut dirs: Vec<(PathBuf, bool)> = vec![
        (cwd.join(".agents").join("skills"), true),
        (cwd.join(".dsh").join("skills"), true),
        (cwd.join(".claude").join("skills"), true),
        (cwd.join(".codex").join("skills"), true),
        (cwd.join(".opencode").join("skills"), true),
    ];
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        if let Some(parts) = user_skill_dir_for_agent(agent_id) {
            let mut p = home.clone();
            for seg in parts {
                p.push(seg);
            }
            dirs.push((p, false));
        }
        dirs.push((home.join(".agents").join("skills"), false));
    }

    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for (dir, is_project) in dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let skill_file = entry.path().join("SKILL.md");
            if !skill_file.is_file() {
                continue;
            }
            let Some((name, desc)) = parse_skill_frontmatter(&skill_file) else {
                continue;
            };
            let key = name.to_ascii_lowercase();
            if !seen.insert(key) {
                continue;
            }
            let display_path = if is_project {
                skill_file
                    .strip_prefix(cwd)
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| skill_file.to_string_lossy().into_owned())
            } else {
                crate::registry::shorten_home(&skill_file.to_string_lossy())
            };
            out.push(PickerOption {
                value: display_path,
                label: name,
                detail: desc,
                is_current: false,
            });
        }
    }
    out.sort_by_key(|a| a.label.to_ascii_lowercase());
    out
}

/// 统一执行 ACP `authenticate` 并输出双语结果（供 `/login` 与内联登录选择器共用）。
fn apply_acp_authenticate(
    ui: &Arc<TerminalUI>,
    bridge: &Arc<AcpBridge>,
    method_id: &str,
    label: &str,
) {
    match authenticate_acp(bridge, method_id) {
        Ok(()) => {
            let name = sanitize_inline(label);
            ui.print_line(&tr_fmt!(
                "\x1b[32m✓ 已完成认证：{name}\x1b[0m",
                "\x1b[32m✓ Authenticated via {name}\x1b[0m"
            ));
        }
        Err(err) => {
            ui.print_line(&format!("\x1b[31m✗ {}\x1b[0m", sanitize_inline(&err)));
        }
    }
}

/// 统一恢复历史 ACP 会话并重放本地记住的 `model` / `reasoning_effort` 等配置项。
fn apply_restore_session(
    ui: &Arc<TerminalUI>,
    bridge: &Arc<AcpBridge>,
    ctx: &SessionContext,
    target_sid: &str,
) {
    let cwd_str = ctx.cwd.to_string_lossy();
    let prev_sid = ui.current_session_id();
    // 提前切换 session_id 与清空旧命令，确保 `session/load` 期间回放的更新与动态命令不会被当作过期会话丢弃。
    ui.clear_remote_commands();
    ui.set_session_id(target_sid);
    match restore_session(bridge, target_sid, &cwd_str, ctx.tinc_mcp_bin.as_deref()) {
        Ok(mut init) => {
            ui.set_session_id(&init.session_id);
            let remembered = crate::store::load_session_config(&cwd_str, &ctx.agent_id, &init.session_id);
            if !remembered.is_empty() {
                restore_session_config(bridge, &init.session_id, &mut init.config_opts, &remembered);
            }
            ui.set_session_state(init.config_opts, init.modes);
            ui.reset_usage();
            ui.clear_last_prompt();
            let sid_short = sanitize_inline(&init.session_id);
            ui.print_line(&tr_fmt!(
                "\x1b[32m✓ 已恢复会话：{sid_short}\x1b[0m",
                "\x1b[32m✓ Resumed session: {sid_short}\x1b[0m"
            ));
        }
        Err(err) => {
            ui.set_session_id(&prev_sid);
            ui.print_line(&format!("\x1b[31m✗ {}\x1b[0m", sanitize_inline(&err)));
        }
    }
}

/// 统一应用 ACP 配置项变更、记忆选择、刷新底部微状态栏并输出结果（供 `/model`、`/thinking`、`/mode`、`/config` 与内联选择器共用）。
#[allow(clippy::too_many_arguments)]
fn apply_acp_config_option(
    ui: &Arc<TerminalUI>,
    bridge: &Arc<AcpBridge>,
    ctx: &SessionContext,
    session_id: &str,
    config_id: &str,
    kind_label: &str,
    value: &str,
    display_override: Option<&str>,
) {
    let mut config_opts = ui.config_opts();
    match set_acp_config_option(bridge, session_id, config_id, value, &mut config_opts) {
        Ok(()) => {
            ui.set_config_opts(config_opts);
            let cwd_str = ctx.cwd.to_string_lossy();
            crate::store::remember_session_config(
                &cwd_str,
                &ctx.agent_id,
                session_id,
                config_id,
                value,
            );
            let shown_raw = display_override
                .map(str::to_owned)
                .unwrap_or_else(|| ui.status_model_label());
            let shown = sanitize_inline(&shown_raw);
            ui.print_line(&format!("\x1b[32m✓ {kind_label} → {shown}\x1b[0m"));
        }
        Err(err) => ui.print_line(&format!("\x1b[31m✗ {}\x1b[0m", sanitize_inline(&err))),
    }
}

/// 应用 `session/set_mode` 变更并同步底部微状态栏。
fn apply_acp_mode(
    ui: &Arc<TerminalUI>,
    bridge: &Arc<AcpBridge>,
    session_id: &str,
    mode_id: &str,
    display_override: Option<&str>,
) {
    match set_acp_mode(bridge, session_id, mode_id) {
        Ok(()) => {
            ui.set_current_mode_id(mode_id);
            let shown_raw = display_override
                .map(str::to_owned)
                .or_else(|| ui.status_mode_label())
                .unwrap_or_else(|| mode_id.to_owned());
            let shown = sanitize_inline(&shown_raw);
            let kind_label = tr("模式", "mode");
            ui.print_line(&format!("\x1b[32m✓ {kind_label} → {shown}\x1b[0m"));
        }
        Err(err) => ui.print_line(&format!("\x1b[31m✗ {}\x1b[0m", sanitize_inline(&err))),
    }
}

/// 若有可选项则打开内联键盘选择器，否则输出空提示并重绘提示符。
fn open_picker_or_empty(
    ui: &Arc<TerminalUI>,
    config_id: impl Into<String>,
    title: impl Into<String>,
    kind_label: impl Into<String>,
    options: Vec<PickerOption>,
    empty_msg: &str,
) -> SlashOutcome {
    if options.is_empty() {
        ui.print_line(empty_msg);
        ui.emit_prompt();
        SlashOutcome::Handled
    } else {
        SlashOutcome::OpenPicker(ActivePicker::new_config(
            config_id, title, kind_label, options,
        ))
    }
}

fn find_config_meta_by_query(config_opts: &[Json], query: &str) -> Option<(String, String)> {
    let q = query.trim();
    config_opts.iter().find_map(|item| {
        let id = item.get("id").and_then(Json::as_str)?;
        let name = item
            .get("name")
            .and_then(Json::as_str)
            .map(|s| sanitize_inline(s.trim()))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| sanitize_inline(id));
        if id.eq_ignore_ascii_case(q) || name.eq_ignore_ascii_case(q) {
            Some((id.to_owned(), name))
        } else {
            None
        }
    })
}

fn echo_slash_cmd(ui: &Arc<TerminalUI>, trimmed: &str) {
    let safe = sanitize_inline(trimmed);
    ui.write_stdout(&format!("\r\x1b[J\x1b[1;36m❯\x1b[0m \x1b[2m{safe}\x1b[0m\n"));
}

/// 处理本地交互斜杠命令（`/new`、`/help`、`/?`、`/clear`、`/model`、`/thinking`、`/mode`、`/config`、`/skills`、`/approve`、`/quit`、`/exit`）与 `//` 远端透传。
pub(super) fn handle_slash_command(
    text: &str,
    ui: &Arc<TerminalUI>,
    bridge: &Arc<AcpBridge>,
    ctx: &SessionContext,
) -> SlashOutcome {
    let trimmed = text.trim();
    if !trimmed.starts_with('/') {
        return SlashOutcome::NotHandled;
    }
    if let Some(rest) = trimmed.strip_prefix("//")
        && rest
            .chars()
            .next()
            .is_some_and(|c| !c.is_whitespace() && c != '/')
    {
        return SlashOutcome::Forward(format!("/{rest}"));
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let cmd = parts.next().unwrap_or("");
    let arg = parts.next().map(str::trim).unwrap_or("");
    let session_id = ui.current_session_id();

    match cmd.to_ascii_lowercase().as_str() {
        "/quit" | "/exit" if arg.is_empty() => {
            ui.write_stdout("\r\x1b[J\n");
            SlashOutcome::Exit
        }
        "/new" if arg.is_empty() => {
            echo_slash_cmd(ui, trimmed);
            let cwd_str = ctx.cwd.to_string_lossy();
            ui.clear_remote_commands();
            match create_session(bridge, &cwd_str, ctx.tinc_mcp_bin.as_deref()) {
                Ok(init) => {
                    ui.set_session_id(&init.session_id);
                    // 自动审批只作用于原 ACP 会话，切换/重置会话时恢复逐次确认。
                    ui.set_skip_permissions(false);
                    ui.set_session_state(init.config_opts, init.modes);
                    ui.reset_usage();
                    ui.clear_last_prompt();
                    ui.emit_title(&ctx.default_title);
                    ui.write_stdout("\x1b[2J\x1b[H");
                    ui.emit_session_header(&ctx.cwd, false);
                    ui.print_line(tr(
                        "\x1b[32m✓ 已开启新会话\x1b[0m",
                        "\x1b[32m✓ Started a new session\x1b[0m",
                    ));
                }
                Err(err) => {
                    ui.print_line(&format!("\x1b[31m✗ {}\x1b[0m", sanitize_inline(&err)));
                }
            }
            ui.emit_prompt();
            SlashOutcome::Handled
        }
        "/resume" => {
            echo_slash_cmd(ui, trimmed);
            if !arg.is_empty() {
                apply_restore_session(ui, bridge, ctx, arg);
                ui.emit_prompt();
                return SlashOutcome::Handled;
            }
            let cwd_str = ctx.cwd.to_string_lossy();
            match list_sessions(bridge, &cwd_str) {
                Ok((sessions, _)) if sessions.is_empty() => {
                    ui.print_line(tr(
                        "\x1b[2m当前目录暂无可恢复的历史 ACP 会话。\x1b[0m",
                        "\x1b[2mNo previous ACP sessions found for this directory.\x1b[0m",
                    ));
                    ui.emit_prompt();
                    SlashOutcome::Handled
                }
                Ok((sessions, _)) => {
                    let options = sessions
                        .into_iter()
                        .map(|s| {
                            let detail = if s.updated_at.is_empty() {
                                s.id.clone()
                            } else {
                                format!("{} · {}", s.updated_at, s.id)
                            };
                            let is_current = !session_id.is_empty() && s.id == session_id;
                            PickerOption {
                                value: s.id,
                                label: s.title,
                                detail,
                                is_current,
                            }
                        })
                        .collect();
                    SlashOutcome::OpenPicker(ActivePicker::new_resume(options))
                }
                Err(err) => {
                    ui.print_line(&format!("\x1b[31m✗ {}\x1b[0m", sanitize_inline(&err)));
                    ui.emit_prompt();
                    SlashOutcome::Handled
                }
            }
        }
        "/skills" => {
            echo_slash_cmd(ui, trimmed);
            let skills = discover_local_skills(&ctx.cwd, &ctx.agent_id);
            if skills.is_empty() {
                ui.print_line(tr(
                    "\x1b[2m未在当前项目或用户目录找到任何 SKILL.md。\x1b[0m",
                    "\x1b[2mNo SKILL.md found in this project or user directory.\x1b[0m",
                ));
                ui.emit_prompt();
                return SlashOutcome::Handled;
            }
            if arg.is_empty() {
                return SlashOutcome::OpenPicker(ActivePicker::new_skills(skills));
            }
            let q = arg.to_ascii_lowercase();
            let found = skills
                .iter()
                .find(|s| s.label.eq_ignore_ascii_case(arg))
                .or_else(|| {
                    skills
                        .iter()
                        .find(|s| s.label.to_ascii_lowercase().starts_with(&q))
                });
            if let Some(opt) = found {
                ui.emit_prompt();
                return SlashOutcome::Prefill(format_skill_prefill(&opt.label, &opt.value));
            }
            ui.print_line(&tr_fmt!(
                "\x1b[31m✗ 未找到 Skill: {}\x1b[0m",
                "\x1b[31m✗ Skill not found: {}\x1b[0m";
                sanitize_inline(arg)
            ));
            ui.emit_prompt();
            SlashOutcome::Handled
        }
        "/approve" => {
            echo_slash_cmd(ui, trimmed);
            let next = match arg.to_ascii_lowercase().as_str() {
                "" => Some(!ui.skip_permissions()),
                "on" | "true" | "1" | "yes" => Some(true),
                "off" | "false" | "0" | "no" => Some(false),
                _ => None,
            };
            match next {
                Some(enabled) => {
                    ui.set_skip_permissions(enabled);
                    crate::store::remember_auto_approve(
                        &ctx.cwd.to_string_lossy(),
                        &ctx.agent_id,
                        enabled,
                    );
                    if enabled {
                        ui.print_line(tr(
                            "\x1b[32m✓ 自动审批已开启（本会话免确认）\x1b[0m",
                            "\x1b[32m✓ Auto-approve enabled for this session\x1b[0m",
                        ));
                    } else {
                        ui.print_line(tr(
                            "\x1b[2m✓ 自动审批已关闭（工具调用恢复逐次确认）\x1b[0m",
                            "\x1b[2m✓ Auto-approve disabled (confirm each tool call)\x1b[0m",
                        ));
                    }
                }
                None => ui.print_line(tr(
                    "\x1b[31m✗ 用法: /approve [on|off]\x1b[0m",
                    "\x1b[31m✗ Usage: /approve [on|off]\x1b[0m",
                )),
            }
            ui.emit_prompt();
            SlashOutcome::Handled
        }
        "/thought" => {
            echo_slash_cmd(ui, trimmed);
            let next = match arg.to_ascii_lowercase().as_str() {
                "" => Some(!ui.full_thought()),
                "full" | "on" | "true" | "1" => Some(true),
                "compact" | "single" | "off" | "false" | "0" => Some(false),
                _ => None,
            };
            match next {
                Some(full) => {
                    ui.set_full_thought(full);
                    if full {
                        ui.print_line(tr(
                            "\x1b[32m✓ 思考过程：完整输出\x1b[0m",
                            "\x1b[32m✓ Thought display: full\x1b[0m",
                        ));
                    } else {
                        ui.print_line(tr(
                            "\x1b[2m✓ 思考过程：底部单行\x1b[0m",
                            "\x1b[2m✓ Thought display: compact\x1b[0m",
                        ));
                    }
                }
                None => ui.print_line(tr(
                    "\x1b[31m✗ 用法: /thought [full|compact]\x1b[0m",
                    "\x1b[31m✗ Usage: /thought [full|compact]\x1b[0m",
                )),
            }
            ui.emit_prompt();
            SlashOutcome::Handled
        }
        "/retry" if arg.is_empty() => {
            echo_slash_cmd(ui, trimmed);
            if let Some(prev) = ui.last_prompt() {
                return SlashOutcome::Forward(prev);
            }
            ui.print_line(tr(
                "\x1b[2m暂无可重试的上一条提示。\x1b[0m",
                "\x1b[2mNo previous prompt to retry.\x1b[0m",
            ));
            ui.emit_prompt();
            SlashOutcome::Handled
        }
        "/login" => {
            echo_slash_cmd(ui, trimmed);
            let methods = ui.auth_methods();
            if methods.is_empty() {
                ui.print_line(tr(
                    "\x1b[2m当前 ACP Agent 未声明可用认证方式。\x1b[0m",
                    "\x1b[2mThis ACP agent advertised no authentication methods.\x1b[0m",
                ));
                ui.emit_prompt();
                return SlashOutcome::Handled;
            }
            if !arg.is_empty() {
                let target = methods.iter().find(|m| {
                    m.id.eq_ignore_ascii_case(arg) || m.name.eq_ignore_ascii_case(arg)
                });
                match target {
                    Some(m) => apply_acp_authenticate(ui, bridge, &m.id, &m.name),
                    None => ui.print_line(&tr_fmt!(
                        "\x1b[31m✗ 未找到认证方式：{arg}\x1b[0m",
                        "\x1b[31m✗ Unknown auth method: {arg}\x1b[0m"
                    )),
                }
                ui.emit_prompt();
                return SlashOutcome::Handled;
            }
            if methods.len() == 1 {
                let m = &methods[0];
                apply_acp_authenticate(ui, bridge, &m.id, &m.name);
                ui.emit_prompt();
                return SlashOutcome::Handled;
            }
            let options = methods
                .into_iter()
                .map(|m| PickerOption {
                    value: m.id,
                    label: m.name,
                    detail: m.description,
                    is_current: false,
                })
                .collect();
            SlashOutcome::OpenPicker(ActivePicker::new_login(options))
        }
        "/debug" => {
            echo_slash_cmd(ui, trimmed);
            let limit = if arg.is_empty() {
                20
            } else {
                arg.parse::<usize>().unwrap_or(20).clamp(1, 200)
            };
            let logs = bridge.recent_rpc_logs(limit);
            if logs.is_empty() {
                ui.print_line(tr(
                    "\x1b[2m暂无 RPC 诊断日志。\x1b[0m",
                    "\x1b[2mNo RPC diagnostic logs yet.\x1b[0m",
                ));
            } else {
                let mut out = String::new();
                for line in logs {
                    let _ = writeln!(out, "\x1b[2m{line}\x1b[0m");
                }
                ui.print_line(out.trim_end_matches('\n'));
            }
            ui.emit_prompt();
            SlashOutcome::Handled
        }
        "/help" | "/?" => {
            echo_slash_cmd(ui, trimmed);
            let mut help = String::from(tr(
                "\x1b[1;36m命令:\x1b[0m\n",
                "\x1b[1;36mCommands:\x1b[0m\n",
            ));
            for item in SLASH_COMMANDS {
                let _ = writeln!(help, "  {:<18} {}", item.cmd, item.desc());
            }
            let remote = ui.remote_commands();
            if !remote.is_empty() {
                help.push_str(tr(
                    "\x1b[1;36mACP 命令:\x1b[0m\n",
                    "\x1b[1;36mACP Commands:\x1b[0m\n",
                ));
                for rc in &remote {
                    let (_, label, desc) = format_remote_slash_entry(rc);
                    let _ = writeln!(help, "  {label:<18} {desc}");
                }
            }
            help.push_str(tr(
                "\x1b[1;36m快捷键:\x1b[0m\n  \
                 //cmd 强制透传给远端 Agent   !cmd 本地执行   @path Tab 路径补全   Shift/Opt+Enter 或行尾 \\ 换行\n  \
                 ←/→  Ctrl-A/E  Alt-←/→  ↑/↓ 历史/菜单  Ctrl-W/K/U  Ctrl-C 取消  权限 [y/a/n]",
                "\x1b[1;36mShortcuts:\x1b[0m\n  \
                 //cmd forward to remote Agent   !cmd local shell   @path Tab path completion   Shift/Opt+Enter or trailing \\ newline\n  \
                 ←/→  Ctrl-A/E  Alt-←/→  ↑/↓ history/menu  Ctrl-W/K/U  Ctrl-C cancel  approve [y/a/n]",
            ));
            ui.print_line(&help);
            ui.emit_prompt();
            SlashOutcome::Handled
        }
        "/clear" => {
            ui.write_stdout("\x1b[2J\x1b[H");
            ui.emit_prompt();
            SlashOutcome::Handled
        }
        "/model" => {
            echo_slash_cmd(ui, trimmed);
            let config_opts = ui.config_opts();
            if arg.is_empty() {
                return open_picker_or_empty(
                    ui,
                    "model",
                    tr("模型", "Model"),
                    tr("模型", "model"),
                    list_model_picker_options(&config_opts),
                    tr(
                        "当前 ACP 会话未提供可切换的模型。",
                        "No selectable models advertised by ACP session.",
                    ),
                );
            }
            match resolve_model_value(&config_opts, arg) {
                Ok(val) => apply_acp_config_option(
                    ui,
                    bridge,
                    ctx,
                    &session_id,
                    "model",
                    tr("模型", "model"),
                    &val,
                    None,
                ),
                Err(err) => {
                    ui.print_line(&format!("\x1b[31m✗ {}\x1b[0m", sanitize_inline(&err)));
                }
            }
            ui.emit_prompt();
            SlashOutcome::Handled
        }
        "/thinking" => {
            echo_slash_cmd(ui, trimmed);
            let config_opts = ui.config_opts();
            if arg.is_empty() {
                return open_picker_or_empty(
                    ui,
                    "reasoning_effort",
                    tr("思考强度", "Thinking"),
                    tr("思考强度", "thinking"),
                    list_effort_picker_options(&config_opts),
                    tr(
                        "当前模型未暴露思考强度（reasoning_effort）选项。",
                        "Active model does not expose reasoning_effort.",
                    ),
                );
            }
            match resolve_effort_value(&config_opts, arg) {
                Ok(val) => apply_acp_config_option(
                    ui,
                    bridge,
                    ctx,
                    &session_id,
                    "reasoning_effort",
                    tr("思考强度", "thinking"),
                    &val,
                    Some(&val),
                ),
                Err(err) => {
                    ui.print_line(&format!("\x1b[31m✗ {}\x1b[0m", sanitize_inline(&err)));
                }
            }
            ui.emit_prompt();
            SlashOutcome::Handled
        }
        "/mode" => {
            echo_slash_cmd(ui, trimmed);
            let config_opts = ui.config_opts();
            let empty_msg = tr(
                "当前 ACP 会话未提供可切换的模式。",
                "No selectable modes advertised by ACP session.",
            );
            let mode_cfg = find_mode_config_id(&config_opts).and_then(|id| {
                let opts = list_config_picker_options(&config_opts, &id);
                (!opts.is_empty()).then_some((id, opts))
            });
            if let Some((mode_cfg_id, options)) = mode_cfg {
                if arg.is_empty() {
                    return open_picker_or_empty(
                        ui,
                        mode_cfg_id,
                        tr("模式", "Mode"),
                        tr("模式", "mode"),
                        options,
                        empty_msg,
                    );
                }
                match resolve_picker_option(&options, arg) {
                    Ok(opt) => apply_acp_config_option(
                        ui,
                        bridge,
                        ctx,
                        &session_id,
                        &mode_cfg_id,
                        tr("模式", "mode"),
                        &opt.value,
                        Some(&opt.label),
                    ),
                    Err(err) => {
                        ui.print_line(&format!("\x1b[31m✗ {}\x1b[0m", sanitize_inline(&err)));
                    }
                }
            } else {
                let modes = ui.session_modes();
                let options = modes.picker_options();
                if arg.is_empty() {
                    if options.is_empty() {
                        ui.print_line(empty_msg);
                        ui.emit_prompt();
                        return SlashOutcome::Handled;
                    }
                    return SlashOutcome::OpenPicker(ActivePicker::new_mode(options));
                }
                match resolve_picker_option(&options, arg) {
                    Ok(opt) => {
                        apply_acp_mode(ui, bridge, &session_id, &opt.value, Some(&opt.label));
                    }
                    Err(err) => {
                        ui.print_line(&format!("\x1b[31m✗ {}\x1b[0m", sanitize_inline(&err)));
                    }
                }
            }
            ui.emit_prompt();
            SlashOutcome::Handled
        }
        "/config" => {
            echo_slash_cmd(ui, trimmed);
            let config_opts = ui.config_opts();
            let mut cfg_parts = arg.splitn(2, char::is_whitespace);
            let sub_id = cfg_parts.next().unwrap_or("").trim();
            let sub_val = cfg_parts.next().map(str::trim).unwrap_or("");
            if sub_id.is_empty() {
                let extras = list_extra_config_options(&config_opts);
                match extras.as_slice() {
                    [] => {
                        ui.print_line(tr(
                            "\x1b[2m当前 ACP 会话没有额外配置项（请使用 /model、/thinking 或 /mode）。\x1b[0m",
                            "\x1b[2mNo extra ACP config options (use /model, /thinking, or /mode).\x1b[0m",
                        ));
                        ui.emit_prompt();
                        return SlashOutcome::Handled;
                    }
                    [single] => {
                        let options = list_config_picker_options(&config_opts, &single.id);
                        return open_picker_or_empty(
                            ui,
                            single.id.clone(),
                            single.name.clone(),
                            single.name.clone(),
                            options,
                            tr(
                                "该配置项当前无可选值。",
                                "This config option has no selectable values.",
                            ),
                        );
                    }
                    many => {
                        let options = many
                            .iter()
                            .map(|meta| PickerOption {
                                value: meta.id.clone(),
                                label: meta.name.clone(),
                                detail: meta.current_label.clone(),
                                is_current: false,
                            })
                            .collect();
                        return SlashOutcome::OpenPicker(ActivePicker::new_config_category(
                            options,
                        ));
                    }
                }
            }
            let Some((item_id, item_name)) = find_config_meta_by_query(&config_opts, sub_id) else {
                let avail: Vec<String> = list_extra_config_options(&config_opts)
                    .into_iter()
                    .map(|m| sanitize_inline(&m.id))
                    .collect();
                if avail.is_empty() {
                    ui.print_line(&tr_fmt!(
                        "\x1b[31m✗ 未知配置项: {}\x1b[0m",
                        "\x1b[31m✗ Unknown config option: {}\x1b[0m";
                        sanitize_inline(sub_id)
                    ));
                } else {
                    ui.print_line(&tr_fmt!(
                        "\x1b[31m✗ 未知配置项: {}（可选: {}）\x1b[0m",
                        "\x1b[31m✗ Unknown config option: {} (available: {})\x1b[0m";
                        sanitize_inline(sub_id),
                        avail.join(", ")
                    ));
                }
                ui.emit_prompt();
                return SlashOutcome::Handled;
            };
            if sub_val.is_empty() {
                let options = list_config_picker_options(&config_opts, &item_id);
                return open_picker_or_empty(
                    ui,
                    item_id,
                    item_name.clone(),
                    item_name,
                    options,
                    tr(
                        "该配置项当前无可选值。",
                        "This config option has no selectable values.",
                    ),
                );
            }
            match resolve_config_option(&config_opts, &item_id, sub_val) {
                Ok(opt) => apply_acp_config_option(
                    ui,
                    bridge,
                    ctx,
                    &session_id,
                    &item_id,
                    &item_name,
                    &opt.value,
                    Some(&opt.label),
                ),
                Err(err) => {
                    ui.print_line(&format!("\x1b[31m✗ {}\x1b[0m", sanitize_inline(&err)));
                }
            }
            ui.emit_prompt();
            SlashOutcome::Handled
        }
        _ => SlashOutcome::NotHandled,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_slash_commands_matches_prefixes_and_ignores_args() {
        assert_eq!(filter_slash_commands("/", &[]).len(), SLASH_COMMANDS.len());
        let m = filter_slash_commands("/m", &[]);
        assert_eq!(m.len(), 2);
        assert_eq!(m[0].insert, "/model ");
        assert_eq!(m[1].insert, "/mode ");
        let t = filter_slash_commands("/t", &[]);
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].insert, "/thinking ");
        assert_eq!(t[1].insert, "/thought ");
        assert!(filter_slash_commands("/model deepseek", &[]).is_empty());
        assert!(filter_slash_commands("hello", &[]).is_empty());

        let remote = vec![
            RemoteSlashCommand {
                name: "review".to_owned(),
                desc: "Code review".to_owned(),
                input_hint: Some("target".to_owned()),
            },
            RemoteSlashCommand {
                name: "plugins".to_owned(),
                desc: "Manage plugins".to_owned(),
                input_hint: None,
            },
            RemoteSlashCommand {
                name: "clear".to_owned(),
                desc: "Duplicate built-in".to_owned(),
                input_hint: None,
            },
        ];
        let all = filter_slash_commands("/", &remote);
        assert_eq!(all.len(), SLASH_COMMANDS.len() + 3);
        let rv = filter_slash_commands("/re", &remote);
        assert_eq!(rv.len(), 3);
        assert_eq!(rv[0].insert, "/resume ");
        assert_eq!(rv[1].insert, "/retry");
        assert_eq!(rv[2].cmd, "/review <target>");
        assert_eq!(rv[2].insert, "/review ");
        let pl = filter_slash_commands("/pl", &remote);
        assert_eq!(pl.len(), 1);
        assert_eq!(pl[0].cmd, "/plugins");
        assert_eq!(pl[0].insert, "/plugins");
        let col = filter_slash_commands("//", &remote);
        assert_eq!(col.len(), 1);
        assert_eq!(col[0].cmd, "//clear");
        assert_eq!(col[0].insert, "//clear");
        assert!(col[0].desc.starts_with("[ACP] "));
        let col_c = filter_slash_commands("//c", &remote);
        assert_eq!(col_c.len(), 1);
        assert_eq!(col_c[0].insert, "//clear");
    }

    #[test]
    fn handle_slash_command_forwards_double_slash_escape() {
        let ui = Arc::new(TerminalUI::new("dsh".to_owned(), false, false, true, false).expect("ui"));
        let bridge = Arc::new(AcpBridge::dummy_for_test());
        let ctx = SessionContext {
            agent_id: "dsh".to_owned(),
            cwd: PathBuf::from("."),
            default_title: "dsh".to_owned(),
            tinc_mcp_bin: None,
        };
        assert!(matches!(
            handle_slash_command("//clear", &ui, &bridge, &ctx),
            SlashOutcome::Forward(ref s) if s == "/clear"
        ));
        assert!(matches!(
            handle_slash_command("//compact now", &ui, &bridge, &ctx),
            SlashOutcome::Forward(ref s) if s == "/compact now"
        ));
        assert!(matches!(
            handle_slash_command("// explain this", &ui, &bridge, &ctx),
            SlashOutcome::NotHandled
        ));
        assert!(matches!(
            handle_slash_command("/// doc", &ui, &bridge, &ctx),
            SlashOutcome::NotHandled
        ));
    }

    #[test]
    fn discover_local_skills_parses_frontmatter_and_deduplicates_project_first() {
        let dir = std::env::temp_dir().join(format!("acp-tty-skills-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let s1 = dir.join(".agents/skills/demo");
        std::fs::create_dir_all(&s1).expect("mkdir s1");
        std::fs::write(
            s1.join("SKILL.md"),
            "---\nname: demo-skill\ndescription: \"Project demo skill\"\n---\n# Body\n",
        )
        .expect("write s1");

        let found = discover_local_skills(&dir, "dsh");
        let demo = found
            .iter()
            .find(|s| s.label == "demo-skill")
            .expect("should find project skill");
        assert_eq!(demo.detail, "Project demo skill");
        assert_eq!(demo.value, ".agents/skills/demo/SKILL.md");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn active_picker_wraps_navigation_and_scrolls_long_option_lists() {
        let options: Vec<PickerOption> = (0..12)
            .map(|i| PickerOption {
                value: format!("m{i}"),
                label: format!("provider/model-{i}"),
                detail: String::new(),
                is_current: i == 5,
            })
            .collect();
        let mut picker = ActivePicker::new_config("model", "Model", "model", options);
        assert_eq!(picker.selected, 5);
        assert_eq!(picker.visible_window(), (1, 9));

        picker.move_down();
        assert_eq!(picker.selected, 6);
        picker.selected = 0;
        picker.move_up();
        assert_eq!(picker.selected, 11);
        assert_eq!(picker.visible_window(), (4, 12));
        picker.move_down();
        assert_eq!(picker.selected, 0);
        assert_eq!(picker.visible_window(), (0, 8));
    }

    #[test]
    fn retry_debug_login_and_thought_commands_are_registered_locally() {
        for name in ["/resume", "/thought", "/retry", "/login", "/debug"] {
            assert!(
                SLASH_COMMANDS.iter().any(|item| item.insert.trim() == name),
                "missing local slash command {name}"
            );
        }
    }
}
