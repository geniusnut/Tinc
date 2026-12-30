//! Agent 面板左侧边栏绘制（参考 Winc `view/workspace/sidebar.rs`）：
//! 全高贴左停靠在窗口左侧，使用 `p.frame_bg` 底色与 `1px` 右边线，顶部 `TOP_BAR` 右侧放置
//! 边栏开关按钮，其下直接为单行紧凑窗格列表（Logo、标题、状态与底部进度条；选目标发送模式下
//! 显示紧凑提示头与行内发送图标按钮）。

use crate::i18n::tr;

use cpui_render::{Color, Frame, Rect};
use winc_pty::protocol::StatusKind;

use super::*;
use crate::app::agent_panel::{
    AGENT_PANEL_ROW_GAP, AGENT_PANEL_ROW_H, AgentPanelEntry, AgentPanelHit, AgentVisualState,
};
use crate::app::{App, Drag, Focus, HEADER_HEIGHT, HeaderHit};
use crate::icons;
use crate::theme::{BUTTON_SMALL, RADIUS_BAR, RADIUS_ISLAND, SIDEBAR_HEADER};

const PAD_X: f32 = 10.0;
const PANE_GRID_W: f32 = 264.0;
const PANE_GRID_MIN_H: f32 = 100.0;
const PANE_GRID_MAX_H: f32 = 156.0;
const PANE_GRID_GAP_Y: f32 = 6.0;
const PANE_GRID_PAD: f32 = 5.0;
const PANE_GRID_GAP: f32 = 4.0;
const PANE_CELL_RADIUS: f32 = 5.0;

