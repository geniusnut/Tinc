//! 设置页「集成」页面与各项外部集成行（Agent、MCP、本地保活、默认终端、Shell 与启动目录）。

use super::*;

/// 绘制集成设置页：Shell 集成、本地后台保活守护进程，以及 macOS 下的系统集成。
pub(super) fn draw_integration_page(
    app: &mut App,
    frame: &mut Frame<'_>,
    clip: Rect,
    x: f32,
    w: f32,
    y: f32,
) -> f32 {
    let palette = std::sync::Arc::clone(&app.theme_state.palette);
    let p = &*palette;

    // 1. Shell 分组。
    let y = if let Some(shell) = Page::Integration.section_containing(SettingKey::Prompt) {
        draw_setting_group(
            app,
            frame,
            GroupLayout::new(clip, x, w, y),
            shell.title.get(),
            shell.items,
        )
    } else {
        y
    };

    // 2. 会话保活分组：本地后台保活 3 段式选择（关闭 / 仅活跃 / 全部）+ 内置守护进程实时状态与清理按钮。
    let y = if let Some(keep_alive) =
        Page::Integration.section_containing(SettingKey::LocalKeepAlive)
    {
        let keep_alive_key = SettingKey::LocalKeepAlive;
        let y = y + SETTINGS_GROUP_GAP;
        let y = draw_heading(app, frame, x, y, w, keep_alive.title.get(), clip);
        let keep_alive_h = setting_row_height(keep_alive_key);
        let keep_alive_group = Rect::new(x, y, w, keep_alive_h + SETTINGS_ROW);
        frame.rect_clipped(keep_alive_group, RADIUS_CARD, p.group_bg, clip);

        let mut ry = y;
        let r_keep_alive = Rect::new(x, ry, w, keep_alive_h);
        draw_setting_row(app, frame, r_keep_alive, keep_alive_key, clip);
        ry += keep_alive_h;

        draw_separator(frame, p, x, ry, w, clip);
        let r_daemon = Rect::new(x, ry, w, SETTINGS_ROW);
        draw_pty_daemon_status_row(app, frame, r_daemon, clip);
        keep_alive_group.bottom()
    } else {
        y
    };

    // 3. MCP 与 Skill 分组（内置 MCP Server 与跨工具统一标准 Agent Skill）。
    let y = y + SETTINGS_GROUP_GAP;
    let y = draw_heading(app, frame, x, y, w, tr("MCP 与 Skill", "MCP & Skill"), clip);
    let mcp_group = Rect::new(x, y, w, SETTINGS_ROW * 2.0);
    frame.rect_clipped(mcp_group, RADIUS_CARD, p.group_bg, clip);
    let r_mcp = Rect::new(x, y, w, SETTINGS_ROW);
    draw_mcp_server_row(app, frame, r_mcp, clip);
    draw_separator(frame, p, x, r_mcp.bottom(), w, clip);
    let r_skill = Rect::new(x, r_mcp.bottom(), w, SETTINGS_ROW);
    draw_agent_skill_row(app, frame, r_skill, clip);
    let y = mcp_group.bottom();

    // 4. macOS 系统分组（设为默认终端与 `/usr/local/bin/tinc` 命令行入口）。
    #[cfg(target_os = "macos")]
    let y = {
        let y = y + SETTINGS_GROUP_GAP;
        let y = draw_heading(app, frame, x, y, w, tr("系统", "System"), clip);
        let g = Rect::new(x, y, w, SETTINGS_ROW * 2.0);
        frame.rect_clipped(g, RADIUS_CARD, p.group_bg, clip);
        let r0 = Rect::new(x, y, w, SETTINGS_ROW);
        draw_default_terminal_row(app, frame, r0, clip);
        draw_separator(frame, p, x, r0.bottom(), w, clip);
        let r1 = Rect::new(x, r0.bottom(), w, SETTINGS_ROW);
        draw_shell_command_row(app, frame, r1, clip);
        g.bottom()
    };

    y
}

