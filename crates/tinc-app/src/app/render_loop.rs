//! 帧调度、VSync `DisplayLink`、界面重绘与定时唤醒循环。

use super::*;

/// 当前可见的转菊花/不确定进度条来源分类，供 `has_visible_probe_spinner` 与
/// 局部脏区判定共享同一套来源判断，避免两处条件漂移。
#[derive(Clone, Copy, Default)]
struct SpinnerTargets {
    /// 顶栏按钮上的转菊花（连接到… / 新建 Agent 探测）。
    header: bool,
    /// 右上角 Toast / 上传进度卡片上的不确定态进度条。
    toast: bool,
    /// 除顶栏与 Toast 以外的转菊花或不确定进度条（行内 Agent、设置页）。
    other: bool,
}

impl SpinnerTargets {
    fn any(self) -> bool {
        self.header || self.toast || self.other
    }
}

impl TincApp {
    /// 收取 X11 XIM 产生的输入法事件（组字、提交与未被输入法消费的按键）并分发（对齐 Winc `poll_xim`）。
    #[cfg(all(unix, not(target_os = "macos")))]
    pub(crate) fn poll_xim(&mut self) {
        let Some(window) = self.window_host.window.clone() else {
            return;
        };
        for event in crate::x11::xim::take_events(&window) {
            match event {
                crate::x11::xim::XimEvent::Ime(ime) => self.on_ime(ime),
                crate::x11::xim::XimEvent::Key(key, modifiers) => {
                    // 未被输入法消费的按键按其按下时的修饰键处理：输入法答复时修饰键可能已经松开或按下。
                    let held = std::mem::replace(&mut self.pointer.input_state.modifiers, modifiers);
                    self.on_key(&key);
                    self.pointer.input_state.modifiers = held;
                }
            }
        }
    }

    /// 标记需要重绘并唤醒系统窗口。
    pub fn request_redraw(&mut self) {
        self.request_redraw_with(perf::RedrawCause::Other);
    }

    pub(super) fn request_redraw_with(&mut self, cause: perf::RedrawCause) {
        let invalidate_scroll_blit = !matches!(cause, perf::RedrawCause::Pty);
        self.request_redraw_inner(cause, false, invalidate_scroll_blit);
    }

    /// 终端视口纯滚动重绘请求（保留 `scroll_blit` 基线，供 `redraw()` 判定 `scroll_next_frame`）。
    pub(super) fn request_scroll_redraw(&mut self, cause: perf::RedrawCause) {
        self.request_redraw_inner(cause, false, false);
    }

    /// 仅因光标闪烁翻转请求局部重绘；若本帧已有其他重绘请求，保持整帧重绘。
    fn request_blink_redraw(&mut self) {
        self.request_redraw_inner(perf::RedrawCause::Timer, true, false);
    }

    fn request_redraw_inner(
        &mut self,
        cause: perf::RedrawCause,
        blink_only: bool,
        invalidate_scroll_blit: bool,
    ) {
        let Some(window) = &self.window_host.window else {
            return;
        };
        let was_dirty = self.window_host.flags.dirty;
        let had_partial = matches!(
            self.runtime_caches.timers.frame_damage,
            frame_damage::FrameDamage::Partial(_)
        );
        if invalidate_scroll_blit || (!blink_only && was_dirty && had_partial) {
            self.runtime_caches.render_cache.scroll_blit.invalidate_content();
        }
        // 任何非闪烁重绘请求，或在已有待绘请求（可能为局部脏区）时叠加闪烁，都升级为整帧重绘，避免丢帧。
        if !blink_only || was_dirty {
            self.runtime_caches.timers.frame_damage.mark_full();
        }
        self.runtime_caches.timers.retry_redraw_at = None;
        if !blink_only {
            self.blink.only_redraw = false;
            if matches!(cause, perf::RedrawCause::Pty) {
                self.settings.invalidate_backdrop_pty(Instant::now());
            } else {
                self.runtime_caches.timers.pty_redraw_at = None;
            }
        }
        if let Some(perf) = &mut self.runtime_caches.render_cache.perf {
            perf.record_request(was_dirty, cause);
        }
        if was_dirty {
            return;
        }
        self.blink.only_redraw = blink_only;
        self.window_host.flags.dirty = true;
        if !self.is_hidden() {
            window.request_redraw();
        }
    }

    /// 记录一处参与闪烁的光标矩形（完整帧期间由 `view::fields` 调用，供 `damage_next_frame` 局部重绘）。
    pub(crate) fn note_blink_rect(&self, rect: Rect) {
        if !self.blink.only_redraw && rect.w > 0.0 && rect.h > 0.0 {
            self.blink.rects.borrow_mut().push(rect.inset(-1.0, -1.0));
        }
    }

    /// 按当前显示器刷新率刷新缓存帧间隔（低于 30Hz 或未检测到时按 60Hz，与 Winc 一致）。
    pub(crate) fn refresh_frame_interval(&mut self) {
        let mhz = self
            .window_host.window
            .as_ref()
            .and_then(|w| w.current_monitor())
            .and_then(|m| m.refresh_rate_millihertz())
            .filter(|&v| v >= 30_000)
            .unwrap_or(60_000);
        self.runtime_caches.render_cache.window_cache.frame_interval =
            Duration::from_nanos(1_000_000_000_000 / u64::from(mhz));
        #[cfg(target_os = "macos")]
        if let (Some(link), Some(window)) = (
            self.window_host.platform_state.display_link.as_mut(),
            self.window_host.window.as_deref(),
        ) {
            link.update_refresh_rate(window);
        }
    }

    /// 返回已缓存的显示器目标帧间隔。
    fn frame_interval(&self) -> Duration {
        self.runtime_caches.render_cache.window_cache.frame_interval
    }

    /// 返回纯 PTY 突发输出合并使用的帧间隔（高刷屏上限 60Hz，低刷屏保持原生刷新率）。
    fn pty_frame_interval(&self) -> Duration {
        pty_frame_interval_for(self.frame_interval())
    }

