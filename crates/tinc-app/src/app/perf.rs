//! 轻量级终端渲染性能采样（由 `TINC_PERF` 环境变量按需启用，默认零开销）。
//!
//! 用法：
//! - `TINC_PERF=1`：每 2 秒向标准错误输出一次统计摘要；
//! - `TINC_PERF=/tmp/tinc-perf.log`：同时追加写入指定日志文件（便于通过 `open` 启动 `.app` 时采集）。

use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// 统计输出周期。
const REPORT_INTERVAL: Duration = Duration::from_secs(2);

/// 触发重绘的来源分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RedrawCause {
    Pty,
    Input,
    MouseMove,
    Wheel,
    Timer,
    Other,
}

/// 单窗口渲染性能统计器。
pub(crate) struct PerfStats {
    window_key: u32,
    log_path: Option<PathBuf>,
    window_start: Instant,
    draw_us: Vec<u64>,
    redraw_us: Vec<u64>,
    pointer_to_paint_us: Vec<u64>,
    pending_pointer_at: Option<Instant>,
    skipped_frames: u64,
    slow_frames: u64,
    partial_frames: u64,
    full_frames: u64,
    damage_rects: u64,
    damage_rects_max: usize,
    damage_area: f64,
    damage_samples: u64,
    req_total: u64,
    req_dup: u64,
    pty_msgs_active: u64,
    pty_msgs_bg: u64,
    pty_frames_active: u64,
    pty_frames_bg: u64,
    wake_pty: u64,
    wake_input: u64,
    wake_move: u64,
    wake_wheel: u64,
    wake_timer: u64,
    wake_other: u64,
    last_panes: usize,
    last_rows: usize,
}

impl PerfStats {
    /// 读取 `TINC_PERF` 环境变量决定是否启用采样。
    pub(crate) fn from_env(window_key: u32) -> Option<Self> {
        let raw = std::env::var_os("TINC_PERF")?;
        let text = raw.to_string_lossy();
        let trimmed = text.trim();
        if trimmed.is_empty()
            || trimmed == "0"
            || trimmed.eq_ignore_ascii_case("false")
            || trimmed.eq_ignore_ascii_case("off")
        {
            return None;
        }
        let log_path = if trimmed.contains('/') || trimmed.ends_with(".log") || trimmed.ends_with(".txt") {
            Some(PathBuf::from(trimmed))
        } else {
            None
        };
        let stats = Self {
            window_key,
            log_path,
            window_start: Instant::now(),
            draw_us: Vec::with_capacity(256),
            redraw_us: Vec::with_capacity(256),
            pointer_to_paint_us: Vec::with_capacity(64),
            pending_pointer_at: None,
            skipped_frames: 0,
            slow_frames: 0,
            partial_frames: 0,
            full_frames: 0,
            damage_rects: 0,
            damage_rects_max: 0,
            damage_area: 0.0,
            damage_samples: 0,
            req_total: 0,
            req_dup: 0,
            pty_msgs_active: 0,
            pty_msgs_bg: 0,
            pty_frames_active: 0,
            pty_frames_bg: 0,
            wake_pty: 0,
            wake_input: 0,
            wake_move: 0,
            wake_wheel: 0,
            wake_timer: 0,
            wake_other: 0,
            last_panes: 0,
            last_rows: 0,
        };
        stats.emit(&format!(
            "[TINC_PERF w={window_key}] enabled (interval={}s)",
            REPORT_INTERVAL.as_secs()
        ));
        Some(stats)
    }

    /// 记录一次 `request_redraw` 调用。
    pub(crate) fn record_request(&mut self, was_dirty: bool, cause: RedrawCause) {
        self.req_total += 1;
        if was_dirty {
            self.req_dup += 1;
        }
        match cause {
            RedrawCause::Pty => self.wake_pty += 1,
            RedrawCause::Input => self.wake_input += 1,
            RedrawCause::MouseMove => {
                self.wake_move += 1;
                if self.pending_pointer_at.is_none() {
                    self.pending_pointer_at = Some(Instant::now());
                }
            }
            RedrawCause::Wheel => self.wake_wheel += 1,
            RedrawCause::Timer => self.wake_timer += 1,
            RedrawCause::Other => self.wake_other += 1,
        }
    }