/// 复用三档单行分段设置行渲染（标题与三档控件同行，下方全宽动态说明文案；零堆分配）。
#[allow(clippy::too_many_arguments)]
fn draw_three_segment_row<T: Copy + PartialEq>(
    app: &mut App,
    frame: &mut Frame<'_>,
    row: Rect,
    label: &str,
    key: SettingKey,
    current: T,
    choices: [(T, &str); 3],
    hit_for: impl Fn(T) -> Hit,
    clip: Rect,
) {
    let palette = std::sync::Arc::clone(&app.theme_state.palette);
    let p = &*palette;
    let x = row.x + SETTINGS_INSET;
    let content_w = (row.w - SETTINGS_INSET * 2.0).max(0.0);
    let top_rect = Rect::new(row.x, row.y + 4.0, row.w, SETTINGS_CONTROL_H);
    let enabled = setting_enabled(app, Some(key));
    let track_x = draw_segment_track(
        app,
        frame,
        row.right() - SETTINGS_INSET,
        top_rect.y,
        clip,
        current,
        &choices,
        Some(key),
        enabled,
        hit_for,
    );
    let reset_hit = (enabled && is_changed(&app.config, &app.prefs_state.prefs, key))
        .then_some(Hit::Reset(key));
    draw_row_label(
        app,
        frame,
        top_rect,
        clip,
        track_x,
        RowLabel {
            title: label,
            desc: None,
            reset_hit,
            enabled,
        },
    );

    if let Some(desc) = setting_desc_for(app, key) {
        let desc_rect = Rect::new(row.x, top_rect.bottom() + 1.0, row.w, 18.0);
        if content_w > 8.0 {
            let shown = truncate_end(frame, &desc, app.theme_state.fonts.ui_small, content_w);
            ui_text_small(frame, app, x, desc_rect, &shown, p.text_muted, clip);
        }
    }
}

/// 绘制「本地后台保活」三档单行分段设置行。
pub(super) fn draw_local_keep_alive_row(
    app: &mut App,
    frame: &mut Frame<'_>,
    row: Rect,
    label: &str,
    clip: Rect,
) {
    if !rect_visible_in(row, clip)
        || (app.is_partial_frame() && !frame.damaged(row))
    {
        return;
    }
    let current = app.prefs_state.prefs.local_keep_alive;
    draw_three_segment_row(
        app,
        frame,
        row,
        label,
        SettingKey::LocalKeepAlive,
        current,
        [
            (LocalKeepAlive::Off, tr("关闭", "Off")),
            (LocalKeepAlive::BusyOnly, tr("仅活跃", "Active Only")),
            (LocalKeepAlive::All, tr("全部", "All")),
        ],
        Hit::LocalKeepAlive,
        clip,
    );
}