/// 绘制左侧 Agent 面板边栏，并在非局部重绘帧更新边栏命中列表。
pub(super) fn draw(app: &mut App, frame: &mut Frame<'_>) {
    let partial = app.is_partial_frame();
    if !partial {
        app.tabs_state.agent_panel.hits.clear();
    }
    let visible_w = app.agent_sidebar_visible_w();
    if visible_w <= 0.0 {
        return;
    }

    let palette = std::sync::Arc::clone(&app.theme_state.palette);
    let p = &*palette;
    let win_h = app.window_host.window_geometry.window_size.1.max(0.0);
    let Some(panel) = app.agent_sidebar_card_rect() else {
        return;
    };
    let clip = panel.intersect(Rect::new(0.0, 0.0, visible_w, win_h));
    if clip.w <= 0.0 || clip.h <= 0.0 {
        return;
    }

    app.ensure_agent_panel_entries();
    let entries = std::mem::take(&mut app.tabs_state.agent_panel.cached_entries);
    if !entries.is_empty() && app.tabs_state.agent_panel.selected >= entries.len() {
        app.tabs_state.agent_panel.selected = entries.len() - 1;
    }

    // 优先注册右边缘 6px 拖拽热区，确保调宽手感与 Winc 一致。
    if !partial && let Some(splitter) = app.agent_sidebar_splitter() {
        app.tabs_state.agent_panel.hits.push((splitter, AgentPanelHit::Resize));
    }

    let picking_target = app.tabs_state.agent_panel.pending_payload.is_some();
    let mut list_hits = std::mem::take(&mut app.runtime_caches.render_cache.scratch.agent_panel_hits);
    list_hits.clear();

    frame.within(clip, |frame| {
        // 仅在「选择目标发送」模式下保留紧凑提示头与关闭按钮；普通模式直接展示运行中的 Agent 窗格。
        let list_top = if picking_target {
            let header = Rect::new(panel.x, HEADER_HEIGHT, panel.w, SIDEBAR_HEADER);
            let close = Rect::new(
                header.right() - PAD_X - BUTTON_SMALL,
                header.y + (header.h - BUTTON_SMALL) / 2.0,
                BUTTON_SMALL,
                BUTTON_SMALL,
            );
            draw_button(
                frame,
                p,
                close,
                header.intersect(clip),
                app.tabs_state.agent_panel.hover == Some(AgentPanelHit::Close),
                false,
            );
            icons::close(frame, center(close), 6.5, p.text_muted, header.intersect(clip));
            if !partial {
                push_clipped_hit(&mut app.tabs_state.agent_panel.hits, close, clip, AgentPanelHit::Close);
            }
            let right_x = close.x - 6.0;
            let title_clip = Rect::new(
                header.x + PAD_X,
                header.y,
                (right_x - (header.x + PAD_X)).max(0.0),
                header.h,
            )
            .intersect(clip);
            ui_text(
                frame,
                app,
                header.x + PAD_X,
                header,
                tr("选择目标发送", "Select Target"),
                p.accent,
                title_clip,
            );
            frame.rect_clipped(
                Rect::new(
                    panel.x + PAD_X,
                    header.bottom() - 1.0,
                    (panel.w - PAD_X * 2.0).max(0.0),
                    1.0,
                ),
                0.0,
                p.separator,
                clip,
            );
            header.bottom() + 6.0
        } else {
            HEADER_HEIGHT
        };

        let list_rect = Rect::new(
            panel.x + 6.0,
            list_top,
            (panel.w - 12.0).max(60.0),
            (panel.bottom() - list_top - 8.0).max(40.0),
        );

        let total_h = if entries.is_empty() {
            AGENT_PANEL_ROW_H
        } else {
            entries.len() as f32 * AGENT_PANEL_ROW_H
                + entries.len().saturating_sub(1) as f32 * AGENT_PANEL_ROW_GAP
        };
        app.tabs_state.agent_panel.list_height = list_rect.h;
        app.tabs_state.agent_panel.max_scroll = (total_h - list_rect.h).max(0.0);
        app.tabs_state.agent_panel.scroll = app.tabs_state.agent_panel.scroll.clamp(0.0, app.tabs_state.agent_panel.max_scroll);

        // 列表正文（裁剪在 list_rect 与 clip 的交集内）。
        let list_clip = list_rect.intersect(clip);
        frame.within(list_clip, |frame| {
            if entries.is_empty() {
                let empty_row = Rect::new(list_rect.x + 4.0, list_rect.y, list_rect.w - 8.0, 32.0);
                let msg = if picking_target {
                    tr("暂无终端窗格", "No terminal panes")
                } else {
                    tr("暂无运行中的 Agent", "No running Agents")
                };
                ui_text_small(frame, app, empty_row.x, empty_row, msg, p.text_muted, list_clip);
                return;
            }
            let mut y = list_rect.y - app.tabs_state.agent_panel.scroll;
            for (idx, entry) in entries.iter().enumerate() {
                let row = Rect::new(list_rect.x, y, list_rect.w, AGENT_PANEL_ROW_H);
                if row.bottom() > list_rect.y
                    && row.y < list_rect.bottom()
                    && (!partial || frame.damaged(row))
                {
                    draw_entry_row(
                        app,
                        frame,
                        entry,
                        EntryRowState {
                            selected: idx == app.tabs_state.agent_panel.selected,
                            picking_target,
                        },
                        row,
                        list_clip,
                        &mut list_hits,
                    );
                }
                y += AGENT_PANEL_ROW_H + AGENT_PANEL_ROW_GAP;
            }
        });

        // 列表右侧滚动条（支持悬停/按住加粗与拖动）。
        draw_thin_scrollbar(
            app,
            frame,
            total_h,
            24.0,
            ScrollbarSpec {
                target: crate::app::geometry::ScrollbarTarget::AgentPanel,
                track: Rect::new(panel.right() - 5.0, list_rect.y, 4.0, list_rect.h),
                hit_right: panel.right(),
                scroll: app.tabs_state.agent_panel.scroll,
                max_scroll: app.tabs_state.agent_panel.max_scroll,
                clip,
            },
        );

    });

    if !partial {
        app.tabs_state.agent_panel.hits.append(&mut list_hits);
        // 边栏主体兜底命中（阻止点击穿透到终端）。
        app.tabs_state.agent_panel.hits.push((clip, AgentPanelHit::Sidebar));
    } else {
        list_hits.clear();
    }
    app.tabs_state.agent_panel.cached_entries = entries;
    app.runtime_caches.render_cache.scratch.agent_panel_hits = list_hits;
}

#[derive(Clone, Copy)]
struct EntryRowState {
    selected: bool,
    picking_target: bool,
}

