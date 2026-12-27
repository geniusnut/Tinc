//! 窗口内非阻塞确认浮层绘制（对齐 `winc-app/src/view/alert.rs` 样式）。
//!
//! 替代原生 `NSAlert::runModal`，避免在 `winit` 事件回调中启动嵌套 `RunLoop` 导致
//! macOS 窗口析构重入崩溃。

use cpui_render::{Font, Frame, Rect};
use super::*;
use crate::app::{App, ConfirmAction, ConfirmHit, ManualRow, ManualRowKind};
use crate::i18n::tr;
use crate::theme::{RADIUS_CARD, SETTINGS_CONTROL_H, SETTINGS_PAD};

/// 卡片内边距（逻辑像素）。
const PAD: f32 = SETTINGS_PAD;
/// 按钮高度（逻辑像素）。
const BUTTON_H: f32 = SETTINGS_CONTROL_H;
/// 按钮间距（逻辑像素）。
const BUTTON_GAP: f32 = 8.0;
/// 主句行高（逻辑像素）。
const TITLE_LINE: f32 = 22.0;
/// 说明行高（逻辑像素）。
const DETAIL_LINE: f32 = 19.0;
/// 卡片最小 / 最大宽度（逻辑像素）。
const MIN_W: f32 = 340.0;
const MAX_W: f32 = 500.0;
/// 命令行手册的固定阅读尺寸（窗口不足时按可用空间收缩）。
const MANUAL_W: f32 = 640.0;
const MANUAL_H: f32 = 480.0;
/// 顶部操作区与手册搜索框尺寸。
const HEADER_GAP: f32 = 10.0;
const SEARCH_H: f32 = 30.0;
const SEARCH_GAP: f32 = 8.0;