/// 绘制内置本地保活守护进程（`tinc pty-daemon`）实时状态与「清理后台会话」按钮（复用 `scratch_text` 零堆分配）。
pub(super) fn draw_pty_daemon_status_row(
    app: &mut App,
    frame: &mut Frame<'_>,
    row: Rect,
    clip: Rect,
) {
    if !rect_visible_in(row, clip)
        || (app.is_partial_frame() && !frame.damaged(row))
    {
        return;
    }
    use std::fmt::Write as _;

    let palette = std::sync::Arc::clone(&app.theme_state.palette);
    let p = &*palette;
    let busy = app.settings.pty_daemon_pruning;
    let status = app.settings.pty_daemon_status;

    let end = ui_text(
        frame,
        app,
        row.x + SETTINGS_INSET,
        row,
        tr("本地保活守护进程", "Local Keep-Alive Daemon"),
        p.text,
        clip,
    );

    let mut hint_buf = std::mem::take(&mut *app.runtime_caches.render_cache.scratch.text.borrow_mut());
    hint_buf.clear();
    let hint_color = if busy {
        hint_buf.push_str(tr("正在清理后台会话…", "Pruning detached sessions…"));
        p.accent
    } else if let Some((msg, is_err)) = &app.settings.pty_daemon_notice {
        hint_buf.push_str(msg);
        if *is_err { p.error } else { p.accent }
    } else if let Some(info) = status {
        if crate::i18n::is_en() {
            let noun = if info.total_sessions == 1 {
                "session"
            } else {
                "sessions"
            };
            if info.detached_sessions > 0 {
                let _ = write!(
                    hint_buf,
                    "Running · {} {noun} ({} detached)",
                    info.total_sessions, info.detached_sessions
                );
            } else {
                let _ = write!(hint_buf, "Running · {} {noun}", info.total_sessions);
            }
        } else if info.detached_sessions > 0 {
            let _ = write!(
                hint_buf,
                "运行中 · {} 个会话（{} 个后台）",
                info.total_sessions, info.detached_sessions
            );
        } else {
            let _ = write!(hint_buf, "运行中 · {} 个会话", info.total_sessions);
        }
        p.text_dim
    } else {
        hint_buf.push_str(tr("未运行", "Not running"));
        p.text_dim
    };

    let btn_label = if busy {
        tr("清理中…", "Pruning…")
    } else {
        tr("清理后台会话", "Prune Detached")
    };
    let clickable = !busy && status.is_some();
    draw_action_row_tail(
        app,
        frame,
        row,
        end,
        ActionRowTail {
            hint: &hint_buf,
            hint_color,
            btn_label,
            hit: Hit::PrunePtyDaemon,
            primary: false,
            clickable,
        },
        clip,
    );
    *app.runtime_caches.render_cache.scratch.text.borrow_mut() = hint_buf;
}

#[cfg(target_os = "macos")]
pub(super) fn draw_default_terminal_row(app: &mut App, frame: &mut Frame<'_>, row: Rect, clip: Rect) {
    if !rect_visible_in(row, clip)
        || (app.is_partial_frame() && !frame.damaged(row))
    {
        return;
    }
    let palette = std::sync::Arc::clone(&app.theme_state.palette);
    let p = &*palette;
    let is_default = app.settings.default_terminal;
    let end = ui_text(frame, app, row.x + SETTINGS_INSET, row, tr("默认终端", "Default Terminal"), p.text, clip);
    let hint = if is_default {
        tr("当前为默认（.command / ssh://）", "Currently default (.command / ssh://)")
    } else {
        tr("接管 .command、可执行文件与 ssh://", "Handle .command, executables, and ssh://")
    };
    let toggling = app.settings.toggling_default_terminal;
    let btn_label = if is_default {
        tr("恢复系统终端", "Restore Terminal.app")
    } else {
        tr("设为默认终端", "Set as Default")
    };
    draw_action_row_tail(
        app,
        frame,
        row,
        end,
        ActionRowTail {
            hint,
            hint_color: p.text_dim,
            btn_label,
            hit: Hit::ToggleDefaultTerminal,
            primary: !toggling && !is_default,
            clickable: !toggling,
        },
        clip,
    );
}