fn draw_entry_row(
    app: &App,
    frame: &mut Frame<'_>,
    entry: &AgentPanelEntry,
    state: EntryRowState,
    row: Rect,
    clip: Rect,
    hits: &mut Vec<(Rect, AgentPanelHit)>,
) {
    let EntryRowState {
        selected,
        picking_target,
    } = state;
    app.runtime_caches
        .render_cache
        .animated_sidebar_dots
        .clear_key(entry.pane_id);
    let p = &*app.theme_state.palette;
    let row_hovered = matches!(
        app.tabs_state.agent_panel.hover,
        Some(
            AgentPanelHit::Row(id)
                | AgentPanelHit::SendTarget(id)
                | AgentPanelHit::Approve(id)
        ) if id == entry.pane_id
    );
    let keyboard_focus = !picking_target && app.focus == Focus::AgentPanel;
    let in_selection = selected && (picking_target || keyboard_focus);
    let bg = if in_selection {
        if app.window_host.flags.focused && app.focus == Focus::AgentPanel {
            Some(p.selected)
        } else {
            Some(p.selected_unfocused)
        }
    } else if entry.is_active && !picking_target && !keyboard_focus {
        // 普通导航态与设置页左侧栏一致使用中性灰底色；因为侧栏铺在 `frame_bg` 上，
        // 使用半透明 `p.current_file`（7%/8% 墨色）在浅/深主题下都能稳定形成与设置页相同的灰阶对比。
        Some(p.current_file)
    } else if row_hovered {
        Some(p.hover)
    } else {
        None
    };
    if let Some(fill) = bg {
        frame.rect_clipped(row, RADIUS_ISLAND, fill, clip);
    }
    let env_tint = if !in_selection {
        entry
            .env_name
            .map(|env| crate::view::session_env_tab_tint(p, env, entry.is_active))
    } else {
        None
    };
    if let Some(tint) = env_tint {
        frame.rect_clipped(row, RADIUS_ISLAND, tint, clip);
    }

    let row_surface_bg = if app.per_pixel_transparent() {
        p.frame_bg.alpha(0.0)
    } else {
        let base = bg.map_or(p.frame_bg, |fill| over(p.frame_bg, fill));
        env_tint.map_or(base, |tint| over(base, tint))
    };
    let mid_y = row.y + row.h * 0.5;
    let text_x = if let Some(icon) = entry.agent_icon.as_ref() {
        // 单行布局：左侧干净 14px 原色图标居中对齐（无角标、无底条）。
        let base_icon_color = if entry.ended {
            p.text_dim
        } else if entry.is_active || row_hovered {
            p.text
        } else {
            p.text_muted
        };
        let anim = super::terminal::AgentAnim::from_app(app);
        super::terminal::draw_agent_icon_with_status(
            app,
            frame,
            p,
            super::terminal::AgentIconSpec {
                icon: icon.as_ref(),
                center: (row.x + 15.0, mid_y),
                icon_size: 14.0,
                state: entry.visual_state,
                base_icon_color,
                cutout_bg: row_surface_bg,
                show_corner_dot: false,
            },
            anim,
            clip,
        );
        row.x + 28.0
    } else {
        row.x + 10.0
    };

    // 右侧：紧凑动作按钮（选目标发送 / 一键允许）与 7px 状态圆点（不显示百分比或状态文字）。
    let mut right_limit = row.right() - 8.0;
    let action_btn = Rect::new(
        row.right() - 6.0 - BUTTON_SMALL,
        (mid_y - BUTTON_SMALL * 0.5).round(),
        BUTTON_SMALL,
        BUTTON_SMALL,
    );
    if picking_target {
        draw_row_action_btn(
            app,
            frame,
            RowActionBtn {
                rect: action_btn,
                hit: AgentPanelHit::SendTarget(entry.pane_id),
                idle_alpha: 0.16,
                clip,
            },
            hits,
            icons::external,
        );
        right_limit = action_btn.x - 6.0;
    } else if !entry.ended
        && entry.visual_state == AgentVisualState::Blocked
        && matches!(entry.status_kind, None | Some(StatusKind::Permission))
        && !app.is_approve_cooling_down(entry.pane_id)
    {
        draw_row_action_btn(
            app,
            frame,
            RowActionBtn {
                rect: action_btn,
                hit: AgentPanelHit::Approve(entry.pane_id),
                idle_alpha: 0.18,
                clip,
            },
            hits,
            |frame, pt, fg, clip| icons::check(frame, pt, 10.5, fg, clip),
        );
        right_limit = action_btn.x - 6.0;
    }

    let dot_spec = super::terminal::resolve_status_dot(p, entry.visual_state, entry.mark);
    if let Some((dc, anim_state)) = dot_spec {
        let dot_r = STATUS_DOT_D * 0.5;
        let cx = right_limit - dot_r;
        if cx - dot_r > text_x + 16.0 {
            let anim = super::terminal::AgentAnim::from_app(app);
            draw_right_status_dot(frame, (cx, mid_y), dc, anim_state, anim, clip);
            if anim.animated && anim_state.is_animated() {
                let pad = dot_r + 3.0;
                let dot_damage = Rect::new(cx - pad, mid_y - pad, pad * 2.0, pad * 2.0)
                    .intersect(clip);
                app.runtime_caches
                    .render_cache
                    .animated_sidebar_dots
                    .record_union(entry.pane_id, dot_damage);
            }
            right_limit = cx - dot_r - 8.0;
        }
    }

    // 中间：单行标题。
    let title_w = (right_limit - text_x).max(24.0);
    let title_row = Rect::new(text_x, row.y, title_w, row.h);
    {
        let mut cache = app.runtime_caches.render_cache.text_cache.borrow_mut();
        let shown_heading = cache.fit_cached(
            frame,
            app.theme_state.fonts.ui,
            title_row.w,
            false,
            &entry.heading,
        );
        ui_text(
            frame,
            app,
            text_x,
            title_row,
            shown_heading,
            if entry.ended { p.text_dim } else { p.text },
            title_row.intersect(clip),
        );
    }

    // 保留底部进度条。
    if !entry.ended
        && let Some(pct) = entry.progress
    {
        let track = Rect::new(
            row.x + 6.0,
            row.bottom() - 4.0,
            (row.w - 12.0).max(0.0),
            2.0,
        );
        super::draw_progress_bar(
            app,
            frame,
            p,
            track,
            Some(f32::from(pct.min(100)) / 100.0),
            clip,
        );
    }

    let row_hit = row.intersect(clip);
    if row_hit.w > 0.0 && row_hit.h > 0.0 {
        hits.push((row_hit, AgentPanelHit::Row(entry.pane_id)));
    }
}