/// 绘制居中确认浮层，并将按钮命中区域写回 `app.window_host.confirm`（复用 Winc 整卡图层快照动效）。
pub(super) fn draw(app: &mut App, frame: &mut Frame<'_>) {
    let animations = app.animations_enabled();
    let palette = std::sync::Arc::clone(&app.theme_state.palette);
    let p = &*palette;
    let full = Rect::new(0.0, 0.0, app.window_host.window_geometry.window_size.0, app.window_host.window_geometry.window_size.1);
    if app.window_host.confirm.is_none() {
        if let Some(g) = app.window_host.confirm_leaving.as_ref() {
            let elapsed = g.leaving_at.elapsed();
            if animations && elapsed < crate::app::ui_state::CARD_OUT {
                let (fade, _) = card_dialog_curve(false, elapsed);
                frame.with_opacity(fade, |frame| frame.rect(full, p.scrim_strong));
            }
        }
        draw_card_ghost(
            frame,
            p,
            RADIUS_CARD,
            animations,
            &mut app.window_host.confirm_leaving,
        );
        return;
    }
    let Some(confirm) = app.window_host.confirm.as_ref() else {
        return;
    };
    let scrim_fade = if animations && confirm.motion.entered.elapsed() < crate::app::ui_state::CARD_IN {
        card_dialog_curve(true, confirm.motion.entered.elapsed()).0
    } else {
        1.0
    };
    frame.with_opacity(scrim_fade, |frame| frame.rect(full, p.scrim_strong));

    let title_size = app.theme_state.fonts.ui;
    let detail_size = app.theme_state.fonts.ui_small;
    let title_text = confirm.title.clone();
    let detail_text = confirm.detail.clone();
    let action_label = confirm.action_label.clone();
    let action_icon = confirm_action_icon(&confirm.action);
    let destructive = confirm.destructive;
    let hover = confirm.hover;
    let focused_btn = confirm.focused;
    let manual = confirm.manual;
    let release_notes = confirm.release_notes;
    let search_text = if manual { confirm.search.text().to_owned() } else { String::new() };
    let detail_scroll_raw = confirm.detail_scroll;
    let detail_size_bits = detail_size.to_bits();

    let action_w = if action_icon.is_some() {
        BUTTON_H
    } else {
        pill_button_width(frame, app, &action_label, 28.0, 72.0)
    };
    let cancel_w = BUTTON_H;
    let buttons_w = action_w + BUTTON_GAP + cancel_w;

    let cached_max_w = confirm
        .cached_detail_max_w
        .filter(|&(sz, _)| sz == detail_size_bits)
        .map(|(_, w)| w);
    let detail_max_w = if manual {
        0.0
    } else {
        cached_max_w.unwrap_or_else(|| {
            detail_text
                .lines()
                .map(|line| frame.measure(Font::ui(detail_size), line))
                .fold(0.0_f32, f32::max)
        })
    };
    let natural_text_w = frame
        .measure(Font::ui(title_size), &title_text)
        .max(detail_max_w)
        .max(buttons_w);
    let max_w = (full.w - 32.0).clamp(200.0, if manual { MANUAL_W } else { MAX_W });
    let min_w = if manual { max_w } else { MIN_W.min(max_w) };
    let card_w = if manual {
        max_w.round()
    } else {
        (natural_text_w + PAD * 2.0)
            .max(min_w)
            .clamp(min_w, max_w)
            .round()
    };
    let text_w = (card_w - PAD * 2.0).max(120.0);
    let wrap_w = (text_w - 8.0).max(120.0);
    let wrap_w_bits = wrap_w.to_bits();
    let title_w = (text_w - buttons_w - HEADER_GAP).max(80.0);
    let mut title_lines = wrap_lines(frame, title_size, &title_text, title_w);

    let search_block_h = if manual { SEARCH_GAP + SEARCH_H } else { 0.0 };
    let max_card_h = (full.h - 24.0).max(PAD * 2.0 + BUTTON_H + TITLE_LINE);
    let max_title_lines = (((max_card_h - PAD * 2.0 - search_block_h).max(TITLE_LINE)) / TITLE_LINE)
        .floor() as usize;
    if title_lines.len() > max_title_lines.max(1) {
        title_lines.truncate(max_title_lines.max(1));
        if let Some(last) = title_lines.last_mut() {
            last.push('…');
            *last = truncate_end(frame, last, title_size, title_w).into_owned();
        }
    }
    let title_h = title_lines.len() as f32 * TITLE_LINE;
    let header_h = title_h.max(BUTTON_H);

    let detail_lines: std::sync::Arc<[String]> = if manual || release_notes || detail_text.is_empty() {
        std::sync::Arc::from([])
    } else if let Some(lines) = app
        .window_host
        .confirm
        .as_ref()
        .and_then(|c| c.cached_detail_lines.as_ref())
        .filter(|(w, sz, _)| *w == wrap_w_bits && *sz == detail_size_bits)
        .map(|(_, _, lines)| std::sync::Arc::clone(lines))
    {
        lines
    } else {
        let lines: std::sync::Arc<[String]> =
            wrap_lines(frame, detail_size, &detail_text, wrap_w).into();
        if let Some(c) = app.window_host.confirm.as_mut() {
            c.cached_detail_lines = Some((wrap_w_bits, detail_size_bits, std::sync::Arc::clone(&lines)));
        }
        lines
    };
    if !manual
        && cached_max_w.is_none()
        && let Some(c) = app.window_host.confirm.as_mut()
    {
        c.cached_detail_max_w = Some((detail_size_bits, detail_max_w));
    }

    let manual_rows: Option<std::sync::Arc<[ManualRow]>> = if manual {
        let cached = app
            .window_host
            .confirm
            .as_ref()
            .and_then(|c| c.cached_manual_rows.as_ref())
            .filter(|(w, q, _)| *w == wrap_w_bits && q == &search_text)
            .map(|(_, _, rows)| std::sync::Arc::clone(rows));
        if let Some(rows) = cached {
            Some(rows)
        } else {
            let rows: std::sync::Arc<[ManualRow]> =
                build_manual_rows(frame, app, wrap_w, &search_text).into();
            if let Some(c) = app.window_host.confirm.as_mut() {
                c.cached_manual_rows = Some((wrap_w_bits, search_text.clone(), std::sync::Arc::clone(&rows)));
            }
            Some(rows)
        }
    } else {
        None
    };

    let release_note_rows: Option<std::sync::Arc<[ManualRow]>> = if release_notes {
        let cached = app
            .window_host
            .confirm
            .as_ref()
            .and_then(|c| c.cached_release_rows.as_ref())
            .filter(|(w, sz, _)| *w == wrap_w_bits && *sz == detail_size_bits)
            .map(|(_, _, rows)| std::sync::Arc::clone(rows));
        if let Some(rows) = cached {
            Some(rows)
        } else {
            let rows: std::sync::Arc<[ManualRow]> =
                build_release_note_rows(frame, app, wrap_w, &detail_text).into();
            if let Some(c) = app.window_host.confirm.as_mut() {
                c.cached_release_rows = Some((wrap_w_bits, detail_size_bits, std::sync::Arc::clone(&rows)));
            }
            Some(rows)
        }
    } else {
        None
    };

    let detail_content_h = if let Some(rows) = manual_rows.as_ref().or(release_note_rows.as_ref()) {
        rows.len() as f32 * DETAIL_LINE
    } else {
        detail_lines.len() as f32 * DETAIL_LINE
    };
    let (detail_view_h, detail_max_scroll, card_h) = if manual {
        let minimum_h = PAD * 2.0 + header_h + search_block_h + 6.0;
        let card_h = MANUAL_H.min(max_card_h).max(minimum_h).round();
        let view_h = (card_h - PAD * 2.0 - header_h - search_block_h - 6.0).max(0.0);
        (view_h, (detail_content_h - view_h).max(0.0), card_h)
    } else {
        let max_detail_h = (max_card_h - PAD * 2.0 - header_h - search_block_h - 6.0)
            .clamp(0.0, 320.0);
        let view_h = detail_content_h.min(max_detail_h);
        let max_scroll = (detail_content_h - view_h).max(0.0);
        let text_h = header_h
            + search_block_h
            + if detail_content_h > 0.0 {
                6.0 + view_h
            } else {
                0.0
            };
        let card_h = (PAD * 2.0 + text_h).min(max_card_h).round();
        (view_h, max_scroll, card_h)
    };
    let detail_scroll = detail_scroll_raw.clamp(0.0, detail_max_scroll);
    let card = Rect::new(
        ((full.w - card_w) / 2.0).round(),
        ((full.h - card_h) / 2.0).round(),
        card_w,
        card_h,
    );

    let header_y = card.y + PAD;
    let title_y = header_y + ((header_h - title_h) / 2.0).max(0.0);
    let button_y = header_y + ((header_h - BUTTON_H) / 2.0).max(0.0);
    let cancel_rect = Rect::new(card.right() - PAD - cancel_w, button_y, cancel_w, BUTTON_H);
    let confirm_rect = Rect::new(cancel_rect.x - BUTTON_GAP - action_w, button_y, action_w, BUTTON_H);
    let search_rect = if manual {
        Rect::new(card.x + PAD, header_y + header_h + SEARCH_GAP, text_w, SEARCH_H)
    } else {
        Rect::new(0.0, 0.0, 0.0, 0.0)
    };
    let detail_y = header_y + header_h + search_block_h + if detail_content_h > 0.0 { 6.0 } else { 0.0 };

    let mut motion = app
        .window_host
        .confirm
        .as_mut()
        .map(|c| std::mem::replace(&mut c.motion, crate::app::ui_state::CardMotion::new()))
        .unwrap_or_else(crate::app::ui_state::CardMotion::new);
    draw_card_fx(
        frame,
        p,
        card,
        RADIUS_CARD,
        PopupAnchor::Center,
        animations,
        &mut motion,
        |frame| {
        draw_card_surface(frame, p, card, RADIUS_CARD, p.editor_bg);

        let mut y = title_y;
        for line in &title_lines {
            let row = Rect::new(card.x + PAD, y, title_w, TITLE_LINE);
            ui_text(frame, app, row.x, row, line, p.text, card);
            y += TITLE_LINE;
        }

        // 被操作按钮放在标题栏右侧，内容区因此从干净的标题下方开始。
        if let Some(icon) = action_icon {
            if focused_btn == ConfirmHit::Confirm {
                let ring_color = if destructive { p.error } else { p.accent };
                draw_focus_ring(frame, confirm_rect, RADIUS_ROW, ring_color, p.editor_bg, card);
            }
            draw_action_icon_button(
                frame,
                p,
                confirm_rect,
                card,
                icon,
                hover == Some(ConfirmHit::Confirm),
                destructive,
            );
        } else {
            if focused_btn == ConfirmHit::Confirm {
                let ring_color = if destructive { p.error } else { p.accent };
                draw_focus_ring(frame, confirm_rect, RADIUS_ROW, ring_color, p.editor_bg, card);
            }
            let confirm_role = if destructive {
                PillButtonRole::Destructive
            } else {
                PillButtonRole::Primary
            };
            draw_pill_button(
                app,
                frame,
                PillButton {
                    rect: confirm_rect,
                    label: &action_label,
                    role: confirm_role,
                    hovered: hover == Some(ConfirmHit::Confirm),
                    enabled: true,
                },
                card,
            );
        }
        if focused_btn == ConfirmHit::Cancel {
            draw_focus_ring(frame, cancel_rect, RADIUS_ROW, p.accent, p.editor_bg, card);
        }
        draw_button(frame, p, cancel_rect, card, hover == Some(ConfirmHit::Cancel), false);
        let cancel_color = if hover == Some(ConfirmHit::Cancel) { p.text } else { p.text_muted };
        icons::close(frame, center(cancel_rect), 9.0, cancel_color, card);

        if manual {
            let focused_search = focused_btn == ConfirmHit::Search;
            field_box(app, frame, search_rect, p.group_bg, focused_search, false);
            let cy = search_rect.y + search_rect.h / 2.0;
            icons::magnifier(frame, (search_rect.x + 14.0, cy), p.text_dim, search_rect);
            let x = search_rect.x + 26.0;
            let area = Rect::new(x, search_rect.y, (search_rect.right() - 8.0 - x).max(0.0), search_rect.h);
            let mut field = std::mem::take(
                &mut app.window_host.confirm.as_mut().expect("confirm dialog").search,
            );
            let placeholder = tr("搜索命令、参数或说明", "Search commands, args, or description");
            let caret = draw_bar_field(app, frame, area, &mut field, placeholder, focused_search);
            app.window_host.confirm.as_mut().expect("confirm dialog").search = field;
            if focused_search && let Some(caret) = caret {
                app.ime.cursor = Some(caret);
            }
        }

        if detail_content_h > 0.0 && detail_view_h > 0.0 {
            let detail_clip = Rect::new(card.x + PAD, detail_y, text_w, detail_view_h);
            let structured_rows = manual_rows.as_ref().or(release_note_rows.as_ref());
            let first_line = ((detail_scroll / DETAIL_LINE).floor() as usize)
                .min(structured_rows.map_or(detail_lines.len(), |rows| rows.len()));
            let mut ly = detail_clip.y + first_line as f32 * DETAIL_LINE - detail_scroll;
            if let Some(rows) = structured_rows {
                for row in &rows[first_line..] {
                    if ly >= detail_clip.bottom() {
                        break;
                    }
                    if row.kind != ManualRowKind::Blank {
                        let row_rect = Rect::new(detail_clip.x, ly, text_w, DETAIL_LINE);
                        match row.kind {
                            ManualRowKind::Section => {
                                let baseline = ui_baseline(app, row_rect, detail_size);
                                let font = Font::ui(detail_size).weight(cpui_render::FontWeight::SEMIBOLD);
                                frame.text(font, (detail_clip.x, baseline), &row.text, p.accent, detail_clip);
                            }
                            ManualRowKind::Usage => {
                                let baseline = ui_baseline(app, row_rect, detail_size);
                                frame.text(
                                    Font::mono(detail_size),
                                    (detail_clip.x, baseline),
                                    &row.text,
                                    p.text,
                                    detail_clip,
                                );
                            }
                            ManualRowKind::Description => {
                                let desc_x = detail_clip.x + 12.0;
                                let desc_rect = Rect::new(desc_x, ly, (detail_clip.w - 12.0).max(0.0), DETAIL_LINE);
                                ui_text_small(frame, app, desc_x, desc_rect, &row.text, p.text_muted, detail_clip);
                            }
                            ManualRowKind::Body => {
                                ui_text_small(frame, app, detail_clip.x, row_rect, &row.text, p.text_muted, detail_clip);
                            }
                            ManualRowKind::Blank => {}
                        }
                    }
                    ly += DETAIL_LINE;
                }
            } else {
                for line in &detail_lines[first_line..] {
                    if ly >= detail_clip.bottom() {
                        break;
                    }
                    let row = Rect::new(detail_clip.x, ly, (text_w - 8.0).max(120.0), DETAIL_LINE);
                    ui_text_small(frame, app, row.x, row, line, p.text_muted, detail_clip);
                    ly += DETAIL_LINE;
                }
            }
            if detail_max_scroll > 0.5 {
                let track = Rect::new(detail_clip.right() - 4.0, detail_clip.y, 4.0, detail_clip.h);
                draw_thin_scrollbar(
                    app,
                    frame,
                    detail_content_h,
                    24.0,
                    ScrollbarSpec {
                        target: crate::app::geometry::ScrollbarTarget::Confirm,
                        track,
                        hit_right: detail_clip.right(),
                        scroll: detail_scroll,
                        max_scroll: detail_max_scroll,
                        clip: detail_clip,
                    },
                );
            }
        }
    });

    if let Some(confirm) = app.window_host.confirm.as_mut() {
        confirm.motion = motion;
        confirm.confirm_rect = confirm_rect;
        confirm.cancel_rect = cancel_rect;
        confirm.search_rect = search_rect;
        confirm.detail_scroll = detail_scroll;
        confirm.detail_max_scroll = detail_max_scroll;
    }
}