#[cfg(target_os = "macos")]
pub(super) fn draw_shell_command_row(app: &mut App, frame: &mut Frame<'_>, row: Rect, clip: Rect) {
    if !rect_visible_in(row, clip)
        || (app.is_partial_frame() && !frame.damaged(row))
    {
        return;
    }
    use crate::shell_command::InstallStatus;

    let palette = std::sync::Arc::clone(&app.theme_state.palette);
    let p = &*palette;
    let status = app.settings.shell_command_status;
    let busy = app.settings.shell_command_busy;

    let end = ui_text(frame, app, row.x + SETTINGS_INSET, row, tr("命令行工具", "CLI Command"), p.text, clip);
    let (hint, hint_color): (std::borrow::Cow<'static, str>, Color) = if busy {
        (std::borrow::Cow::Borrowed(tr("正在等待系统授权…", "Waiting for authorization…")), p.accent)
    } else if let Some((msg, is_err)) = &app.settings.shell_command_notice {
        (std::borrow::Cow::Owned(msg.clone()), if *is_err { p.error } else { p.accent })
    } else {
        match status {
            InstallStatus::Installed => (std::borrow::Cow::Borrowed(tr("已安装至 /usr/local/bin/tinc", "Installed at /usr/local/bin/tinc")), p.text_dim),
            InstallStatus::Outdated => (std::borrow::Cow::Borrowed(tr("已指向旧路径，可更新至当前版本", "Points to an older path; ready to update")), p.text_dim),
            InstallStatus::Occupied => (std::borrow::Cow::Borrowed(tr("/usr/local/bin/tinc 已被其他程序占用", "/usr/local/bin/tinc is owned by another program")), p.error),
            InstallStatus::NotInstalled => (std::borrow::Cow::Borrowed(tr("安装到 /usr/local/bin，供终端与 Agent 调用", "Install to /usr/local/bin for shell & Agent use")), p.text_dim),
        }
    };

    if !busy && status == InstallStatus::Installed {
        draw_icon_action_row_tail(
            app,
            frame,
            row,
            end,
            IconActionRowTail {
                hint: hint.as_ref(),
                hint_color,
                icon: RowActionIcon::Trash,
                hit: Hit::ToggleShellCommand,
            },
            clip,
        );
    } else {
        let btn_label = if busy {
            tr("授权中…", "Authorizing…")
        } else {
            match status {
                InstallStatus::Installed => tr("卸载", "Uninstall"),
                InstallStatus::Outdated => tr("更新", "Update"),
                InstallStatus::Occupied => tr("已被占用", "Occupied"),
                InstallStatus::NotInstalled => tr("安装", "Install"),
            }
        };
        draw_action_row_tail(
            app,
            frame,
            row,
            end,
            ActionRowTail {
                hint: hint.as_ref(),
                hint_color,
                btn_label,
                hit: Hit::ToggleShellCommand,
                primary: !busy && matches!(status, InstallStatus::NotInstalled | InstallStatus::Outdated),
                clickable: !busy && status != InstallStatus::Occupied,
            },
            clip,
        );
    }
    if busy {
        widgets::draw_settings_row_progress(
            app,
            frame,
            p,
            row,
            None,
            clip,
            crate::app::activity::ActivitySlot::SettingsIntegrationShell,
        );
    }
}

pub(super) fn draw_default_shell_row(app: &mut App, frame: &mut Frame<'_>, row: Rect, clip: Rect) {
    if !rect_visible_in(row, clip)
        || (app.is_partial_frame() && !frame.damaged(row))
    {
        return;
    }
    let display: std::borrow::Cow<'static, str> = match app
        .config
        .terminal_shell
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None => std::borrow::Cow::Borrowed(t!("settings-terminal-shell-default")),
        Some(raw) => {
            let matched = command_words(raw).and_then(|(prog, args)| {
                app.runtime_caches
                    .probes
                    .shells
                    .iter()
                    .find(|s| s.program == prog && s.args == args)
                    .map(|s| s.name.clone())
                    .or_else(|| {
                        app.config.terminal_shells.iter().find_map(|(name, command)| {
                            let trimmed = command.trim();
                            (trimmed == raw
                                || command_words(trimmed)
                                    .is_some_and(|(p, a)| p == prog && a == args))
                                .then(|| name.clone())
                        })
                    })
            });
            match matched {
                Some(name) => std::borrow::Cow::Owned(name),
                None => std::borrow::Cow::Owned(raw.to_owned()),
            }
        }
    };
    draw_popup_row(
        app,
        frame,
        RowMeta::new(
            row,
            clip,
            t!("settings-terminal-shell"),
            Some(SettingKey::DefaultShell),
        ),
        &display,
        "",
        Hit::DefaultShellMenu,
    );
}