#[derive(Clone, Copy)]
struct RowActionBtn {
    rect: Rect,
    hit: AgentPanelHit,
    idle_alpha: f32,
    clip: Rect,
}

fn draw_row_action_btn(
    app: &App,
    frame: &mut Frame<'_>,
    btn: RowActionBtn,
    hits: &mut Vec<(Rect, AgentPanelHit)>,
    draw_icon: impl FnOnce(&mut Frame<'_>, (f32, f32), Color, Rect),
) {
    let RowActionBtn {
        rect: btn,
        hit,
        idle_alpha,
        clip,
    } = btn;
    let p = &*app.theme_state.palette;
    let on = app.tabs_state.agent_panel.hover == Some(hit);
    let fill = if on {
        p.accent
    } else {
        p.accent.alpha(idle_alpha)
    };
    let fg = if on { p.text_on_accent } else { p.accent };
    frame.rect_clipped(btn, btn.h / 2.0, fill, clip);
    draw_icon(frame, center(btn), fg, clip);
    push_clipped_hit(hits, btn, clip, hit);
}

/// 计算顶部标签栏悬停时对应的左底对齐浮窗锚点（单标签仅 1 个窗格时不弹出）。
fn tab_bar_popover_anchor(app: &App, prev_open: bool) -> Option<(usize, Rect)> {
    let tab_idx = match app.tabs_state.header_state.hover_state.hover {
        Some(HeaderHit::Tab(i) | HeaderHit::Close(i) | HeaderHit::Unpin(i))
            if !app.is_renaming_tab(i) =>
        {
            Some(i)
        }
        _ if prev_open => match app.tabs_state.agent_panel.hover {
            Some(AgentPanelHit::Popover(tab_idx)) => Some(tab_idx),
            Some(AgentPanelHit::PaneCell(pane_id) | AgentPanelHit::PaneCellApprove(pane_id)) => {
                app.tab_index_for_pane(pane_id)
            }
            _ => None,
        },
        _ => None,
    }?;
    let tab = app.tabs_state.tabs.get(tab_idx)?;
    if tab.pane_count() < 2 {
        return None;
    }
    let rect = *app.tabs_state.header_state.tab_rects.get(tab_idx)?;
    let vis = rect.intersect(app.tabs_state.header_state.tab_area);
    if vis.w <= 4.0 || vis.h <= 4.0 {
        return None;
    }
    Some((tab_idx, Rect::new(vis.x, rect.y, vis.w, rect.h)))
}

/// 在主终端绘制之后、以与 Toast 一致的浮层卡片样式与滑入/淡出动效绘制顶部多窗格标签左底对齐的悬浮小网格。
pub(super) fn draw_popover(app: &mut App, frame: &mut Frame<'_>) {
    let prev_anchor = app.tabs_state.agent_panel.popover_anchor;
    let next_anchor =
        if !matches!(app.pointer.drag, Drag::None) || app.settings.open || app.window_host.confirm.is_some() {
            None
        } else {
            tab_bar_popover_anchor(app, prev_anchor.is_some())
        };

    if let Some((tab_idx, _)) = next_anchor {
        if app.tabs_state.agent_panel.popover_entered.map(|(t, _)| t) != Some(tab_idx) {
            app.tabs_state.agent_panel.popover_entered = Some((tab_idx, std::time::Instant::now()));
        }
        app.tabs_state.agent_panel.popover_leaving = None;
    } else {
        if let Some((tab_idx, rect)) = prev_anchor
            && app.animations_enabled()
            && let Some(tab) = app.tabs_state.tabs.get(tab_idx)
        {
            app.tabs_state.agent_panel.popover_leaving = Some((tab.id, rect, std::time::Instant::now()));
        }
        app.tabs_state.agent_panel.popover_entered = None;
    }
    app.tabs_state.agent_panel.popover_anchor = next_anchor;

    if !matches!(app.pointer.drag, Drag::None) {
        return;
    }
    let (tab_idx, badge, leaving_at) = if let Some((t, rect)) = app.tabs_state.agent_panel.popover_anchor {
        (t, rect, None)
    } else if let Some((pane_id, rect, at)) = app.tabs_state.agent_panel.popover_leaving {
        let Some(t) = app.tab_index_for_pane(pane_id) else {
            app.tabs_state.agent_panel.popover_leaving = None;
            return;
        };
        (t, rect, Some(at))
    } else {
        return;
    };
    app.sync_agent_snapshots();
    let Some(tab) = app.tabs_state.tabs.get(tab_idx) else {
        return;
    };
    let Some(layout) = app.tabs_state.split_layouts.get(tab_idx) else {
        return;
    };
    let palette = std::sync::Arc::clone(&app.theme_state.palette);
    let p = &*palette;
    let (win_w, win_h) = app.window_host.window_geometry.window_size;
    let clip = Rect::new(0.0, 0.0, win_w.max(0.0), win_h.max(0.0));
    let body = app.body_rect();
    let width = PANE_GRID_W.min((win_w - 8.0).max(160.0)).round();
    let ratio = if body.w > 1.0 && body.h > 1.0 {
        body.h / body.w
    } else {
        0.5
    };
    let pop_h = (width * ratio).clamp(PANE_GRID_MIN_H, PANE_GRID_MAX_H).round();
    let x = badge.x.round().clamp(4.0, (win_w - width - 4.0).max(4.0));
    let base_y = (badge.bottom() + PANE_GRID_GAP_Y).round();
    let Some((opacity, dy)) = popup_frame_motion(
        app.tabs_state.agent_panel.popover_entered.map(|(_, at)| at),
        leaving_at,
        app.animations_enabled(),
        true,
    ) else {
        return;
    };
    let pop = Rect::new(x, (base_y + dy).round(), width, pop_h);
    let (_, enter_scale) = app
        .tabs_state.agent_panel
        .popover_entered
        .filter(|_| leaving_at.is_none())
        .map_or((1.0, 1.0), |(_, at)| {
            popup_enter_scale(at.elapsed(), app.animations_enabled())
        });
    let pop_surface = popup_scale_rect(pop, PopupAnchor::TopCenter, enter_scale);
    let bridge = Rect::new(
        pop.x,
        badge.bottom(),
        pop.w,
        (base_y - badge.bottom()).max(0.0),
    );

    let mut hits = std::mem::take(&mut app.runtime_caches.render_cache.scratch.agent_popover_hits);
    hits.clear();
    frame.with_opacity(opacity, |frame| {
        draw_popup_surface(frame, p, pop_surface, RADIUS_BAR);

        let grid_area = pop.inset(PANE_GRID_PAD, PANE_GRID_PAD);
        let mini_rects = layout.mini_layout(grid_area, PANE_GRID_GAP);
        let tab_is_active = tab_idx == app.tabs_state.active;
        let active_pane_id = tab.id;
        let is_broadcast = layout.broadcast && tab.pane_count() >= 2;

        for (pane_id, cell) in mini_rects {
            let Some(pane) = tab.panes().find(|pane| pane.id == pane_id) else {
                continue;
            };
            let is_active_cell = tab_is_active && pane_id == active_pane_id;
            let is_hovered = leaving_at.is_none()
                && matches!(
                    app.tabs_state.agent_panel.hover,
                    Some(AgentPanelHit::PaneCell(id) | AgentPanelHit::PaneCellApprove(id))
                        if id == pane_id
                );
            let approve_hit = draw_popover_cell(
                app,
                frame,
                p,
                pane,
                cell,
                clip,
                PopoverCellFlags {
                    interactive: leaving_at.is_none(),
                    is_active_cell,
                    is_hovered,
                    is_broadcast,
                },
            );

            if leaving_at.is_none() {
                if let Some(btn_hit) = approve_hit {
                    hits.push((btn_hit, AgentPanelHit::PaneCellApprove(pane_id)));
                }
                let hit_rect = cell.intersect(clip);
                if hit_rect.w > 0.0 && hit_rect.h > 0.0 {
                    hits.push((hit_rect, AgentPanelHit::PaneCell(pane_id)));
                }
            }
        }
    });

    if leaving_at.is_none() {
        let pop_hit = Rect::new(x, base_y, width, pop_h).intersect(clip);
        if pop_hit.w > 0.0 && pop_hit.h > 0.0 {
            hits.push((pop_hit, AgentPanelHit::Popover(tab_idx)));
        }
        let bridge_hit = bridge.intersect(clip);
        if bridge_hit.w > 0.0 && bridge_hit.h > 0.0 {
            hits.push((bridge_hit, AgentPanelHit::Popover(tab_idx)));
        }
        if !app.is_partial_frame() {
            app.tabs_state.agent_panel.hits.splice(0..0, hits.drain(..));
        } else {
            hits.clear();
        }
    }
    app.runtime_caches.render_cache.scratch.agent_popover_hits = hits;
}

/// 解析浮窗内单个窗格格子的状态圆点颜色与动画状态（已退出窗格单独按退出码着色，Agent 窗格不再回退到进程 `Busy` 标记）。
fn popover_cell_dot_spec(
    p: &Palette,
    pane: &crate::app::terminal::TermTab,
    visual_state: AgentVisualState,
    has_agent: bool,
) -> Option<(Color, AgentVisualState)> {
    if visual_state == AgentVisualState::Ended {
        return match pane.ended {
            Some(crate::app::terminal::TabEnd::Exited(0)) => Some((p.text_dim, visual_state)),
            Some(
                crate::app::terminal::TabEnd::Exited(_)
                | crate::app::terminal::TabEnd::Disconnected,
            ) => Some((p.error, visual_state)),
            None => None,
        };
    }
    let mark = (!has_agent)
        .then(|| crate::app::ipc_ops::pane_effective_mark(pane))
        .flatten();
    super::terminal::resolve_status_dot(p, visual_state, mark)
}

/// 在右侧绘制统一 `7px` 状态圆点（`Working`/`Blocked` 及普通终端 `Busy` 随动效轻呼吸，其余静态 0 FPS）。
fn draw_right_status_dot(
    frame: &mut Frame<'_>,
    (cx, cy): (f32, f32),
    color: Color,
    visual_state: AgentVisualState,
    anim: super::terminal::AgentAnim,
    clip: Rect,
) {
    let r = STATUS_DOT_D * 0.5;
    let alpha = super::terminal::agent_dot_alpha(visual_state, anim);
    let dot = Rect::new(cx - r, cy - r, STATUS_DOT_D, STATUS_DOT_D);
    frame.rect_clipped(dot, r, color.alpha(alpha), clip);
}

#[derive(Clone, Copy)]
struct PopoverCellFlags {
    interactive: bool,
    is_active_cell: bool,
    is_hovered: bool,
    is_broadcast: bool,
}

fn draw_popover_cell(
    app: &App,
    frame: &mut Frame<'_>,
    p: &Palette,
    pane: &crate::app::terminal::TermTab,
    cell: Rect,
    clip: Rect,
    flags: PopoverCellFlags,
) -> Option<Rect> {
    let PopoverCellFlags {
        interactive,
        is_active_cell,
        is_hovered,
        is_broadcast,
    } = flags;
    use crate::app::agent_panel::AgentVisualState;
    let is_locked = app.tabs_state.pane_ui.locked_panes.contains(&pane.id);
    let snap = app.pane_agent_snapshot(pane.id);
    let env_name = app.tab_session_env_name(pane);
    let active_fill = over(p.frame_bg, p.current_file);
    let base_fill = if is_active_cell {
        if is_hovered {
            over(active_fill, p.hover)
        } else {
            active_fill
        }
    } else if is_hovered {
        over(p.frame_bg, p.hover)
    } else {
        p.frame_bg
    };
    let fill_color = match env_name {
        Some(name) => over(base_fill, crate::view::session_env_tab_tint(p, name, is_active_cell)),
        None => base_fill,
    };
    frame.rect_clipped(cell, PANE_CELL_RADIUS, fill_color, clip);

    let border_color = if is_active_cell {
        Some(p.accent.alpha(0.75))
    } else if is_broadcast {
        Some(p.warning.alpha(0.45))
    } else {
        None
    };
    if let Some(bc) = border_color {
        let stroke = Stroke::rounded_rect(cell.inset(0.5, 0.5), (PANE_CELL_RADIUS - 0.5).max(0.0));
        frame.stroke(&stroke, 1.0, bc, clip);
    }

    let cell_clip = cell.intersect(clip);
    if cell_clip.w <= 8.0 || cell_clip.h <= 8.0 {
        return None;
    }

    let visual_state = crate::app::agent_panel::pane_visual_state(pane, snap);
    let kind = snap.and_then(|s| s.status_kind);
    let progress = snap.and_then(|s| s.progress);
    let has_progress = progress.is_some() && pane.ended.is_none() && cell.w >= 24.0 && cell.h >= 20.0;
    let show_approve = interactive
        && pane.ended.is_none()
        && visual_state == AgentVisualState::Blocked
        && matches!(kind, None | Some(StatusKind::Permission))
        && !app.is_approve_cooling_down(pane.id)
        && cell.w >= 46.0
        && cell.h >= 22.0;

    let two_line = cell.h >= 34.0 && cell.w >= 54.0;
    let approve_btn = if show_approve {
        let btn_size = 16.0;
        let by = if two_line {
            let bottom_pad = if has_progress { 6.0 } else { 4.0 };
            cell.bottom() - bottom_pad - btn_size
        } else {
            cell.y + (cell.h - btn_size) / 2.0
        };
        Some(Rect::new(cell.right() - 4.0 - btn_size, by, btn_size, btn_size))
    } else {
        None
    };

    let has_agent = snap.is_some_and(|s| s.agent_name.is_some());
    let dot_spec = popover_cell_dot_spec(p, pane, visual_state, has_agent);

    let fg = if pane.ended.is_some() {
        p.text_dim
    } else if is_active_cell || is_hovered {
        p.text
    } else {
        p.text_muted
    };

    let top_row = if two_line {
        Rect::new(cell.x, cell.y + 4.0, cell.w, 16.0)
    } else {
        cell
    };

    let mut right_limit = if !two_line && let Some(btn) = approve_btn {
        btn.x - 4.0
    } else {
        cell.right() - 6.0
    };
    if is_locked && cell.w >= 26.0 && cell.h >= 18.0 {
        draw_lock_icon(
            frame,
            (right_limit - 3.0, top_row.y + top_row.h / 2.0),
            true,
            p.warning,
            cell_clip,
        );
        right_limit -= 12.0;
    }

    let agent_icon = snap.and_then(crate::app::agent_panel::snapshot_badge_icon_ref);
    let mut tx = cell.x + 7.0;
    let cy = top_row.y + top_row.h / 2.0;
    if let Some(icon) = agent_icon
        && cell.w >= 20.0
        && cell.h >= 16.0
    {
        // 与 Agent 边栏单项一致：左侧干净原色图标或自定义徽标（无角标、无底条）。
        let icon_size = if two_line || cell.h >= 22.0 { 12.5 } else { 11.5 };
        let cx = if cell.w < 46.0 {
            cell.x + cell.w / 2.0
        } else {
            tx + icon_size / 2.0
        };
        let anim = super::terminal::AgentAnim::STATIC;
        super::terminal::draw_agent_icon_with_status(
            app,
            frame,
            p,
            super::terminal::AgentIconSpec {
                icon,
                center: (cx, cy),
                icon_size,
                state: visual_state,
                base_icon_color: fg,
                cutout_bg: fill_color,
                show_corner_dot: false,
            },
            anim,
            cell_clip,
        );
        if cell.w >= 46.0 {
            tx += icon_size + 5.0;
        }
    }

    if let Some((dc, anim_state)) = dot_spec
        && cell.w >= 46.0
        && top_row.h >= 14.0
    {
        let dot_r = STATUS_DOT_D * 0.5;
        let cx = right_limit - dot_r;
        if cx - dot_r > tx + 16.0 {
            draw_right_status_dot(
                frame,
                (cx, cy),
                dc,
                anim_state,
                super::terminal::AgentAnim::STATIC,
                cell_clip,
            );
            right_limit = cx - dot_r - 6.0;
        }
    }

    let avail_w = (right_limit - tx).max(0.0);
    if cell.w >= 46.0 && avail_w >= 18.0 && top_row.h >= 14.0 {
        let heading = super::terminal::tab_display_heading(app, pane);
        let mut cache = app.runtime_caches.render_cache.text_cache.borrow_mut();
        let label = cache.fit_cached(frame, app.theme_state.fonts.ui_small, avail_w, false, heading);
        ui_text_small(frame, app, tx, top_row, label, fg, cell_clip);
    }

    let is_kept_alive = app
        .transport_state
        .daemon_pool
        .pane_sessions
        .contains_key(&pane.id);
    if two_line && (env_name.is_some() || (is_kept_alive && approve_btn.is_none())) {
        let bottom_pad = if has_progress { 6.0 } else { 4.0 };
        let sub_y = cell.bottom() - bottom_pad - 14.0;
        let mut sub_right = approve_btn.map_or(cell.right() - 7.0, |b| b.x - 4.0);
        if is_kept_alive && approve_btn.is_none() {
            let keep_label = tr("保活", "Keep-Alive");
            let keep_w = measure_cached(app, frame, app.theme_state.fonts.ui_small, keep_label);
            let keep_x = sub_right - keep_w;
            if keep_x >= cell.x + 7.0 {
                let keep_row = Rect::new(keep_x, sub_y, keep_w, 14.0);
                ui_text_small(frame, app, keep_x, keep_row, keep_label, p.text_muted, cell_clip);
                sub_right = keep_x - 6.0;
            }
        }
        if let Some(env) = env_name {
            let sub_row = Rect::new(
                cell.x + 7.0,
                sub_y,
                (sub_right - (cell.x + 7.0)).max(0.0),
                14.0,
            );
            if sub_row.w >= 18.0 {
                let mut cache = app.runtime_caches.render_cache.text_cache.borrow_mut();
                let shown_env = cache.fit_cached(
                    frame,
                    app.theme_state.fonts.ui_small,
                    sub_row.w,
                    false,
                    env,
                );
                ui_text_small(
                    frame,
                    app,
                    sub_row.x,
                    sub_row,
                    shown_env,
                    p.text_muted,
                    cell_clip,
                );
            }
        }
    }

    if let Some(pct) = progress
        && has_progress
    {
        let bar_w = (cell.w - 10.0).max(0.0);
        let track = Rect::new(cell.x + 5.0, cell.bottom() - 4.0, bar_w, 2.0);
        super::draw_progress_bar(
            app,
            frame,
            p,
            track,
            Some(f32::from(pct.min(100)) / 100.0),
            cell_clip,
        );
    }

    if let Some(btn) = approve_btn {
        let btn_hot = app.tabs_state.agent_panel.hover == Some(AgentPanelHit::PaneCellApprove(pane.id));
        let btn_fill = p.warning.alpha(if btn_hot { 0.30 } else { 0.18 });
        frame.rect_clipped(btn, 4.0, btn_fill, cell_clip);
        icons::check(frame, center(btn), 9.0, p.warning, cell_clip);
        let btn_hit = btn.intersect(clip);
        return (btn_hit.w > 0.0 && btn_hit.h > 0.0).then_some(btn_hit);
    }
    None
}