#[derive(Clone, Copy)]
enum DialogActionIcon {
    Copy,
    Download,
    External,
}

fn confirm_action_icon(action: &ConfirmAction) -> Option<DialogActionIcon> {
    match action {
        ConfirmAction::CopyCliManual => Some(DialogActionIcon::Copy),
        ConfirmAction::InstallUpdate { .. } => Some(DialogActionIcon::Download),
        ConfirmAction::OpenUrl(_) => Some(DialogActionIcon::External),
        _ => None,
    }
}

fn draw_action_icon_button(
    frame: &mut Frame<'_>,
    p: &Palette,
    rect: Rect,
    clip: Rect,
    icon: DialogActionIcon,
    hovered: bool,
    destructive: bool,
) {
    draw_button(frame, p, rect, clip, hovered, false);
    let color = if destructive {
        p.error
    } else if hovered {
        p.text
    } else {
        p.text_muted
    };
    let point = center(rect);
    match icon {
        DialogActionIcon::Copy => icons::copy(frame, point, color, clip),
        DialogActionIcon::Download => icons::download(frame, point, color, clip),
        DialogActionIcon::External => icons::external(frame, point, color, clip),
    }
}

fn build_manual_rows(
    frame: &mut Frame<'_>,
    app: &App,
    width: f32,
    query: &str,
) -> Vec<ManualRow> {
    let detail_size = app.theme_state.fonts.ui_small;
    let ui_font = Font::ui(detail_size);
    let mono_font = Font::mono(detail_size);
    let query = query.trim();
    let needle = query.to_lowercase();
    let mut rows = Vec::new();
    let mut section_has_match = false;
    if query.is_empty() {
        for line in wrap_lines_with_font(frame, ui_font, crate::cli::manual_intro(), width) {
            rows.push(ManualRow {
                kind: ManualRowKind::Description,
                text: line,
            });
        }
    }
    for section in crate::cli::CLI_MANUAL_SECTIONS {
        let entries: Vec<_> = section
            .entries
            .iter()
            .filter(|entry| query.is_empty() || manual_entry_matches(entry, &needle))
            .collect();
        if entries.is_empty() {
            continue;
        }
        if !rows.is_empty() {
            rows.push(ManualRow {
                kind: ManualRowKind::Blank,
                text: String::new(),
            });
        }
        for line in wrap_lines_with_font(frame, ui_font, section.title(), width) {
            rows.push(ManualRow {
                kind: ManualRowKind::Section,
                text: line,
            });
        }
        section_has_match = true;
        for entry in entries {
            for line in wrap_lines_with_font(frame, mono_font, entry.usage, width) {
                rows.push(ManualRow {
                    kind: ManualRowKind::Usage,
                    text: line,
                });
            }
            let description = entry.description();
            if !description.is_empty() {
                let indent = 12.0_f32.min((width * 0.15).max(0.0));
                let desc_width = (width - indent).max(40.0);
                for line in wrap_lines_with_font(frame, ui_font, description, desc_width) {
                    rows.push(ManualRow {
                        kind: ManualRowKind::Description,
                        text: line,
                    });
                }
            }
        }
    }
    if !section_has_match {
        rows.push(ManualRow {
            kind: ManualRowKind::Description,
            text: tr("没有匹配的命令", "No matching commands").to_owned(),
        });
    }
    rows
}