pub(super) fn draw_start_folder_row(app: &mut App, frame: &mut Frame<'_>, row: Rect, clip: Rect) {
    if !rect_visible_in(row, clip)
        || (app.is_partial_frame() && !frame.damaged(row))
    {
        return;
    }
    let display = match app
        .config
        .terminal_start_folder
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None => t!("settings-terminal-start-folder-default").to_owned(),
        Some(raw) => crate::paths::shorten_home(raw),
    };
    draw_popup_row(
        app,
        frame,
        RowMeta::new(
            row,
            clip,
            t!("settings-terminal-start-folder"),
            Some(SettingKey::StartFolder),
        ),
        &display,
        "",
        Hit::StartFolderMenu,
    );
}

/// 绘制内置 MCP Server 行（提供一键复制 JSON 配置片段）。
fn draw_mcp_server_row(app: &mut App, frame: &mut Frame<'_>, row: Rect, clip: Rect) {
    if !rect_visible_in(row, clip)
        || (app.is_partial_frame() && !frame.damaged(row))
    {
        return;
    }
    let palette = std::sync::Arc::clone(&app.theme_state.palette);
    let p = &*palette;
    let end = ui_text(
        frame,
        app,
        row.x + SETTINGS_INSET,
        row,
        "MCP Server",
        p.text,
        clip,
    );
    let (hint, hint_color) = if app.settings.mcp_copied {
        (
            tr(
                "已复制 mcpServers JSON 配置到剪贴板",
                "Copied mcpServers JSON config to clipboard",
            ),
            p.accent,
        )
    } else {
        (
            tr("stdio 模式（tinc mcp）", "stdio mode (tinc mcp)"),
            p.text_dim,
        )
    };
    draw_icon_action_row_tail(
        app,
        frame,
        row,
        end,
        IconActionRowTail {
            hint,
            hint_color,
            icon: RowActionIcon::Copy {
                copied: app.settings.mcp_copied,
            },
            hit: Hit::CopyMcpConfig,
        },
        clip,
    );
}

/// 绘制统一标准 Agent Skill 行（`~/.agents/skills/tinc/SKILL.md` 安装/卸载）。
fn draw_agent_skill_row(app: &mut App, frame: &mut Frame<'_>, row: Rect, clip: Rect) {
    if !rect_visible_in(row, clip)
        || (app.is_partial_frame() && !frame.damaged(row))
    {
        return;
    }
    let palette = std::sync::Arc::clone(&app.theme_state.palette);
    let p = &*palette;
    let end = ui_text(
        frame,
        app,
        row.x + SETTINGS_INSET,
        row,
        tr("Agent Skill", "Agent Skill"),
        p.text,
        clip,
    );
    let busy = app.settings.agent_skill_busy;
    let installed = app.settings.agent_skill_installed;
    let notice = app.settings.agent_skill_notice.take();
    let (hint, hint_color): (&str, Color) = if let Some((msg, is_err)) = &notice {
        (msg.as_str(), if *is_err { p.error } else { p.accent })
    } else {
        ("~/.agents/skills/tinc/SKILL.md", p.text_dim)
    };
    if !busy && installed {
        draw_icon_action_row_tail(
            app,
            frame,
            row,
            end,
            IconActionRowTail {
                hint,
                hint_color,
                icon: RowActionIcon::Trash,
                hit: Hit::ToggleAgentSkill,
            },
            clip,
        );
    } else {
        let btn_label = if busy {
            tr("处理中…", "Working…")
        } else {
            tr("安装", "Install")
        };
        draw_action_row_tail(
            app,
            frame,
            row,
            end,
            ActionRowTail {
                hint,
                hint_color,
                btn_label,
                hit: Hit::ToggleAgentSkill,
                primary: !busy,
                clickable: !busy,
            },
            clip,
        );
    }
    app.settings.agent_skill_notice = notice;
    if busy {
        widgets::draw_settings_row_progress(
            app,
            frame,
            p,
            row,
            None,
            clip,
            crate::app::activity::ActivitySlot::SettingsIntegrationSkill,
        );
    }
}