    /// 是否启用界面动画（同时尊重应用配置与 macOS 系统「减弱动态效果」）。
    pub(crate) fn animations_enabled(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            if self.config.ui_animations == Some(false) {
                return false;
            }
            const REDUCE_MOTION_TTL: Duration = Duration::from_millis(500);
            let cache = &self.runtime_caches.reduce_motion_cache;
            let now = Instant::now();
            if let Some((at, reduce)) = cache.get()
                && now.saturating_duration_since(at) < REDUCE_MOTION_TTL
            {
                return !reduce;
            }
            let reduce = crate::macos::reduce_motion();
            cache.set(Some((now, reduce)));
            !reduce
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.config.ui_animations != Some(false)
        }
    }

    /// 是否存在可用的硬件 `VSync` 显示链接（采用懒初始化：首次启动动画或高刷合并时再创建）。
    fn has_display_link(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.window_host.window.is_some() && !self.window_host.platform_state.display_link_unavailable
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    /// 同步缓存的窗口最小化状态（仅在窗口生命周期事件与绘制入口刷新，避免 `about_to_wait` 频繁查询 `AppKit`）。
    pub(crate) fn refresh_minimized(&mut self) {
        let minimized = self
            .window_host
            .window
            .as_ref()
            .is_some_and(|w| w.is_minimized() == Some(true));
        if self.runtime_caches.render_cache.window_cache.minimized == minimized {
            return;
        }
        self.runtime_caches.render_cache.window_cache.minimized = minimized;
        self.sync_renderer_visibility();
    }

    /// 把窗口的隐藏/前台状态同步到 `cpui-render` presenter（Apple 缓冲 purgeable、遮挡与恢复状态）。
    pub(crate) fn sync_renderer_visibility(&mut self) {
        let hidden = self.is_hidden();
        let foreground = self.window_host.flags.focused && !hidden;
        let cache = &mut self.runtime_caches.render_cache.window_cache;
        let occluded_changed = cache.renderer_occluded != hidden;
        let foreground_changed = cache.renderer_foreground != Some(foreground);
        if !occluded_changed && !foreground_changed {
            return;
        }
        if let Some(renderer) = self.window_host.renderer.as_mut() {
            if occluded_changed {
                renderer.set_occluded(hidden);
                cache.renderer_occluded = hidden;
            }
            if foreground_changed {
                renderer.set_foreground(foreground);
                cache.renderer_foreground = Some(foreground);
            }
        }
    }

    /// 返回已缓存的窗口最小化状态。
    pub(super) fn is_minimized(&self) -> bool {
        self.runtime_caches.render_cache.window_cache.minimized
    }

    /// 窗口是否完全不可见（最小化、被其他窗口完全遮挡或下拉终端已隐藏）。
    pub(crate) fn is_hidden(&self) -> bool {
        self.is_minimized()
            || self.runtime_caches.render_cache.window_cache.occluded
            || self.window_host.flags.quick_hidden
    }

    /// 标记下拉终端隐藏/重新可见，并同步渲染器生命周期与离屏缓存。
    #[cfg(target_os = "macos")]
    pub(crate) fn set_quick_hidden(&mut self, hidden: bool) {
        if self.window_host.flags.quick_hidden == hidden {
            return;
        }
        self.window_host.flags.quick_hidden = hidden;
        if hidden {
            self.tabs_state.pane_ui.smooth_scrolls.clear();
            self.runtime_caches.render_cache.scroll_blit.reset_baseline();
            self.set_display_link_running(false);
            self.release_offscreen_caches();
        }
        self.sync_renderer_visibility();
        if !hidden {
            // 隐藏期间可能已有未派发到系统窗口的 dirty 帧，先清掉再强制请求一次真实重绘。
            self.window_host.flags.dirty = false;
            self.request_redraw();
        }
    }

    /// 回收当前窗口的渲染离屏与排版临时缓存（窗口完全遮挡、最小化或下拉终端收起时调用）。
    pub(crate) fn release_offscreen_caches(&mut self) {
        self.settings.invalidate_backdrop();
        self.runtime_caches.render_cache.text_cache.borrow_mut().release();
        if self.window_host.flags.is_settings_window || self.settings.open {
            crate::view::clear_about_logo_caches();
        }
        if let Some(renderer) = self.window_host.renderer.as_mut() {
            renderer.make_idle_purgeable();
        }
    }

    /// 判断当前窗口是否允许运行平滑滚动输出动画（偏好开启、动画开启、窗口可见且未打开设置）。
    pub(super) fn smooth_scroll_enabled(&self) -> bool {
        self.prefs_state.prefs.smooth_scroll_output
            && self.animations_enabled()
            && !self.is_hidden()
            && !self.settings.open
    }

    /// 判断指定窗格当前是否正在展示行内 `?` Agent 快捷指令输入框。
    pub(super) fn pane_has_inline_agent(&self, pane_id: u16) -> bool {
        self.tabs_state
            .agent_panel
            .inline_agent
            .active
            .as_ref()
            .is_some_and(|p| p.pane_id == pane_id)
    }

    /// 返回指定窗格当前平滑滚动输出偏移量（行，不满足条件时恒为 `0.0`）。
    pub(crate) fn pane_smooth_scroll_offset_for(&self, pane: &TermTab) -> f32 {
        if !pane_allows_smooth_scroll(pane)
            || !self.smooth_scroll_enabled()
            || self.pane_has_inline_agent(pane.id)
        {
            return 0.0;
        }
        self.tabs_state
            .pane_ui
            .smooth_scrolls
            .get(&pane.id)
            .map_or(0.0, |a| a.offset_rows)
    }

    /// 推进所有窗格的平滑滚动输出动画；返回是否仍有动画播放或刚落位需要补终帧。
    fn tick_smooth_scrolls(&mut self, now: Instant) -> bool {
        if self.tabs_state.pane_ui.smooth_scrolls.is_empty() {
            return false;
        }
        if !self.smooth_scroll_enabled() {
            self.tabs_state.pane_ui.smooth_scrolls.clear();
            return true;
        }
        let inline_pane = self
            .tabs_state
            .agent_panel
            .inline_agent
            .active
            .as_ref()
            .map(|p| p.pane_id);
        let scale = self
            .window_host
            .renderer
            .as_ref()
            .map_or(1.0, |r| r.scale())
            .max(1.0);
        let lh = self.theme_state.fonts.terminal_line_height.max(1.0);
        let min_rows = (0.5 / (lh * scale)).max(super::ui_state::SMOOTH_SCROLL_EPS_ROWS);
        let active_group = self.tabs_state.tabs.get(self.tabs_state.active);
        let before = self.tabs_state.pane_ui.smooth_scrolls.len();
        self.tabs_state.pane_ui.smooth_scrolls.retain(|&pane_id, anim| {
            let valid = inline_pane != Some(pane_id)
                && active_group
                    .and_then(|group| group.panes().find(|pane| pane.id == pane_id))
                    .is_some_and(pane_allows_smooth_scroll);
            valid && anim.advance_min(now, min_rows)
        });
        !self.tabs_state.pane_ui.smooth_scrolls.is_empty()
            || self.tabs_state.pane_ui.smooth_scrolls.len() != before
    }

    /// 响应系统窗口遮挡状态变化：完全遮挡时立即停止 `DisplayLink`（0 FPS）并回收离屏缓存，重新可见时按需重绘。
    pub(crate) fn on_occluded(&mut self, occluded: bool) {
        let was_occluded = self.runtime_caches.render_cache.window_cache.occluded;
        self.runtime_caches.render_cache.window_cache.occluded = occluded;
        self.refresh_minimized();
        self.sync_renderer_visibility();
        let renderer_invalidated = self
            .window_host
            .renderer
            .as_ref()
            .is_some_and(|renderer| renderer.is_invalidated());
        if occluded {
            self.tabs_state.pane_ui.smooth_scrolls.clear();
            self.set_display_link_running(false);
            self.release_offscreen_caches();
        } else if should_redraw_on_unoccluded(
            was_occluded,
            self.is_minimized(),
            self.window_host.flags.dirty
                || self.runtime_caches.timers.pty_pending_redraw
                || renderer_invalidated,
            self.has_any_active_animation()
                || (self.animations_enabled() && self.has_animated_agent_status()),
        ) {
            self.window_host.flags.dirty = false;
            self.runtime_caches.timers.pty_pending_redraw = false;
            self.request_redraw();
        }
    }

    pub(super) fn set_display_link_running(&mut self, running: bool) {
        #[cfg(target_os = "macos")]
        {
            if !running {
                if self.window_host.platform_state.display_link_running {
                    self.window_host.platform_state.display_link_running = false;
                    if let Some(link) = &mut self.window_host.platform_state.display_link {
                        link.set_running(false);
                    }
                }
                return;
            }
            if self.window_host.platform_state.display_link.is_none()
                && !self.window_host.platform_state.display_link_unavailable
                && let Some(window) = &self.window_host.window
            {
                let redraw_win = Arc::clone(window);
                self.window_host.platform_state.display_link = crate::macos::DisplayLink::new(window, move || {
                    redraw_win.request_redraw();
                });
                if self.window_host.platform_state.display_link.is_none() {
                    self.window_host.platform_state.display_link_unavailable = true;
                }
            }
            if let Some(link) = &mut self.window_host.platform_state.display_link
                && !self.window_host.platform_state.display_link_running
            {
                self.window_host.platform_state.display_link_running = true;
                link.set_running(true);
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = running;
    }

    /// 浮层小网格与 Toast（消息 / 上传进度）是否正在播放进出场动效。
    ///
    /// 供 [`Self::has_active_transition_animation`] 与 [`Self::next_wake`] 共用，避免帧调度与
    /// `DisplayLink` 判定失步；额外保留 20ms 尾帧缓冲以确保终帧落到最终状态。
    fn has_active_popup_animation(&self) -> bool {
        let settle = Duration::from_millis(20);
        let entering = [
            self.tabs_state.agent_panel.popover_entered.map(|(_, at)| at),
            self.tabs_state.agent_panel.session_history.entered_at,
            self.tabs_state.header_state.toast.error.is_some().then_some(self.tabs_state.header_state.toast.entered).flatten(),
            self.tabs_state.header_state.toolbar_entered.map(|(_, at)| at),
        ];
        let leaving = [
            self.tabs_state.agent_panel.popover_leaving.map(|(_, _, at)| at),
            self.tabs_state.header_state.toast.leaving.as_ref().map(|(_, _, _, at)| *at),
            self.tabs_state.header_state.toolbar_leaving.map(|(_, at)| at),
        ];
        let card_in = self
            .tabs_state
            .search_state
            .command_palette
            .as_ref()
            .is_some_and(|p| p.motion.is_entering(settle))
            || self
                .window_host
                .confirm
                .as_ref()
                .is_some_and(|c| c.motion.is_entering(settle));
        let card_out = self
            .tabs_state
            .search_state
            .command_palette_leaving
            .as_ref()
            .is_some_and(|g| g.is_active(settle))
            || self
                .window_host
                .confirm_leaving
                .as_ref()
                .is_some_and(|g| g.is_active(settle));
        card_in
            || card_out
            || entering
            .into_iter()
            .flatten()
            .any(|at| at.elapsed() < agent_panel::POPUP_IN + settle)
            || leaving
                .into_iter()
                .flatten()
                .any(|at| at.elapsed() < agent_panel::POPUP_OUT + settle)
            || self
                .transport_state.paste_state.upload_progress
                .as_deref()
                .and_then(paste::UploadProgress::visible_elapsed)
                .is_some_and(|vis| vis < agent_panel::POPUP_IN + settle)
    }

    /// 分类当前可见的转菊花/不确定态进度条来源（仅窗口可见且确实展示时返回）。
    fn spinner_targets(&self) -> SpinnerTargets {
        if self.is_hidden() {
            return SpinnerTargets::default();
        }
        let settings_visible = self.window_host.flags.is_settings_window || self.settings.open;
        let searching = self.settings.searching();
        #[cfg(target_os = "macos")]
        let shell_cmd_busy = self.settings.shell_command_busy;
        #[cfg(not(target_os = "macos"))]
        let shell_cmd_busy = false;
        let integration_busy = shell_cmd_busy || self.settings.agent_skill_busy;
        let indeterminate_download = matches!(
            self.settings.update_state,
            update::UpdateUiState::Downloading {
                total: None,
                installing: false,
                ..
            }
        );
        let about_indeterminate = indeterminate_download
            || matches!(self.settings.update_state, update::UpdateUiState::Checking);
        let toast_indeterminate = indeterminate_download
            && self.tabs_state.header_state.toast.error.is_some()
            && self.tabs_state.header_state.toast.tag == NoticeTag::UpdateDownload
            && self.tabs_state.header_state.toast.action.is_none()
            && self.tabs_state.header_state.toast.level == NoticeLevel::Info;
        let indeterminate_upload = self
            .transport_state
            .paste_state
            .upload_progress
            .as_deref()
            .is_some_and(|up| up.total == 0 && up.visible_elapsed().is_some());
        let header = matches!(
            self.runtime_caches.probes.pending_connect_menu,
            Some(super::ui_state::PendingConnectPopup::Header(_))
        ) || (self.runtime_caches.probes.agents_probe_started_at.is_some()
            && self.runtime_caches.probes.pending_new_agent_tab_menu.is_some());
        let inline_detecting = self.runtime_caches.probes.agents_probe_started_at.is_some()
            && self
                .tabs_state
                .agent_panel
                .inline_agent
                .active
                .as_ref()
                .is_some_and(|p| p.target_agent.is_none());
        let toast = toast_indeterminate || indeterminate_upload;
        let other = inline_detecting
            || (settings_visible
                && integration_busy
                && (self.settings.page == settings::Page::Integration || searching))
            || (settings_visible
                && about_indeterminate
                && (self.settings.page == settings::Page::About || searching));
        SpinnerTargets {
            header,
            toast,
            other,
        }
    }

    /// 当前窗口是否正显示按需后台探测转菊花或不确定态进度条（仅窗口未隐藏且实际可见时驱动动画，避免后台窗口空转）。
    fn has_visible_probe_spinner(&self) -> bool {
        self.spinner_targets().any()
    }

    /// 除「平滑滚动输出」与「滚动条淡入/淡出/加宽」以外，是否还有其他过渡动画在播放。
    fn has_other_transition_animation(&self) -> bool {
        if !self.animations_enabled() {
            return false;
        }
        if matches!(self.pointer.drag, Drag::None) {
            if self
                .tabs_state.header_state.hover_state.tooltip
                .leaving
                .as_ref()
                .is_some_and(|(_, _, _, at)| at.elapsed() < TOOLTIP_FADE)
            {
                return true;
            }
            if self
                .tabs_state.header_state.hover_state.tooltip
                .since
                .is_some_and(|s| s.elapsed() >= TOOLTIP_DELAY && self.tooltip_opacity() < 1.0)
            {
                return true;
            }
        }
        if self
            .tabs_state.agent_panel
            .motion
            .is_some_and(|(_, at)| at.elapsed() < agent_panel::SIDEBAR_ANIM)
            || self.has_active_popup_animation()
            || self.settings.has_active_animation()
        {
            return true;
        }
        self.tabs_state.pane_ui.external_writes
            .values()
            .any(|at| at.elapsed() < EXTERNAL_WRITE_FLASH)
            || self
                .tabs_state.pane_ui.bell_flashes
                .values()
                .any(|at| at.elapsed() < BELL_FLASH)
    }

    /// 当前是否有需要按原生刷新节奏推进的过渡动画（用于决定是否保持 `DisplayLink` 运行）。
    fn has_active_transition_animation(&self) -> bool {
        if !self.animations_enabled() {
            return false;
        }
        self.has_other_transition_animation()
            || self.runtime_caches.render_cache.scrollbars.has_active_animation()
            || (self.smooth_scroll_enabled()
                && !self.tabs_state.pane_ui.smooth_scrolls.is_empty())
    }

    /// 当前是否有可见的转菊花/不确定态进度条动画（单独按约 30fps 驱动，不占 `DisplayLink`）。
    fn has_active_spinner_animation(&self) -> bool {
        self.animations_enabled() && self.has_visible_probe_spinner()
    }

    /// 是否任意动画（过渡类或转菊花类）仍在进行。
    fn has_any_active_animation(&self) -> bool {
        self.has_active_transition_animation() || self.has_active_spinner_animation()
    }

    /// 调整 macOS 红绿灯按钮位置使其在顶栏中垂直居中，并按窗口更新红绿灯右沿偏移。
    pub(crate) fn place_traffic_lights(&mut self) {
        #[cfg(target_os = "macos")]
        if let Some(lights) = &self.window_host.platform_state.traffic_lights {
            let zoom = f64::from(self.config.ui_zoom.unwrap_or(100)) / 100.0;
            lights.set_zoom(zoom);
            lights.place();
        }
    }

    /// 当前是否正在绘制局部脏区帧（供视图层区域守门与命中表复用判定）。
    pub(crate) fn is_partial_frame(&self) -> bool {
        self.runtime_caches.render_cache.partial_frame
    }

    /// 清理已完成的浮层/提示退场状态，返回是否有状态被清理（供 `prepare_frame` 与 `next_wake` 共用）。
    fn expire_finished_leaving(&mut self, now: Instant) -> bool {
        let animations = self.animations_enabled();
        let expire_leaving = |at: Instant| !animations || now.duration_since(at) >= agent_panel::POPUP_OUT;
        let mut changed = false;
        if self.tabs_state.agent_panel.popover_leaving.is_some_and(|(_, _, at)| expire_leaving(at)) {
            self.tabs_state.agent_panel.popover_leaving = None;
            changed = true;
        }
        if self.tabs_state.header_state.toast.leaving.as_ref().is_some_and(|(_, _, _, at)| expire_leaving(*at)) {
            self.tabs_state.header_state.toast.leaving = None;
            changed = true;
        }
        if self.tabs_state.header_state.toolbar_leaving.is_some_and(|(_, at)| expire_leaving(at)) {
            self.tabs_state.header_state.toolbar_leaving = None;
            changed = true;
        }
        changed
    }

    /// 帧前状态推进：统一收口平滑滚动、设置动画收尾与退场状态过期。
    fn prepare_frame(&mut self, now: Instant) {
        self.tick_smooth_scrolls(now);
        let _ = self.settings.settle_animations();
        let _ = self.expire_finished_leaving(now);
    }

    /// 按刷新率合并高频 PTY 输出重绘；空闲首帧立即绘制以保持输入零延迟。
    ///
    /// `clean_pty` 为真表示本轮仅收到单个可见窗格的纯净局部 `FromHelper::Frame`，
    /// 保留 `scroll_blit` 增量规划资格；为假时强制升级整帧。
    pub(super) fn schedule_pty_redraw(&mut self, clean_pty: bool) {
        let now = Instant::now();
        if !clean_pty {
            self.runtime_caches.render_cache.scroll_blit.invalidate_content();
        }
        if self.window_host.flags.dirty {
            if matches!(
                self.runtime_caches.timers.frame_damage,
                frame_damage::FrameDamage::Partial(_)
            ) {
                // 已有顶栏/侧栏/滚动条局部脏区，叠加 PTY 更新时直接升级整帧，避免丢掉任一方脏区。
                self.runtime_caches.timers.frame_damage.mark_full();
                self.runtime_caches.render_cache.scroll_blit.invalidate_content();
            } else if !clean_pty {
                self.runtime_caches.timers.frame_damage.mark_full();
            }
            self.settings.invalidate_backdrop_pty(now);
            return;
        }
        if let Some(last) = self.runtime_caches.render_cache.window_cache.last_draw {
            let next = last + self.pty_frame_interval();
            if now < next {
                self.settings.invalidate_backdrop_pty(now);
                if self.has_display_link() {
                    self.runtime_caches.timers.pty_pending_redraw = true;
                    self.set_display_link_running(true);
                }
                if !self.has_display_link() {
                    self.runtime_caches.timers.pty_pending_redraw = false;
                    self.runtime_caches.timers.pty_redraw_at =
                        Some(self.runtime_caches.timers.pty_redraw_at.map_or(next, |cur| cur.min(next)));
                }
                return;
            }
        }
        self.runtime_caches.timers.pty_redraw_at = None;
        self.runtime_caches.timers.pty_pending_redraw = false;
        self.request_redraw_with(perf::RedrawCause::Pty);
    }


    /// 为不透明主窗口声明本帧由 renderer 背景填充 pass 一并绘制的窗格底色；透明模式或设置窗口清空。
    fn prepare_pane_base_layer(&mut self, renderer: &mut Renderer) {
        let mut base = std::mem::take(&mut self.runtime_caches.render_cache.scratch.base_surfaces);
        base.clear();
        if !renderer.is_transparent()
            && !self.window_host.flags.is_settings_window
            && self.tabs_state.tabs.get(self.tabs_state.active).is_some()
        {
            let pane_bg = self.pane_surface_bg(self.theme_state.terminal_palette.editor_bg);
            if pane_bg.a >= 1.0 {
                let (rects, _) = self.active_pane_layout();
                base.extend(rects.into_iter().flatten().map(|rect| (rect, pane_bg)));
            }
        }
        renderer.base_next_frame(&base);
        self.runtime_caches.render_cache.scratch.base_surfaces = base;
    }

    /// 绘制当前帧（委托 `crate::view::draw`）。
    pub fn redraw(&mut self) {
        self.refresh_minimized();
        self.sync_renderer_visibility();
        // 任何提前返回（隐藏/DisplayLink 停摆/PTY 推迟）都应丢弃过期局部脏区，避免泄漏到下一真正绘制的帧。
        let mut pending_damage = std::mem::take(&mut self.runtime_caches.timers.frame_damage);
        self.runtime_caches.timers.retry_redraw_at = None;
        if self.is_hidden() {
            self.blink.only_redraw = false;
            self.runtime_caches.render_cache.scroll_blit.reset_baseline();
            self.set_display_link_running(false);
            self.runtime_caches.timers.pty_redraw_at = None;
            if self.runtime_caches.timers.pty_pending_redraw {
                self.window_host.flags.dirty = true;
                self.runtime_caches.timers.pty_pending_redraw = false;
            } else if self.is_minimized() {
                self.window_host.flags.dirty = false;
            }
            return;
        }
        #[cfg(target_os = "macos")]
        if self.window_host.platform_state.display_link_running
            && !self.window_host.flags.dirty
            && !self.runtime_caches.timers.pty_pending_redraw
            && !self.has_active_transition_animation()
        {
            self.set_display_link_running(false);
            return;
        }
        #[cfg(target_os = "macos")]
        if self.window_host.platform_state.display_link_running
            && !self.window_host.flags.dirty
            && self.runtime_caches.timers.pty_pending_redraw
            && !self.has_active_transition_animation()
            && let Some(last) = self.runtime_caches.render_cache.window_cache.last_draw
            && should_defer_pty_vsync(
                Instant::now().saturating_duration_since(last),
                self.pty_frame_interval(),
            )
        {
            return;
        }
        #[cfg(target_os = "macos")]
        let (frame_dirty_before_draw, display_link_animation_tick) = {
            let frame_dirty_before_draw = self.window_host.flags.dirty;
            let pty_pending_before_draw = self.runtime_caches.timers.pty_pending_redraw;
            (
                frame_dirty_before_draw,
                self.window_host.platform_state.display_link_running
                    && !frame_dirty_before_draw
                    && !pty_pending_before_draw,
            )
        };
        #[cfg(not(target_os = "macos"))]
        let (frame_dirty_before_draw, display_link_animation_tick) =
            (self.window_host.flags.dirty, false);
        let pty_tick = std::mem::take(&mut self.runtime_caches.timers.pty_pending_redraw);
        let frame_start = Instant::now();
        self.prepare_frame(frame_start);
        let t_redraw = self.runtime_caches.render_cache.perf.is_some().then_some(frame_start);
        if pty_tick
            && !self.window_host.flags.dirty
            && let Some(perf) = &mut self.runtime_caches.render_cache.perf
        {
            perf.record_request(false, perf::RedrawCause::Pty);
        }
        self.window_host.flags.dirty = false;
        self.runtime_caches.timers.pty_redraw_at = None;
        let Some(mut renderer) = self.window_host.renderer.take() else {
            return;
        };
        let scale = renderer.scale();
        let win_size = renderer.logical_size();
        self.window_host.window_geometry.window_size = win_size;
        let window_rect = Rect::new(0.0, 0.0, win_size.0, win_size.1);
        let renderer_invalidated = renderer.is_invalidated();
        if renderer_invalidated {
            self.runtime_caches.render_cache.scroll_blit.reset_baseline();
        }
        let partial_blink = self.blink.only_redraw
            && !pty_tick
            && !renderer_invalidated
            && !self.has_any_active_animation()
            && !self.has_blocking_overlay_for_partial_damage()
            && !self.blink.rects.borrow().is_empty();
        let pre_snapshots = (!renderer_invalidated && !partial_blink)
            .then(|| self.collect_pane_snapshots(scale))
            .flatten();
        let other_anim = self.has_other_transition_animation();
        let scrollbar_anim = self.animations_enabled()
            && self.runtime_caches.render_cache.scrollbars.has_active_animation();
        let spinner_anim = self.has_active_spinner_animation();
        let can_try_scroll_blit = !renderer_invalidated
            && !partial_blink
            && !other_anim
            && !spinner_anim
            && !matches!(pending_damage, frame_damage::FrameDamage::Partial(_))
            && pre_snapshots.is_some();
        let allow_skip_frame = display_link_animation_tick
            && !frame_dirty_before_draw
            && !pty_tick
            && !other_anim
            && !scrollbar_anim
            && !spinner_anim;
        let scroll_blit_plan = if can_try_scroll_blit
            && let Some(snaps) = pre_snapshots.as_deref()
        {
            self.plan_scroll_or_pty_blit(scale, window_rect, allow_skip_frame, snaps)
        } else {
            scroll_blit::ScrollBlitPlan::Fallback
        };
        if matches!(scroll_blit_plan, scroll_blit::ScrollBlitPlan::SkipFrame) {
            self.window_host.renderer = Some(renderer);
            self.runtime_caches.render_cache.scroll_blit.content_invalidated = false;
            self.runtime_caches.render_cache.scroll_blit.pending_pty =
                scroll_blit::PendingPtyDamage::None;
            #[cfg(target_os = "macos")]
            if self.window_host.platform_state.display_link_running
                && !self.has_active_transition_animation()
            {
                self.set_display_link_running(false);
            }
            return;
        }
        let mut scroll_blit_cursor_sync: Option<(Option<Rect>, Option<Rect>)> = None;
        let is_partial = if let scroll_blit::ScrollBlitPlan::Partial {
            scroll,
            damage,
            active_cursor,
            active_ime_cursor,
        } = scroll_blit_plan
        {
            self.blink.only_redraw = false;
            self.blink.rects.borrow_mut().clear();
            if let Some((area, dy)) = scroll {
                renderer.scroll_next_frame(area, 0.0, dy);
            }
            for rect in damage.iter() {
                renderer.damage_next_frame(*rect);
            }
            scroll_blit_cursor_sync = Some((active_cursor, active_ime_cursor));
            true
        } else {
            let resolved_damage = if renderer_invalidated {
                pending_damage.mark_full();
                self.blink.only_redraw = false;
                self.blink.rects.borrow_mut().clear();
                frame_damage::ResolvedDamage::Full
            } else if partial_blink {
                let mut d = frame_damage::FrameDamage::None;
                for &rect in self.blink.rects.borrow().iter() {
                    d.add_rect(rect);
                }
                d.resolve(window_rect)
            } else {
                self.blink.only_redraw = false;
                self.blink.rects.borrow_mut().clear();
                if pty_tick {
                    pending_damage.mark_full();
                } else if pending_damage.is_none() {
                    if display_link_animation_tick
                        && !other_anim
                        && !spinner_anim
                        && self.tabs_state.pane_ui.smooth_scrolls.is_empty()
                        && scrollbar_anim
                        && !self.has_blocking_overlay_for_partial_damage()
                        && let Some(rects) = self
                            .runtime_caches
                            .render_cache
                            .scrollbars
                            .active_animation_damage_rects()
                    {
                        for &rect in rects.iter() {
                            pending_damage.add_rect(rect);
                        }
                    } else if display_link_animation_tick && self.can_damage_body_only_for_smooth_scroll() {
                        pending_damage.add_rect(self.body_rect());
                    } else if let Some(card) = self.settings_card_only_damage_rect(scale) {
                        pending_damage.add_rect(card);
                    }
                }
                pending_damage.resolve(window_rect)
            };
            match resolved_damage {
                frame_damage::ResolvedDamage::Partial(rects) => {
                    for rect in rects.iter() {
                        renderer.damage_next_frame(*rect);
                    }
                    true
                }
                frame_damage::ResolvedDamage::Full => false,
            }
        };
        // 设置浮层复用背景快照时仅做光栅层卡片裁剪，仍允许视图层更新输入法光标、滚动条与设置页命中表。
        let view_partial = is_partial && !self.settings.open && !self.window_host.flags.is_settings_window;
        #[cfg(all(unix, not(target_os = "macos")))]
        if let (Some(window), Some(shadow)) = (
            self.window_host.window.as_deref(),
            self.window_host.platform_state.wayland_shadow.as_mut(),
        ) {
            let visible = !window.is_maximized() && window.fullscreen().is_none();
            shadow.sync(window, self.theme_state.palette.dark, visible);
        }
        let prev_toast_rect = self.runtime_caches.render_cache.toast_damage_rect;
        self.prepare_pane_base_layer(&mut renderer);
        self.runtime_caches.render_cache.partial_frame = view_partial;
        let t_draw = t_redraw.map(|_| Instant::now());
        let drawn = renderer.draw(|frame| {
            crate::view::draw(self, frame);
        });
        let draw_us = t_draw.map_or(0, |t| t.elapsed().as_micros() as u64);
        self.runtime_caches.render_cache.partial_frame = false;
        let reclaimed = renderer.take_reclaimed();
        if reclaimed > 0 {
            renderer.invalidate();
        }
        self.window_host.renderer = Some(renderer);
        if reclaimed > 0 {
            self.runtime_caches.render_cache.scroll_blit.reset_baseline();
            self.window_host.flags.dirty = true;
            self.request_redraw();
        }
        if !drawn {
            // 呈现缓冲正忙，保留 dirty 并升级为整帧在下一刷新周期重试，避免事件帧丢失。
            self.blink.only_redraw = false;
            self.runtime_caches.render_cache.scroll_blit.reset_baseline();
            self.window_host.flags.dirty = true;
            if let Some(perf) = &mut self.runtime_caches.render_cache.perf {
                perf.record_skipped();
            }
            if self.has_display_link() {
                self.set_display_link_running(true);
            }
            self.runtime_caches.timers.retry_redraw_at = Some(frame_start + self.frame_interval());
            return;
        }
        // 局部帧中若 Toast 文案变化导致尺寸改变，补一帧整帧同步重建 `header_hits` 与边缘像素。
        if view_partial
            && reclaimed == 0
            && self.runtime_caches.render_cache.toast_damage_rect != prev_toast_rect
        {
            self.request_redraw();
        }
        if let Some((active_cursor, active_ime_cursor)) = scroll_blit_cursor_sync {
            let mut blink_rects = self.blink.rects.borrow_mut();
            blink_rects.clear();
            if let Some(cursor) = active_cursor {
                blink_rects.push(cursor.inset(-1.0, -1.0));
            }
            drop(blink_rects);
            self.ime.cursor = active_ime_cursor;
        }
        if reclaimed == 0 {
            let post_snapshots = self.collect_pane_snapshots(scale);
            let sb = &mut self.runtime_caches.render_cache.scroll_blit;
            sb.scale = scale;
            sb.active_tab = self.tabs_state.active;
            sb.window_size = win_size;
            sb.content_invalidated = false;
            sb.pending_pty = scroll_blit::PendingPtyDamage::None;
            if let Some(panes) = post_snapshots {
                sb.valid = true;
                sb.panes = panes;
            } else {
                sb.valid = false;
                sb.panes.clear();
            }
        }
        self.runtime_caches.render_cache.window_cache.last_draw = Some(frame_start);
        self.blink.only_redraw = false;
        let ime_allowed = self.takes_ime();
        #[cfg(all(unix, not(target_os = "macos")))]
        if self.window_host.platform_state.xim_proxy.is_none() {
            let wake = Arc::clone(&self.window_host.wake);
            self.window_host.platform_state.xim_proxy =
                Some(crate::winc::WindowProxy::new(move |_| wake()));
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        let xim_handled = if let Some(window) = &self.window_host.window {
            let switched = self.ime.last_focus != Some(self.focus);
            self.ime.last_focus = Some(self.focus);
            let zoom = self.ui_zoom_factor();
            let area = ime_allowed.then_some(self.ime.cursor).flatten().map(|rect| {
                Rect::new(
                    rect.x * zoom,
                    rect.y * zoom,
                    rect.w.max(1.0) * zoom,
                    rect.h.max(1.0) * zoom,
                )
            });
            let xim_proxy = self.window_host.platform_state.xim_proxy.as_ref();
            crate::x11::xim::sync(window, xim_proxy, ime_allowed, area, switched)
        } else {
            false
        };
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        let xim_handled = false;
        if !ime_allowed {
            self.ime.last_cursor = None;
            self.ime.preedit.clear();
            self.ime.field_preedit.clear();
            self.ime.preedit_cursor = None;
        }
        if xim_handled {
            self.ime.allowed = None;
            self.ime.last_cursor = None;
        } else {
            if self.ime.allowed != Some(ime_allowed) {
                self.ime.allowed = Some(ime_allowed);
                if let Some(window) = &self.window_host.window {
                    window.set_ime_allowed(ime_allowed);
                }
            }
            if self.window_host.flags.focused
                && ime_allowed
                && self.ime.cursor != self.ime.last_cursor
            {
                self.ime.last_cursor = self.ime.cursor;
                if let (Some(window), Some(rect)) = (&self.window_host.window, self.ime.cursor) {
                    let zoom = f64::from(self.ui_zoom_factor());
                    window.set_ime_cursor_area(
                        LogicalPosition::new(f64::from(rect.x) * zoom, f64::from(rect.y) * zoom),
                        LogicalSize::new(
                            f64::from(rect.w.max(1.0)) * zoom,
                            f64::from(rect.h.max(1.0)) * zoom,
                        ),
                    );
                }
            }
        }
        self.send_visible_credits();
        #[cfg(target_os = "macos")]
        self.publish_selection();
        #[cfg(target_os = "macos")]
        if self.window_host.platform_state.display_link_running
            && !pty_tick
            && !self.has_active_transition_animation()
        {
            self.set_display_link_running(false);
        }
        if let Some(start) = t_redraw {
            let redraw_us = start.elapsed().as_micros() as u64;
            let frame_interval = self.frame_interval();
            let (panes, rows) = self.tabs_state.tabs.get(self.tabs_state.active).map_or((0, 0), |tab| {
                (tab.pane_count(), tab.panes().map(|p| p.grid_rows()).sum())
            });
            if let Some(perf) = &mut self.runtime_caches.render_cache.perf {
                perf.record_frame(draw_us, redraw_us, frame_interval, is_partial, panes, rows);
            }
        }
    }

    /// 返回下次需要唤醒的时刻（光标闪烁、光标沉降、拖选自动滚动、IPC 等待超时等）。
    pub fn next_wake(&mut self) -> Option<Instant> {
        let now = Instant::now();
        let mut due: Option<Instant> = None;
        let mut redraw = false;

        if let Some(renderer) = self.window_host.renderer.as_mut() {
            let mut next = renderer.purgeable_at();
            if next.is_some_and(|time| now >= time) {
                renderer.make_idle_purgeable();
                next = renderer.purgeable_at();
            }
            if let Some(time) = next {
                due = Some(due.map_or(time, |d| d.min(time)));
            }
        }

        if !self.runtime_caches.request_state.ipc_waiters.is_empty() {
            // 原地移除超时项；没有超时时不分配也不重排整个队列。
            let mut i = 0;
            while i < self.runtime_caches.request_state.ipc_waiters.len() {
                let deadline = self.runtime_caches.request_state.ipc_waiters[i].deadline;
                if now >= deadline {
                    let waiter = self.runtime_caches.request_state.ipc_waiters.swap_remove(i);
                    let _ = waiter.reply.send(crate::ipc::json_error("wait_timeout"));
                } else {
                    due = Some(due.map_or(deadline, |d| d.min(deadline)));
                    i += 1;
                }
            }
        }

        if let Some((_, _, at)) = self.runtime_caches.pending_ssh_drops {
            if now >= at {
                self.flush_pending_ssh_drops();
                redraw = true;
            } else {
                due = Some(due.map_or(at, |d| d.min(at)));
            }
        }
        if let Some(at) = self.runtime_caches.agent_panel_inval_due {
            if now >= at {
                self.runtime_caches.agent_panel_inval_due = None;
                self.invalidate_agent_panel_cache();
                self.runtime_caches.last_agent_panel_frame_inval = Some(now);
                let outcome = self.sync_agent_snapshots();
                if outcome.needs_redraw(
                    self.tabs_state.agent_panel.open || self.tabs_state.agent_panel.popover_anchor.is_some(),
                ) {
                    redraw = true;
                }
            } else {
                due = Some(due.map_or(at, |d| d.min(at)));
            }
        }
        if !self.runtime_caches.approve_cooldowns.is_empty() {
            let before = self.runtime_caches.approve_cooldowns.len();
            self.runtime_caches.approve_cooldowns.retain(|_, &mut until| now < until);
            if self.runtime_caches.approve_cooldowns.len() != before {
                redraw = true;
            }
            if let Some(next_cd) = self.runtime_caches.approve_cooldowns.values().copied().min() {
                due = Some(due.map_or(next_cd, |d| d.min(next_cd)));
            }
        }

        if self.tabs_state.header_state.toast.error.is_some() && !self.tabs_state.tabs.is_empty() {
            // 带恢复动作的 Toast 不自动消失（包括 OSC 52 写入许可这类 Info 级提示），
            // 避免 6–20 秒后唯一入口丢失；用户执行动作、点关闭或后续提示替换时再清除。
            let persistent_action = self.tabs_state.header_state.toast.action.is_some();
            if !persistent_action {
                let hovered_toast = matches!(
                    self.tabs_state.header_state.hover_state.hover,
                    Some(HeaderHit::Toast | HeaderHit::DismissError | HeaderHit::ErrorAction)
                );
                let until = self
                    .tabs_state.header_state.toast
                    .until
                    .get_or_insert_with(|| now + Duration::from_secs(6));
                if hovered_toast {
                    let min_until = now + Duration::from_secs(2);
                    if *until < min_until {
                        *until = min_until;
                    }
                    let next = *until;
                    due = Some(due.map_or(next, |d| d.min(next)));
                } else if now >= *until {
                    self.dismiss_notice();
                    redraw = true;
                } else {
                    let next = *until;
                    due = Some(due.map_or(next, |d| d.min(next)));
                }
            }
        } else if self.tabs_state.header_state.toast.error.is_none() {
            self.tabs_state.header_state.toast.until = None;
            self.tabs_state.header_state.toast.action = None;
        }
        let animations = self.animations_enabled();
        let scrollbar_hold_expired = self
            .runtime_caches
            .render_cache
            .scrollbars
            .expire_holds(now, animations);
        if let Some(sb_wake) = self.runtime_caches.render_cache.scrollbars.next_hold_wake() {
            due = Some(due.map_or(sb_wake, |d| d.min(sb_wake)));
        }
        if let Some(up) = &self.transport_state.paste_state.upload_progress {
            if !up.visible() {
                let show_at = up.started_at + paste::PROGRESS_SHOW_DELAY;
                if now >= show_at {
                    redraw = true;
                } else {
                    due = Some(due.map_or(show_at, |d| d.min(show_at)));
                }
            } else if self.runtime_caches.render_cache.toast_damage_rect.is_none()
                && !self.tabs_state.tabs.is_empty()
            {
                // 延迟显现期刚过且尚未绘制过上传卡片（含关闭动效模式），确保首次立即显示。
                redraw = true;
            }
        }

        if let Some(at) = self.runtime_caches.timers.retry_redraw_at {
            if now >= at {
                self.runtime_caches.timers.retry_redraw_at = None;
                if self.window_host.flags.dirty {
                    if !self.is_hidden()
                        && let Some(window) = &self.window_host.window
                    {
                        window.request_redraw();
                    }
                } else {
                    redraw = true;
                }
            } else {
                due = Some(due.map_or(at, |d| d.min(at)));
            }
        }

        if let Some(at) = self.runtime_caches.timers.frame_due {
            if now >= at {
                self.runtime_caches.timers.frame_due = None;
                self.note_window_frame();
                self.mark_state_dirty();
            } else {
                due = Some(due.map_or(at, |d| d.min(at)));
            }
        }

        if let Some(at) = self.runtime_caches.timers.state_save_due {
            if now >= at {
                self.runtime_caches.timers.state_save_due = None;
                if !self.tabs_state.tabs.is_empty() {
                    self.save_state();
                }
            } else {
                due = Some(due.map_or(at, |d| d.min(at)));
            }
        }

        if let Some(at) = self.runtime_caches.timers.config_save_due {
            if now >= at {
                self.runtime_caches.timers.config_save_due = None;
                // 权威配置由外壳在合并设置后统一原子落盘；窗口防抖计时器只做清理，
                // 不再用本窗口快照写 config.json（否则会覆盖其他窗口已合并的字段）。
            } else {
                due = Some(due.map_or(at, |d| d.min(at)));
            }
        }

        if let Some(at) = self.poll_deferred_tab_spawns(now) {
            due = Some(due.map_or(at, |d| d.min(at)));
        }

        if let Some(at) = self.runtime_caches.timers.prefs_save_due {
            if now >= at {
                self.runtime_caches.timers.prefs_save_due = None;
                // 偏好/`hc` 与 Config 同属外壳权威快照；窗口本地不再整节写盘（见 prefs.rs）。
            } else {
                due = Some(due.map_or(at, |d| d.min(at)));
            }
        }

        if matches!(self.pointer.drag, Drag::Select)
            && let Some(at) = self.runtime_caches.timers.auto_scroll_at
        {
            if now >= at {
                let grid = self.grid_rect_for(self.active_pane_rect());
                let (mx, my) = self.pointer.input_state.mouse;
                let delta = if my < grid.y {
                    ((grid.y - my) / self.theme_state.fonts.terminal_line_height.max(1.0))
                        .clamp(1.0, 5.0)
                } else if my > grid.bottom() {
                    -((my - grid.bottom()) / self.theme_state.fonts.terminal_line_height.max(1.0))
                        .clamp(1.0, 5.0)
                } else {
                    0.0
                };
                if delta.abs() > 0.0 {
                    if let Some(tab) = self.tabs_state.tabs.get_mut(self.tabs_state.active) {
                        let (pos, _) = tab.scroll_position();
                        tab.set_scroll_position(pos + f64::from(delta));
                    }
                    if let Some(point) = self.point_at(mx, my.clamp(grid.y, grid.bottom()))
                        && let Some(tab) = self.tabs_state.tabs.get_mut(self.tabs_state.active)
                        && let Some(sel) = &mut tab.selection
                    {
                        sel.head = point;
                    }
                    self.fetch_missing_history();
                    let next = now + Duration::from_millis(40);
                    self.runtime_caches.timers.auto_scroll_at = Some(next);
                    due = Some(due.map_or(next, |d| d.min(next)));
                    redraw = true;
                } else {
                    self.runtime_caches.timers.auto_scroll_at = None;
                }
            } else {
                due = Some(due.map_or(at, |d| d.min(at)));
            }
        }

        let animation_interval = self.frame_interval();
        if self.settings.settle_animations() {
            redraw = true;
        }
        let use_display_link = self.has_display_link();
        let mut run_display_link = self.runtime_caches.timers.pty_pending_redraw;
        let mut anim_running = false;
        let mut scrollbar_only_redraw = false;
        let mut smooth_only_redraw = false;
        let mut spinner_header_only_redraw = false;
        let mut spinner_toast_only_redraw = false;
        let mut agent_status_only_redraw = false;

        if let Some((_, at)) = self.tabs_state.agent_panel.motion {
            if !animations || now.duration_since(at) >= agent_panel::SIDEBAR_ANIM {
                self.tabs_state.agent_panel.motion = None;
                self.sync_terminal_sizes();
                redraw = true;
            } else {
                anim_running = true;
            }
        }

        if self.expire_finished_leaving(now) {
            redraw = true;
        }
        let scrollbar_animating = animations
            && self.runtime_caches.render_cache.scrollbars.has_active_animation();
        if animations && (self.has_active_popup_animation() || self.settings.has_active_animation()) {
            anim_running = true;
        }
        if scrollbar_animating || scrollbar_hold_expired {
            if scrollbar_animating && use_display_link {
                run_display_link = true;
            } else {
                scrollbar_only_redraw = true;
                if scrollbar_animating {
                    let next = now + animation_interval;
                    due = Some(due.map_or(next, |d| d.min(next)));
                }
            }
        }
        if !self.tabs_state.pane_ui.smooth_scrolls.is_empty() && self.tick_smooth_scrolls(now) {
            if !self.tabs_state.pane_ui.smooth_scrolls.is_empty() && self.smooth_scroll_enabled() {
                if use_display_link {
                    run_display_link = true;
                } else {
                    let delay = self.frame_interval();
                    let next = self
                        .runtime_caches
                        .render_cache
                        .window_cache
                        .last_draw
                        .map_or(now, |last| last + delay);
                    if now >= next {
                        smooth_only_redraw = true;
                        let after = now + delay;
                        due = Some(due.map_or(after, |d| d.min(after)));
                    } else {
                        due = Some(due.map_or(next, |d| d.min(next)));
                    }
                }
            } else {
                smooth_only_redraw = true;
            }
        }
        if anim_running {
            if use_display_link {
                run_display_link = true;
            } else {
                let next = now + animation_interval;
                due = Some(due.map_or(next, |d| d.min(next)));
                redraw = true;
            }
        }
        // 转菊花/不确定进度条仅在没有任何过渡动画时，单独按约 30fps 驱动（与 Winc `SPIN_INTERVAL` 一致）；
        // 若已有过渡动画（含 `DisplayLink` 原生高刷路径），转菊花随过渡帧一起刷新，不再叠加额外定时重绘。
        if self.has_active_spinner_animation()
            && !self.has_active_transition_animation()
            && !run_display_link
            && self.runtime_caches.timers.pty_redraw_at.is_none()
        {
            let delay = animation_interval.max(SPINNER_FRAME_INTERVAL);
            let next = self
                .runtime_caches
                .render_cache
                .window_cache
                .last_draw
                .map_or(now, |last| last + delay);
            if now >= next {
                if let Some((header_only, toast_only)) = self.partial_spinner_targets() {
                    spinner_header_only_redraw = header_only;
                    spinner_toast_only_redraw = toast_only;
                } else {
                    redraw = true;
                }
                let after = now + delay;
                due = Some(due.map_or(after, |d| d.min(after)));
            } else {
                due = Some(due.map_or(next, |d| d.min(next)));
            }
        }

        let hidden = self.is_hidden();

        if self.settings.open && self.settings.about_logo_at.is_some() {
            if !animations || self.settings.about_logo_build().is_none() {
                self.settings.about_logo_at = None;
                redraw = true;
            } else if self.window_host.flags.focused
                && !hidden
                && let Some(delay) = self.settings.about_logo_next_delay()
            {
                let next = self.runtime_caches.render_cache.window_cache.last_draw.map_or(now, |last| last + delay);
                if now >= next {
                    redraw = true;
                    let after = now + delay;
                    due = Some(due.map_or(after, |d| d.min(after)));
                } else {
                    due = Some(due.map_or(next, |d| d.min(next)));
                }
            }
        }

        if should_schedule_agent_anim_wake(
            animations,
            self.is_minimized(),
            self.runtime_caches.render_cache.window_cache.occluded,
            self.has_visible_animated_agent_status(),
        ) {
            let delay = agent_panel::agent_status_anim_interval(self.window_host.flags.focused);
            let next = self.runtime_caches.render_cache.window_cache.last_draw.map_or(now, |last| last + delay);
            if now >= next {
                agent_status_only_redraw = true;
                let after = now + delay;
                due = Some(due.map_or(after, |d| d.min(after)));
            } else {
                due = Some(due.map_or(next, |d| d.min(next)));
            }
        }

        if matches!(self.pointer.drag, Drag::None) {
            if let Some(since) = self.tabs_state.header_state.hover_state.tooltip.since {
                let show_at = since + TOOLTIP_DELAY;
                if now < show_at {
                    due = Some(due.map_or(show_at, |d| d.min(show_at)));
                } else {
                    if !self.tabs_state.header_state.hover_state.tooltip.shown {
                        self.tabs_state.header_state.hover_state.tooltip.shown = true;
                        redraw = true;
                    }
                    if self.tooltip_opacity() < 1.0 {
                        if use_display_link {
                            run_display_link = true;
                        } else {
                            let next = now + animation_interval;
                            due = Some(due.map_or(next, |d| d.min(next)));
                            redraw = true;
                        }
                    }
                }
            }
            if let Some((_, _, _, at)) = &self.tabs_state.header_state.hover_state.tooltip.leaving {
                if !animations || now.duration_since(*at) >= TOOLTIP_FADE {
                    self.tabs_state.header_state.hover_state.tooltip.leaving = None;
                    redraw = true;
                } else if use_display_link {
                    run_display_link = true;
                } else {
                    let next = now + animation_interval;
                    due = Some(due.map_or(next, |d| d.min(next)));
                    redraw = true;
                }
            }
        }
        for (map, duration) in [
            (&mut self.tabs_state.pane_ui.external_writes, EXTERNAL_WRITE_FLASH),
            (&mut self.tabs_state.pane_ui.bell_flashes, BELL_FLASH),
        ] {
            let (r, dl, exp) = tick_flash_map(
                map,
                duration,
                now,
                animation_interval,
                animations,
                use_display_link,
            );
            redraw |= r;
            run_display_link |= dl;
            if let Some(t) = exp {
                due = Some(due.map_or(t, |d| d.min(t)));
            }
        }

        if hidden {
            run_display_link = false;
        }
        if use_display_link {
            self.set_display_link_running(run_display_link);
            if run_display_link && !self.has_display_link() {
                let next = now + animation_interval;
                due = Some(due.map_or(next, |d| d.min(next)));
                redraw = true;
            }
        }

        if let Some(find) = &self.tabs_state.search_state.find {
            let needs_tick = find.scan.is_some()
                || (find.stale && find.refreshed.is_none_or(|t| now >= t + FIND_REFRESH));
            if needs_tick {
                let (find_changed, more) = self.find_tick();
                if find_changed {
                    redraw = true;
                }
                if more {
                    let next = now + Duration::from_millis(1);
                    due = Some(due.map_or(next, |d| d.min(next)));
                }
            }
            if let Some(find) = &self.tabs_state.search_state.find
                && find.scan.is_none()
                && find.stale
            {
                let at = find.refreshed.map_or(now, |t| t + FIND_REFRESH);
                due = Some(due.map_or(at, |d| d.min(at)));
            }
        }

        for tab in &mut self.tabs_state.tabs {
            if let Some(at) = tab.settle.map(|t| t + SETTLE) {
                if now >= at {
                    tab.settle = None;
                    redraw = true;
                } else {
                    due = Some(due.map_or(at, |d| d.min(at)));
                }
            }
        }

        let mut redraw_pty = false;
        if let Some(at) = self.runtime_caches.timers.pty_redraw_at {
            if now >= at {
                self.runtime_caches.timers.pty_redraw_at = None;
                redraw_pty = true;
            } else {
                due = Some(due.map_or(at, |d| d.min(at)));
            }
        }

        let needs_blink = self.window_host.flags.focused
            && !hidden
            && match self.focus {
                Focus::Terminal => {
                    !self.settings.open
                        && self.tabs_state.tabs.get(self.tabs_state.active).is_some_and(|t| {
                            t.cursor.visible
                                && t.ended.is_none()
                                && self.terminal_cursor(t.cursor).1
                        })
                }
                Focus::Find
                | Focus::CommandPalette
                | Focus::Rename
                | Focus::InlineAgent
                | Focus::SettingsField(_) => true,
                Focus::AgentPanel | Focus::ShortcutRecord => false,
            };
        let mut blink_redraw = false;
        if needs_blink {
            if now >= self.blink.at {
                self.blink.visible = !self.blink.visible;
                self.blink.at = now + BLINK;
                blink_redraw = true;
            }
            due = Some(due.map_or(self.blink.at, |d| d.min(self.blink.at)));
        } else if !self.blink.visible {
            self.blink.visible = true;
            blink_redraw = true;
        }

        if let Some(perf) = &mut self.runtime_caches.render_cache.perf {
            perf.maybe_report(now);
        }
        if redraw_pty {
            self.request_redraw_with(perf::RedrawCause::Pty);
        } else if redraw {
            self.request_redraw_with(perf::RedrawCause::Timer);
        } else if smooth_only_redraw
            && !spinner_header_only_redraw
            && !spinner_toast_only_redraw
            && !agent_status_only_redraw
            && !blink_redraw
        {
            // 非 DisplayLink 路径上的纯平滑滚动帧（含伴随滚动条过渡）：保留 `scroll_blit` 基线，交由 `redraw()` 走 `scroll_next_frame`。
            self.request_scroll_redraw(perf::RedrawCause::Timer);
        } else if smooth_only_redraw
            || scrollbar_only_redraw
            || spinner_header_only_redraw
            || spinner_toast_only_redraw
            || agent_status_only_redraw
        {
            let pty_pending = self.runtime_caches.timers.pty_pending_redraw;
            if blink_redraw
                || ((spinner_header_only_redraw
                    || spinner_toast_only_redraw
                    || agent_status_only_redraw)
                    && pty_pending)
            {
                self.request_redraw_with(perf::RedrawCause::Timer);
            } else {
                let mut combined = frame_damage::FrameDamage::None;
                if smooth_only_redraw {
                    if self.smooth_body_damage_safe_for_frame() {
                        combined.add_rect(self.body_rect());
                    } else {
                        combined.mark_full();
                    }
                }
                if scrollbar_only_redraw {
                    if !self.has_blocking_overlay_for_partial_damage()
                        && let Some(rects) = self
                            .runtime_caches
                            .render_cache
                            .scrollbars
                            .active_animation_damage_rects()
                    {
                        for &rect in rects.iter() {
                            combined.add_rect(rect);
                        }
                    } else {
                        combined.mark_full();
                    }
                }
                if spinner_header_only_redraw {
                    let width = self.window_host.window_geometry.window_size.0;
                    combined.add_rect(Rect::new(0.0, 0.0, width, HEADER_HEIGHT));
                }
                if spinner_toast_only_redraw {
                    if let Some(toast_rect) = self.runtime_caches.render_cache.toast_damage_rect {
                        combined.add_rect(toast_rect);
                    } else {
                        combined.mark_full();
                    }
                }
                if agent_status_only_redraw && !self.add_agent_status_damage(&mut combined) {
                    combined.mark_full();
                }
                match combined {
                    frame_damage::FrameDamage::Partial(rects) => self.request_damage_rects(rects.as_slice()),
                    frame_damage::FrameDamage::Full => self.request_redraw_with(perf::RedrawCause::Timer),
                    frame_damage::FrameDamage::None => {}
                }
            }
        } else if blink_redraw {
            self.request_blink_redraw();
        }
        due
    }

    /// 请求一次定时重绘并合并局部脏区：
    /// - 尚未标脏时以局部脏区发起绘制且保留 `scroll_blit` 基线；
    /// - 已有局部脏区时继续安全合并（若超 3 槽升级 `Full` 则同步失效 `scroll_blit`）；
    /// - 若本帧已有待绘的闪烁帧或 `Full` 脏区（如叠加在滚屏/PTY 帧上），升级为整帧并失效 `scroll_blit`，
    ///   避免丢掉任一方局部更新。
    pub(super) fn request_damage_rects(&mut self, rects: &[Rect]) {
        if rects.is_empty() {
            return;
        }
        let was_dirty = self.window_host.flags.dirty;
        if !was_dirty {
            self.request_redraw_inner(perf::RedrawCause::Timer, false, false);
            if self.window_host.flags.dirty {
                self.runtime_caches.timers.frame_damage = frame_damage::FrameDamage::None;
                for &rect in rects {
                    self.runtime_caches.timers.frame_damage.add_rect(rect);
                }
                if matches!(
                    self.runtime_caches.timers.frame_damage,
                    frame_damage::FrameDamage::Full
                ) {
                    self.runtime_caches.render_cache.scroll_blit.invalidate_content();
                }
            }
        } else if matches!(
            self.runtime_caches.timers.frame_damage,
            frame_damage::FrameDamage::Partial(_)
        ) {
            for &rect in rects {
                self.runtime_caches.timers.frame_damage.add_rect(rect);
            }
            if matches!(
                self.runtime_caches.timers.frame_damage,
                frame_damage::FrameDamage::Full
            ) {
                self.runtime_caches.render_cache.scroll_blit.invalidate_content();
            }
        } else {
            self.blink.only_redraw = false;
            self.runtime_caches.timers.frame_damage.mark_full();
            self.runtime_caches.render_cache.scroll_blit.invalidate_content();
        }
    }

    /// 是否存在会跨越局部脏区边界的浮层或全局过渡动画（供各局部脏区判定共用）。
    pub(super) fn has_blocking_overlay_for_partial_damage(&self) -> bool {
        if self.settings.open
            || self.window_host.flags.is_settings_window
            || self.tabs_state.agent_panel.motion.is_some()
            || self.tabs_state.agent_panel.popover_entered.is_some()
            || self.tabs_state.agent_panel.popover_anchor.is_some()
            || self.tabs_state.agent_panel.popover_leaving.is_some()
            || self.tabs_state.agent_panel.session_history.entered_at.is_some()
            || self.window_host.confirm.is_some()
            || self.window_host.confirm_leaving.is_some()
            || self.window_host.popup_menu.is_some()
            || self.tabs_state.search_state.command_palette.is_some()
            || self.tabs_state.search_state.command_palette_leaving.is_some()
        {
            return true;
        }
        let tooltip = &self.tabs_state.header_state.hover_state.tooltip;
        tooltip.leaving.is_some()
            || tooltip
                .since
                .is_some_and(|s| s.elapsed() >= TOOLTIP_DELAY && self.tooltip_opacity() < 1.0)
    }

    /// 将 Agent 状态圆点呼吸动画的安全局部脏区（顶栏 + 可见的左侧 Agent 边栏）写入 `damage`；
    /// 存在浮层/动画时返回 `false` 以回退整帧。
    fn add_agent_status_damage(&self, damage: &mut frame_damage::FrameDamage) -> bool {
        if !self.animations_enabled()
            || self.is_hidden()
            || self.has_blocking_overlay_for_partial_damage()
        {
            return false;
        }
        let width = self.window_host.window_geometry.window_size.0;
        damage.add_rect(Rect::new(0.0, 0.0, width, HEADER_HEIGHT));
        if let Some(sidebar) = self.agent_sidebar_card_rect() {
            damage.add_rect(sidebar);
        }
        true
    }

    /// 设置浮层打开且底层背景快照命中时，本帧仅重绘设置卡片（含阴影外扩）的脏区。
    ///
    /// 任何可能改动卡片外像素的动画/浮层/提示条出现时返回 `None`，回退整窗重绘。
    fn settings_card_only_damage_rect(&self, scale: f32) -> Option<Rect> {
        if !self.settings.open
            || self.window_host.flags.is_settings_window
            || self.window_host.confirm.is_some()
            || self.window_host.confirm_leaving.is_some()
            || self.window_host.popup_menu.is_some()
            || self.tabs_state.search_state.command_palette.is_some()
            || self.tabs_state.search_state.command_palette_leaving.is_some()
        {
            return None;
        }
        let hover = &self.tabs_state.header_state.hover_state;
        if hover.tooltip.shown
            || hover.tooltip.leaving.is_some()
            || hover.tooltip.since.is_some_and(|s| s.elapsed() >= TOOLTIP_DELAY)
            || self.tooltip_opacity() > 0.01
        {
            return None;
        }
        let (win_w, win_h) = self.window_host.window_geometry.window_size;
        let full = Rect::new(0.0, 0.0, win_w, win_h);
        crate::view::settings_backdrop_covers(self, full, scale).then(|| {
            let halo = crate::view::CARD_SHADOW;
            crate::view::settings_overlay_card_rect(self)
                .inset(-halo, -halo)
                .intersect(full)
        })
    }

    /// 返回当前是否可仅用局部脏区重绘转菊花/不确定进度条：`Some((顶栏, Toast))`；否则回退整帧。
    fn partial_spinner_targets(&self) -> Option<(bool, bool)> {
        if !self.animations_enabled()
            || self.is_hidden()
            || self.has_blocking_overlay_for_partial_damage()
            || (self.smooth_scroll_enabled() && !self.tabs_state.pane_ui.smooth_scrolls.is_empty())
        {
            return None;
        }
        let targets = self.spinner_targets();
        if targets.other || (!targets.header && !targets.toast) {
            return None;
        }
        if targets.toast && self.runtime_caches.render_cache.toast_damage_rect.is_none() {
            return None;
        }
        Some((targets.header, targets.toast))
    }

    /// 返回用于刷新右上角 Toast / 上传进度条的局部脏区（向左预留 48px 吸收数字/速率宽度波动）。
    pub(super) fn toast_progress_damage_rect(&self) -> Option<Rect> {
        if self.has_blocking_overlay_for_partial_damage() {
            return None;
        }
        let prev = self.runtime_caches.render_cache.toast_damage_rect?;
        let (win_w, win_h) = self.window_host.window_geometry.window_size;
        let win = Rect::new(0.0, 0.0, win_w, win_h);
        let expanded = Rect::new(prev.x - 48.0, prev.y, prev.w + 48.0, prev.h).intersect(win);
        (expanded.w > 0.0 && expanded.h > 0.0).then_some(expanded)
    }

    /// 当前帧是否只有平滑滚动输出发生变化、且没有会改动 `body_rect()` 之外像素的动画/浮层。
    ///
    /// 满足时可用 `body_rect()` 作为局部脏区，避开整窗重绘；条件不确定时返回 `false` 以整窗重绘兜底。
    fn smooth_body_damage_safe_for_frame(&self) -> bool {
        self.smooth_scroll_enabled()
            && !self.has_blocking_overlay_for_partial_damage()
            && !self.has_visible_probe_spinner()
    }

    /// 当前帧是否只有平滑滚动输出变化，可用 `body_rect()` 作为局部脏区。
    fn can_damage_body_only_for_smooth_scroll(&self) -> bool {
        !self.tabs_state.pane_ui.smooth_scrolls.is_empty()
            && self.smooth_body_damage_safe_for_frame()
    }
}

/// 判断指定窗格自身状态是否允许叠加平滑滚动输出（停在底部且不在备用屏）。
pub(super) fn pane_allows_smooth_scroll(pane: &TermTab) -> bool {
    pane.scroll == 0 && pane.scroll_frac == 0.0 && !pane.modes.has(Modes::ALT_SCREEN)
}

/// 清理过期高亮记录并计算下一帧刷新调度。
fn tick_flash_map(
    map: &mut std::collections::HashMap<u16, Instant>,
    duration: Duration,
    now: Instant,
    frame_interval: Duration,
    animations: bool,
    use_display_link: bool,
) -> (bool, bool, Option<Instant>) {
    if map.is_empty() {
        return (false, false, None);
    }
    let before = map.len();
    map.retain(|_, at| now.duration_since(*at) < duration);
    let mut redraw = map.len() != before;
    let mut run_display_link = false;
    let mut expire = None;
    if !map.is_empty() {
        if !animations {
            expire = map.values().map(|&at| at + duration).min();
        } else if use_display_link {
            run_display_link = true;
        } else {
            expire = Some(now + frame_interval);
            redraw = true;
        }
    }
    (redraw, run_display_link, expire)
}

/// 持续转菊花/不确定态进度条的绘制间隔（约 30fps，与 Winc `SPIN_INTERVAL` 一致）。
const SPINNER_FRAME_INTERVAL: Duration = Duration::from_millis(33);
/// 纯 PTY 突发输出合并的目标节拍（约 60Hz）。
const PTY_TARGET_INTERVAL: Duration = Duration::from_micros(16_667);

/// 计算纯 PTY 突发输出合并的目标帧间隔：按 `VSync` 整数倍取不小于 60Hz 且最接近 60Hz 的节拍。
///
/// 例：60Hz/30Hz 保持原生；90Hz 取 1×；120Hz 取 2× = 60Hz；144Hz 取 2× = 72Hz；
/// 165Hz 取 2× = 82.5Hz；240Hz 取 4× = 60Hz。
pub(crate) fn pty_frame_interval_for(native: Duration) -> Duration {
    let native_ns = native.as_nanos().max(1);
    let target_ns = PTY_TARGET_INTERVAL.as_nanos();
    if native_ns >= target_ns {
        return native;
    }
    let stride = (target_ns / native_ns).max(1);
    let stride_u32 = u32::try_from(stride).unwrap_or(u32::MAX);
    native.saturating_mul(stride_u32)
}

/// 判断当前 `VSync` 回调距上次绘制是否过近，应延后至下一 `VSync` 合并绘制纯 PTY 帧。
///
/// 预留 2ms `VSync` 抖动容差，确保 120Hz 屏幕按「隔一帧画一帧」稳定落在 ~60Hz。
#[cfg(any(target_os = "macos", test))]
pub(crate) fn should_defer_pty_vsync(elapsed: Duration, pty_interval: Duration) -> bool {
    elapsed < pty_interval.saturating_sub(Duration::from_millis(2))
}

/// 判断窗口当前是否需要安排 Agent 状态动画定时唤醒（最小化或完全遮挡时 0 FPS 停帧）。
pub(crate) const fn should_schedule_agent_anim_wake(
    animations: bool,
    minimized: bool,
    occluded: bool,
    has_animated: bool,
) -> bool {
    animations && !minimized && !occluded && has_animated
}

/// 判断窗口从完全遮挡恢复可见时是否需要按需补绘。
pub(crate) const fn should_redraw_on_unoccluded(
    was_occluded: bool,
    minimized: bool,
    has_pending_changes: bool,
    has_animation: bool,
) -> bool {
    was_occluded && !minimized && (has_pending_changes || has_animation)
}

#[cfg(test)]
mod tests {
    use super::{
        pty_frame_interval_for, should_defer_pty_vsync, should_redraw_on_unoccluded,
        should_schedule_agent_anim_wake,
    };
    use std::time::Duration;

    fn hz(mhz: u64) -> Duration {
        Duration::from_nanos(1_000_000_000_000 / mhz)
    }

    #[test]
    fn pty_frame_interval_uses_vsync_stride_near_60hz() {
        assert_eq!(pty_frame_interval_for(hz(30_000)), hz(30_000));
        assert_eq!(pty_frame_interval_for(hz(60_000)), hz(60_000));
        assert_eq!(pty_frame_interval_for(hz(90_000)), hz(90_000));
        assert_eq!(pty_frame_interval_for(hz(120_000)), hz(60_000));
        // 144Hz 屏每 2 个 VSync = 72Hz，而不是时间阈值造成的 48Hz。
        assert_eq!(pty_frame_interval_for(hz(144_000)), hz(144_000) * 2);
        // 165Hz 取 2× ≈ 82.5Hz，240Hz 取 4× = 60Hz。
        assert_eq!(pty_frame_interval_for(hz(165_000)), hz(165_000) * 2);
        assert_eq!(pty_frame_interval_for(hz(240_000)), hz(240_000) * 4);
    }

    #[test]
    fn pty_vsync_defer_skips_8ms_tick_and_draws_on_16ms_tick() {
        let pty_interval = pty_frame_interval_for(Duration::from_micros(8_333));
        assert!(should_defer_pty_vsync(Duration::from_micros(8_333), pty_interval));
        assert!(!should_defer_pty_vsync(Duration::from_millis(16), pty_interval));
        assert!(!should_defer_pty_vsync(Duration::from_micros(16_667), pty_interval));
    }

    #[test]
    fn pty_vsync_defer_on_144hz_draws_every_second_tick() {
        let pty_interval = pty_frame_interval_for(hz(144_000));
        assert!(should_defer_pty_vsync(hz(144_000), pty_interval));
        assert!(!should_defer_pty_vsync(hz(144_000) * 2, pty_interval));
    }

    #[test]
    fn occluded_window_skips_agent_anim_wake_and_restores_on_unocclude() {
        assert!(should_schedule_agent_anim_wake(true, false, false, true));
        assert!(!should_schedule_agent_anim_wake(true, false, true, true));
        assert!(!should_schedule_agent_anim_wake(true, true, false, true));
        assert!(!should_schedule_agent_anim_wake(false, false, false, true));
        assert!(!should_schedule_agent_anim_wake(true, false, false, false));

        assert!(should_redraw_on_unoccluded(true, false, true, false));
        assert!(should_redraw_on_unoccluded(true, false, false, true));
        assert!(!should_redraw_on_unoccluded(true, false, false, false));
        assert!(!should_redraw_on_unoccluded(true, true, true, true));
        assert!(!should_redraw_on_unoccluded(false, false, true, true));
    }
}