fn manual_entry_matches(entry: &crate::cli::CliManualEntry, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    entry.usage.to_ascii_lowercase().contains(needle)
        || entry.description().to_lowercase().contains(needle)
}

/// 将更新日志正文按版本号切分为目录/章节样式；正文行保持可读的普通段落。
fn build_release_note_rows(
    frame: &mut Frame<'_>,
    app: &App,
    width: f32,
    text: &str,
) -> Vec<ManualRow> {
    let detail_size = app.theme_state.fonts.ui_small;
    let body_font = Font::ui(detail_size);
    let heading_font = Font::ui(detail_size).weight(cpui_render::FontWeight::SEMIBOLD);
    let mut rows: Vec<ManualRow> = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            if !rows.is_empty() && rows.last().is_some_and(|row| row.kind != ManualRowKind::Blank) {
                rows.push(ManualRow {
                    kind: ManualRowKind::Blank,
                    text: String::new(),
                });
            }
            continue;
        }
        if is_release_version_heading(line) {
            if !rows.is_empty() && rows.last().is_some_and(|row| row.kind != ManualRowKind::Blank) {
                rows.push(ManualRow {
                    kind: ManualRowKind::Blank,
                    text: String::new(),
                });
            }
            for wrapped in wrap_lines_with_font(frame, heading_font, line, width) {
                rows.push(ManualRow {
                    kind: ManualRowKind::Section,
                    text: wrapped,
                });
            }
        } else {
            for wrapped in wrap_lines_with_font(frame, body_font, line, width) {
                rows.push(ManualRow {
                    kind: ManualRowKind::Body,
                    text: wrapped,
                });
            }
        }
    }
    while rows.last().is_some_and(|row| row.kind == ManualRowKind::Blank) {
        rows.pop();
    }
    rows
}