    /// 记录一条 `tinc-pty` 辅助进程消息（区分活动标签页与后台标签页）。
    pub(crate) fn record_pty_msg(&mut self, is_frame: bool, is_active_tab: bool) {
        if is_active_tab {
            self.pty_msgs_active += 1;
            if is_frame {
                self.pty_frames_active += 1;
            }
        } else {
            self.pty_msgs_bg += 1;
            if is_frame {
                self.pty_frames_bg += 1;
            }
        }
    }

    /// 记录一帧因呈现缓冲忙等原因被跳过（未提交绘制）。
    pub(crate) fn record_skipped(&mut self) {
        self.skipped_frames += 1;
        self.maybe_report(Instant::now());
    }

    /// 记录一帧最终提交的局部脏区矩形数量与面积占比（full 帧记 0 个局部矩形、占比 1.0）。
    pub(crate) fn record_damage(&mut self, rects: usize, area_ratio: f32) {
        self.damage_rects += rects as u64;
        self.damage_rects_max = self.damage_rects_max.max(rects);
        self.damage_area += area_ratio.clamp(0.0, 1.0) as f64;
        self.damage_samples += 1;
    }

    /// 记录一帧完整绘制耗时（微秒）。
    pub(crate) fn record_frame(
        &mut self,
        draw_us: u64,
        redraw_us: u64,
        frame_interval: Duration,
        is_partial: bool,
        panes: usize,
        rows: usize,
    ) {
        self.draw_us.push(draw_us);
        self.redraw_us.push(redraw_us);
        if is_partial {
            self.partial_frames += 1;
        } else {
            self.full_frames += 1;
        }
        if u128::from(redraw_us) > frame_interval.as_micros() {
            self.slow_frames += 1;
        }
        if let Some(ptr_at) = self.pending_pointer_at.take() {
            self.pointer_to_paint_us.push(ptr_at.elapsed().as_micros() as u64);
        }
        self.last_panes = panes;
        self.last_rows = rows;
        self.maybe_report(Instant::now());
    }

    /// 若达到采样窗口周期则输出一行汇总并重置计数器。
    pub(crate) fn maybe_report(&mut self, now: Instant) {
        let elapsed = now.duration_since(self.window_start);
        if elapsed < REPORT_INTERVAL {
            return;
        }
        let secs = elapsed.as_secs_f64().max(1e-6);
        let frames = self.draw_us.len();
        if frames > 0
            || self.skipped_frames > 0
            || self.req_total > 0
            || self.pty_msgs_active > 0
            || self.pty_msgs_bg > 0
        {
            let fps = frames as f64 / secs;
            let (d_p50, d_p95, d_max, d_avg) = summarize_ms(&mut self.draw_us);
            let (r_p50, r_p95, r_max, _) = summarize_ms(&mut self.redraw_us);
            let ptr_summary = if self.pointer_to_paint_us.is_empty() {
                String::new()
            } else {
                let (p_p50, p_p95, p_max, _) = summarize_ms(&mut self.pointer_to_paint_us);
                format!(" ptr_ms(p50={p_p50:.2} p95={p_p95:.2} max={p_max:.2})")
            };
            let damage_summary = if self.damage_samples > 0 {
                format!(
                    " dmg_rects(avg={:.2} max={}) dmg_area(avg={:.1}%)",
                    self.damage_rects as f64 / self.damage_samples as f64,
                    self.damage_rects_max,
                    self.damage_area / self.damage_samples as f64 * 100.0,
                )
            } else {
                String::new()
            };
            let line = format!(
                "[TINC_PERF w={}] fps={fps:.1} frames={frames} skip={} slow={} partial={}/{} panes={} rows={} \
                 draw_ms(avg={d_avg:.2} p50={d_p50:.2} p95={d_p95:.2} max={d_max:.2}) \
                 redraw_ms(p50={r_p50:.2} p95={r_p95:.2} max={r_max:.2}){ptr_summary}{damage_summary} \
                 req={}(dup={}) pty(act={}/f{} bg={}/f{}) \
                 src(pty={} in={} move={} wheel={} timer={} other={})",
                self.window_key,
                self.skipped_frames,
                self.slow_frames,
                self.partial_frames,
                self.partial_frames + self.full_frames,
                self.last_panes,
                self.last_rows,
                self.req_total,
                self.req_dup,
                self.pty_msgs_active,
                self.pty_frames_active,
                self.pty_msgs_bg,
                self.pty_frames_bg,
                self.wake_pty,
                self.wake_input,
                self.wake_move,
                self.wake_wheel,
                self.wake_timer,
                self.wake_other,
            );
            self.emit(&line);
        }
        self.window_start = now;
        self.draw_us.clear();
        self.redraw_us.clear();
        self.pointer_to_paint_us.clear();
        self.skipped_frames = 0;
        self.slow_frames = 0;
        self.partial_frames = 0;
        self.full_frames = 0;
        self.damage_rects = 0;
        self.damage_rects_max = 0;
        self.damage_area = 0.0;
        self.damage_samples = 0;
        self.req_total = 0;
        self.req_dup = 0;
        self.pty_msgs_active = 0;
        self.pty_msgs_bg = 0;
        self.pty_frames_active = 0;
        self.pty_frames_bg = 0;
        self.wake_pty = 0;
        self.wake_input = 0;
        self.wake_move = 0;
        self.wake_wheel = 0;
        self.wake_timer = 0;
        self.wake_other = 0;
    }