/// 判断更新日志中的一行是否为独立的 `vX.Y.Z` 版本标题。
fn is_release_version_heading(line: &str) -> bool {
    let line = line.trim();
    let Some(rest) = line.strip_prefix('v').or_else(|| line.strip_prefix('V')) else {
        return false;
    };
    let mut parts = rest.split('.');
    for _ in 0..3 {
        let Some(part) = parts.next() else {
            return false;
        };
        if part.is_empty() || part.bytes().any(|b| !b.is_ascii_digit()) {
            return false;
        }
    }
    parts.next().is_none()
}

/// 绘制与设置页主题卡片一致的同心圆角焦点环（1.5px 外环 + 1px 卡片底色呼吸间隙）。
fn draw_focus_ring(
    frame: &mut Frame<'_>,
    rect: Rect,
    radius: f32,
    color: cpui_render::Color,
    bg: cpui_render::Color,
    clip: Rect,
) {
    frame.rect_clipped(rect.inset(-2.5, -2.5), radius + 2.5, color.alpha(0.75), clip);
    frame.rect_clipped(rect.inset(-1.0, -1.0), radius + 1.0, bg, clip);
}

/// 按指定字体把文本折行为不超过 `max_w` 的多行（保留显式换行，优先在空白处断行）。
fn wrap_lines_with_font(
    frame: &mut Frame<'_>,
    font: Font,
    text: &str,
    max_w: f32,
) -> Vec<String> {
    let mut out = Vec::new();
    for para in text.split('\n') {
        if para.is_empty() {
            out.push(String::new());
            continue;
        }
        if frame.measure(font, para) <= max_w {
            out.push(para.to_owned());
            continue;
        }
        let mut rest = para;
        while !rest.is_empty() {
            if frame.measure(font, rest) <= max_w {
                out.push(rest.to_owned());
                break;
            }
            let mut fit_end = 0usize;
            let mut last_space = None;
            for (i, ch) in rest.char_indices() {
                let end = i + ch.len_utf8();
                if frame.measure(font, &rest[..end]) > max_w {
                    break;
                }
                fit_end = end;
                if ch.is_whitespace() {
                    last_space = Some(end);
                }
            }
            let cut = if fit_end == 0 {
                rest.chars().next().map_or(rest.len(), char::len_utf8)
            } else if let Some(space) = last_space.filter(|&s| s > 0) {
                space
            } else {
                fit_end
            };
            let (head, tail) = rest.split_at(cut);
            out.push(head.trim_end().to_owned());
            rest = tail.trim_start();
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// 按界面小字号将文本折行。
fn wrap_lines(frame: &mut Frame<'_>, size: f32, text: &str, max_w: f32) -> Vec<String> {
    wrap_lines_with_font(frame, Font::ui(size), text, max_w)
}