    fn emit(&self, line: &str) {
        eprintln!("{line}");
        if let Some(path) = &self.log_path
            && let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path)
        {
            let _ = writeln!(file, "{line}");
        }
    }
}

fn summarize_ms(samples: &mut [u64]) -> (f64, f64, f64, f64) {
    if samples.is_empty() {
        return (0.0, 0.0, 0.0, 0.0);
    }
    samples.sort_unstable();
    let n = samples.len();
    let sum: u128 = samples.iter().map(|&v| u128::from(v)).sum();
    let avg = (sum as f64 / n as f64) / 1000.0;
    let p50 = samples[n / 2] as f64 / 1000.0;
    let p95 = samples[(n - 1) * 95 / 100] as f64 / 1000.0;
    let max = samples[n - 1] as f64 / 1000.0;
    (p50, p95, max, avg)
}

#[cfg(test)]
mod tests {
    use super::{PerfStats, RedrawCause};
    use std::time::{Duration, Instant};

    fn test_stats() -> PerfStats {
        PerfStats {
            window_key: 1,
            log_path: None,
            window_start: Instant::now(),
            draw_us: Vec::new(),
            redraw_us: Vec::new(),
            pointer_to_paint_us: Vec::new(),
            pending_pointer_at: None,
            skipped_frames: 0,
            slow_frames: 0,
            partial_frames: 0,
            full_frames: 0,
            damage_rects: 0,
            damage_rects_max: 0,
            damage_area: 0.0,
            damage_samples: 0,
            req_total: 0,
            req_dup: 0,
            pty_msgs_active: 0,
            pty_msgs_bg: 0,
            pty_frames_active: 0,
            pty_frames_bg: 0,
            wake_pty: 0,
            wake_input: 0,
            wake_move: 0,
            wake_wheel: 0,
            wake_timer: 0,
            wake_other: 0,
            last_panes: 0,
            last_rows: 0,
        }
    }

    #[test]
    fn tracks_partial_full_slow_skipped_and_pointer_latency() {
        let mut stats = test_stats();
        let interval = Duration::from_micros(16_667);

        stats.record_request(false, RedrawCause::MouseMove);
        assert!(stats.pending_pointer_at.is_some());

        stats.record_frame(1_200, 2_000, interval, true, 1, 40);
        assert_eq!(stats.partial_frames, 1);
        assert_eq!(stats.full_frames, 0);
        assert_eq!(stats.slow_frames, 0);
        assert_eq!(stats.pointer_to_paint_us.len(), 1);
        assert!(stats.pending_pointer_at.is_none());

        stats.record_frame(18_000, 20_000, interval, false, 2, 80);
        assert_eq!(stats.partial_frames, 1);
        assert_eq!(stats.full_frames, 1);
        assert_eq!(stats.slow_frames, 1);

        stats.record_skipped();
        assert_eq!(stats.skipped_frames, 1);
    }
}
