//! `TINC_PERF` 日志解析、红线判定与实时场景压测（`cargo xtask perf-check`）。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

/// 默认性能压测场景列表。
const DEFAULT_SCENARIOS: &[&str] = &["idle", "scroll", "osc7501", "bg-flood", "multi-pane"];

/// 单条 `[TINC_PERF w=...]` 日志采样记录。
#[derive(Debug, Clone, PartialEq)]
pub struct PerfSample {
    /// 窗口编号。
    pub window_key: u32,
    /// 当前统计窗口平均帧率。
    pub fps: f64,
    /// 绘制帧数。
    pub frames: u64,
    /// 跳过帧数。
    pub skip: u64,
    /// 超出帧间隔预算的慢帧数。
    pub slow: u64,
    /// 局部脏区重绘帧数。
    pub partial_frames: u64,
    /// 局部 + 全帧总绘制帧数。
    pub total_frames: u64,
    /// 当前窗格数。
    pub panes: usize,
    /// 当前行数。
    pub rows: usize,
    /// `draw` 平均耗时（ms）。
    pub draw_avg_ms: f64,
    /// `draw` P50 耗时（ms）。
    pub draw_p50_ms: f64,
    /// `draw` P95 耗时（ms）。
    pub draw_p95_ms: f64,
    /// `draw` 最大耗时（ms）。
    pub draw_max_ms: f64,
    /// `redraw` P50 耗时（ms）。
    pub redraw_p50_ms: f64,
    /// `redraw` P95 耗时（ms）。
    pub redraw_p95_ms: f64,
    /// `redraw` 最大耗时（ms）。
    pub redraw_max_ms: f64,
    /// 指针到绘制 P95 耗时（ms，若有鼠标移动样本）。
    pub ptr_p95_ms: Option<f64>,
    /// 重绘请求总数。
    pub req_total: u64,
    /// 重复重绘请求数。
    pub req_dup: u64,
    /// 活动标签页 PTY 消息数。
    pub pty_act: u64,
    /// 活动标签页 PTY 帧数。
    pub pty_act_frames: u64,
    /// 后台标签页 PTY 消息数。
    pub pty_bg: u64,
    /// 后台标签页 PTY 帧数。
    pub pty_bg_frames: u64,
}

/// 按窗口聚合后的性能摘要。
#[derive(Debug, Clone, PartialEq)]
pub struct WindowSummary {
    /// 窗口编号。
    pub window_key: u32,
    /// 采样条数。
    pub samples: usize,
    /// 累计绘制帧数。
    pub frames: u64,
    /// 累计跳过帧数。
    pub skip: u64,
    /// 累计慢帧数。
    pub slow: u64,
    /// 累计局部重绘帧数。
    pub partial_frames: u64,
    /// 累计总帧数（局部 + 全帧）。
    pub total_frames: u64,
    /// 峰值 FPS。
    pub max_fps: f64,
    /// 峰值 `draw_ms` P95。
    pub max_draw_p95_ms: f64,
    /// 峰值 `draw_ms` Max。
    pub max_draw_ms: f64,
    /// 峰值 `redraw_ms` P95。
    pub max_redraw_p95_ms: f64,
    /// 峰值 `redraw_ms` Max。
    pub max_redraw_ms: f64,
    /// 峰值 `ptr_ms` P95。
    pub max_ptr_p95_ms: Option<f64>,
}

impl WindowSummary {
    /// 局部重绘帧占比（`0.0..=1.0`）；总帧数为 0 时返回 `None`。
    pub fn partial_ratio(&self) -> Option<f64> {
        (self.total_frames > 0).then(|| self.partial_frames as f64 / self.total_frames as f64)
    }
}

/// 性能回归判定红线。
#[derive(Debug, Clone)]
pub struct PerfThresholds {
    /// 允许的最大累计慢帧数。
    pub max_slow: u64,
    /// 允许的最大累计跳过帧数。
    pub max_skip: u64,
    /// 允许的峰值 `draw_ms` P95（ms）。
    pub max_draw_p95_ms: f64,
    /// 允许的峰值 `redraw_ms` P95（ms）。
    pub max_redraw_p95_ms: f64,
    /// 可选的最低局部重绘占比（`0.0..=1.0`）。
    pub min_partial_ratio: Option<f64>,
}

impl Default for PerfThresholds {
    fn default() -> Self {
        Self {
            max_slow: 0,
            max_skip: 0,
            max_draw_p95_ms: 8.0,
            max_redraw_p95_ms: 16.0,
            min_partial_ratio: None,
        }
    }
}

/// `cargo xtask perf-check` 命令行参数。
#[derive(Debug, Clone)]
pub struct PerfOptions {
    /// 离线分析模式输入的 `TINC_PERF` 日志路径。
    pub from_log: Option<PathBuf>,
    /// 是否执行实时场景驱动模式。
    pub live: bool,
    /// 实时模式下 `tinc` 可执行文件路径。
    pub tinc_bin: Option<PathBuf>,
    /// 实时模式下目标实例的 `TINC_SOCKET`。
    pub socket: Option<PathBuf>,
    /// 实时模式下要解析的 `TINC_PERF` 日志路径。
    pub log_path: Option<PathBuf>,
    /// 实时模式下要执行的场景列表。
    pub scenarios: Vec<String>,
    /// 是否输出 Markdown 表格。
    pub markdown: bool,
    /// 判定红线。
    pub thresholds: PerfThresholds,
}

impl Default for PerfOptions {
    fn default() -> Self {
        Self {
            from_log: None,
            live: false,
            tinc_bin: None,
            socket: None,
            log_path: None,
            scenarios: DEFAULT_SCENARIOS.iter().map(|s| (*s).to_owned()).collect(),
            markdown: false,
            thresholds: PerfThresholds::default(),
        }
    }
}

/// 解析 `perf-check` 子命令参数。
pub fn parse_options(args: &[String]) -> Result<PerfOptions, String> {
    let mut opts = PerfOptions::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--from-log" => {
                let val = args.get(i + 1).ok_or("--from-log 缺少日志路径")?;
                opts.from_log = Some(PathBuf::from(val));
                i += 2;
            }
            "--live" => {
                opts.live = true;
                i += 1;
            }
            "--tinc" => {
                let val = args.get(i + 1).ok_or("--tinc 缺少可执行文件路径")?;
                opts.tinc_bin = Some(PathBuf::from(val));
                i += 2;
            }
            "--socket" => {
                let val = args.get(i + 1).ok_or("--socket 缺少 Socket 路径")?;
                opts.socket = Some(PathBuf::from(val));
                i += 2;
            }
            "--log" => {
                let val = args.get(i + 1).ok_or("--log 缺少日志路径")?;
                opts.log_path = Some(PathBuf::from(val));
                i += 2;
            }
            "--scenarios" => {
                let val = args.get(i + 1).ok_or("--scenarios 缺少场景列表")?;
                opts.scenarios = val
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
                if opts.scenarios.is_empty() {
                    return Err("--scenarios 不能为空".into());
                }
                i += 2;
            }
            "--max-draw-p95" => {
                let val = args.get(i + 1).ok_or("--max-draw-p95 缺少毫秒值")?;
                opts.thresholds.max_draw_p95_ms = val
                    .parse::<f64>()
                    .map_err(|_| format!("无效的 --max-draw-p95: {val}"))?;
                i += 2;
            }
            "--max-redraw-p95" => {
                let val = args.get(i + 1).ok_or("--max-redraw-p95 缺少毫秒值")?;
                opts.thresholds.max_redraw_p95_ms = val
                    .parse::<f64>()
                    .map_err(|_| format!("无效的 --max-redraw-p95: {val}"))?;
                i += 2;
            }
            "--max-slow" => {
                let val = args.get(i + 1).ok_or("--max-slow 缺少整数值")?;
                opts.thresholds.max_slow = val
                    .parse::<u64>()
                    .map_err(|_| format!("无效的 --max-slow: {val}"))?;
                i += 2;
            }
            "--max-skip" => {
                let val = args.get(i + 1).ok_or("--max-skip 缺少整数值")?;
                opts.thresholds.max_skip = val
                    .parse::<u64>()
                    .map_err(|_| format!("无效的 --max-skip: {val}"))?;
                i += 2;
            }
            "--min-partial-ratio" => {
                let val = args.get(i + 1).ok_or("--min-partial-ratio 缺少比例值")?;
                let ratio = val
                    .parse::<f64>()
                    .map_err(|_| format!("无效的 --min-partial-ratio: {val}"))?;
                if !(0.0..=1.0).contains(&ratio) {
                    return Err(format!("--min-partial-ratio 须在 0.0..=1.0 之间: {ratio}"));
                }
                opts.thresholds.min_partial_ratio = Some(ratio);
                i += 2;
            }
            "--markdown" => {
                opts.markdown = true;
                i += 1;
            }
            other => return Err(format!("未知参数: {other}")),
        }
    }
    if !opts.live && opts.from_log.is_none() {
        return Err("请指定 --from-log <path> 或 --live".into());
    }
    Ok(opts)
}

/// 执行 `cargo xtask perf-check`。
pub fn run(root: &Path, opts: PerfOptions) -> Result<(), String> {
    let mut log_to_parse = opts.from_log.clone();
    if opts.live {
        run_live(root, &opts)?;
        if opts.log_path.is_some() {
            log_to_parse = opts.log_path.clone();
        }
    }
    let Some(path) = log_to_parse else {
        println!("实时场景驱动完成（未指定 --log，跳过 TINC_PERF 日志判定）。");
        return Ok(());
    };
    let content =
        std::fs::read_to_string(&path).map_err(|e| format!("读取性能日志失败 {}: {e}", path.display()))?;
    let samples = parse_perf_log(&content);
    if samples.is_empty() {
        return Err(format!("未在 {} 中找到有效的 [TINC_PERF ...] 统计行", path.display()));
    }
    let summaries = summarize_by_window(&samples);
    let failures = evaluate_thresholds(&summaries, &opts.thresholds);
    print!("{}", format_report(&summaries, &failures, opts.markdown));
    if failures.is_empty() {
        Ok(())
    } else {
        Err(format!("perf-check 未通过：{} 项红线超标", failures.len()))
    }
}

/// 解析多行 `TINC_PERF` 日志内容，忽略非统计行。
pub fn parse_perf_log(content: &str) -> Vec<PerfSample> {
    content.lines().filter_map(parse_perf_line).collect()
}

/// 解析单行 `[TINC_PERF w=...] ...` 统计摘要。
pub fn parse_perf_line(line: &str) -> Option<PerfSample> {
    let start = line.find("[TINC_PERF ")?;
    let rest = &line[start + "[TINC_PERF ".len()..];
    let window_key = extract_between(rest, "w=", "]")?.parse::<u32>().ok()?;
    let body = &rest[rest.find(']')? + 1..];
    if body.contains("enabled (") {
        return None;
    }

    let fps = parse_kv(body, "fps=")?.parse::<f64>().ok()?;
    let frames = parse_kv(body, "frames=")?.parse::<u64>().ok()?;
    let skip = parse_kv(body, "skip=")?.parse::<u64>().ok()?;
    let slow = parse_kv(body, "slow=")?.parse::<u64>().ok()?;
    let (partial_frames, total_frames) = parse_pair_u64(parse_kv(body, "partial=")?, '/')?;
    let panes = parse_kv(body, "panes=")?.parse::<usize>().ok()?;
    let rows = parse_kv(body, "rows=")?.parse::<usize>().ok()?;

    let draw_block = extract_between(body, "draw_ms(", ")")?;
    let draw_avg_ms = parse_kv(draw_block, "avg=")?.parse::<f64>().ok()?;
    let draw_p50_ms = parse_kv(draw_block, "p50=")?.parse::<f64>().ok()?;
    let draw_p95_ms = parse_kv(draw_block, "p95=")?.parse::<f64>().ok()?;
    let draw_max_ms = parse_kv(draw_block, "max=")?.parse::<f64>().ok()?;

    let redraw_block = extract_between(body, "redraw_ms(", ")")?;
    let redraw_p50_ms = parse_kv(redraw_block, "p50=")?.parse::<f64>().ok()?;
    let redraw_p95_ms = parse_kv(redraw_block, "p95=")?.parse::<f64>().ok()?;
    let redraw_max_ms = parse_kv(redraw_block, "max=")?.parse::<f64>().ok()?;

    let ptr_p95_ms = extract_between(body, "ptr_ms(", ")")
        .and_then(|b| parse_kv(b, "p95="))
        .and_then(|v| v.parse::<f64>().ok());

    let req_token = parse_kv(body, "req=")?;
    let req_total = req_token
        .split('(')
        .next()?
        .parse::<u64>()
        .ok()?;
    let req_dup = extract_between(req_token, "dup=", ")")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);

    let pty_block = extract_between(body, "pty(", ")")?;
    let (pty_act, pty_act_frames) = parse_pair_u64(parse_kv(pty_block, "act=")?, "/f")?;
    let (pty_bg, pty_bg_frames) = parse_pair_u64(parse_kv(pty_block, "bg=")?, "/f")?;

    Some(PerfSample {
        window_key,
        fps,
        frames,
        skip,
        slow,
        partial_frames,
        total_frames,
        panes,
        rows,
        draw_avg_ms,
        draw_p50_ms,
        draw_p95_ms,
        draw_max_ms,
        redraw_p50_ms,
        redraw_p95_ms,
        redraw_max_ms,
        ptr_p95_ms,
        req_total,
        req_dup,
        pty_act,
        pty_act_frames,
        pty_bg,
        pty_bg_frames,
    })
}

/// 按窗口编号汇总统计指标。
pub fn summarize_by_window(samples: &[PerfSample]) -> Vec<WindowSummary> {
    let mut map: BTreeMap<u32, WindowSummary> = BTreeMap::new();
    for s in samples {
        let entry = map.entry(s.window_key).or_insert(WindowSummary {
            window_key: s.window_key,
            samples: 0,
            frames: 0,
            skip: 0,
            slow: 0,
            partial_frames: 0,
            total_frames: 0,
            max_fps: 0.0,
            max_draw_p95_ms: 0.0,
            max_draw_ms: 0.0,
            max_redraw_p95_ms: 0.0,
            max_redraw_ms: 0.0,
            max_ptr_p95_ms: None,
        });
        entry.samples += 1;
        entry.frames += s.frames;
        entry.skip += s.skip;
        entry.slow += s.slow;
        entry.partial_frames += s.partial_frames;
        entry.total_frames += s.total_frames;
        entry.max_fps = entry.max_fps.max(s.fps);
        entry.max_draw_p95_ms = entry.max_draw_p95_ms.max(s.draw_p95_ms);
        entry.max_draw_ms = entry.max_draw_ms.max(s.draw_max_ms);
        entry.max_redraw_p95_ms = entry.max_redraw_p95_ms.max(s.redraw_p95_ms);
        entry.max_redraw_ms = entry.max_redraw_ms.max(s.redraw_max_ms);
        if let Some(ptr) = s.ptr_p95_ms {
            entry.max_ptr_p95_ms = Some(entry.max_ptr_p95_ms.map_or(ptr, |cur| cur.max(ptr)));
        }
    }
    map.into_values().collect()
}

/// 根据阈值判定每个窗口是否达标，返回超标说明列表。
pub fn evaluate_thresholds(summaries: &[WindowSummary], th: &PerfThresholds) -> Vec<String> {
    let mut failures = Vec::new();
    for w in summaries {
        if w.slow > th.max_slow {
            failures.push(format!(
                "w={}: slow={} > max_slow={}",
                w.window_key, w.slow, th.max_slow
            ));
        }
        if w.skip > th.max_skip {
            failures.push(format!(
                "w={}: skip={} > max_skip={}",
                w.window_key, w.skip, th.max_skip
            ));
        }
        if w.max_draw_p95_ms > th.max_draw_p95_ms {
            failures.push(format!(
                "w={}: draw_p95={:.2}ms > max_draw_p95={:.2}ms",
                w.window_key, w.max_draw_p95_ms, th.max_draw_p95_ms
            ));
        }
        if w.max_redraw_p95_ms > th.max_redraw_p95_ms {
            failures.push(format!(
                "w={}: redraw_p95={:.2}ms > max_redraw_p95={:.2}ms",
                w.window_key, w.max_redraw_p95_ms, th.max_redraw_p95_ms
            ));
        }
        if let Some(min_ratio) = th.min_partial_ratio
            && let Some(actual) = w.partial_ratio()
            && actual < min_ratio
        {
            failures.push(format!(
                "w={}: partial_ratio={:.1}% < min_partial_ratio={:.1}%",
                w.window_key,
                actual * 100.0,
                min_ratio * 100.0
            ));
        }
    }
    failures
}

/// 将汇总统计与判定结果格式化为纯文本或 Markdown 报告。
pub fn format_report(summaries: &[WindowSummary], failures: &[String], markdown: bool) -> String {
    let mut out = String::new();
    if markdown {
        out.push_str("| Win | Samples | Frames | Skip | Slow | Partial | Max FPS | Draw P95 (ms) | Redraw P95 (ms) | Ptr P95 (ms) |\n");
        out.push_str("| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |\n");
        for w in summaries {
            let partial = w
                .partial_ratio()
                .map_or_else(|| "-".into(), |r| format!("{:.1}%", r * 100.0));
            let ptr = w
                .max_ptr_p95_ms
                .map_or_else(|| "-".into(), |v| format!("{v:.2}"));
            out.push_str(&format!(
                "| {} | {} | {} | {} | {} | {} | {:.1} | {:.2} | {:.2} | {} |\n",
                w.window_key,
                w.samples,
                w.frames,
                w.skip,
                w.slow,
                partial,
                w.max_fps,
                w.max_draw_p95_ms,
                w.max_redraw_p95_ms,
                ptr
            ));
        }
    } else {
        for w in summaries {
            let partial = w
                .partial_ratio()
                .map_or_else(|| "-".into(), |r| format!("{:.1}%", r * 100.0));
            let ptr = w
                .max_ptr_p95_ms
                .map_or_else(|| "-".into(), |v| format!("{v:.2}ms"));
            out.push_str(&format!(
                "w={} samples={} frames={} skip={} slow={} partial={} max_fps={:.1} draw_p95={:.2}ms redraw_p95={:.2}ms ptr_p95={}\n",
                w.window_key,
                w.samples,
                w.frames,
                w.skip,
                w.slow,
                partial,
                w.max_fps,
                w.max_draw_p95_ms,
                w.max_redraw_p95_ms,
                ptr
            ));
        }
    }
    if failures.is_empty() {
        out.push_str("Result: PASS\n");
    } else {
        out.push_str("Result: FAIL\n");
        for f in failures {
            out.push_str(&format!("  - {f}\n"));
        }
    }
    out
}

fn extract_between<'a>(text: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let from = text.find(start)? + start.len();
    let tail = &text[from..];
    let to = tail.find(end)?;
    Some(&tail[..to])
}

fn parse_kv<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    text.split_whitespace()
        .find_map(|tok| tok.strip_prefix(prefix))
}

fn parse_pair_u64<'a>(token: &str, sep: impl Into<PairSep<'a>>) -> Option<(u64, u64)> {
    let (a, b) = match sep.into() {
        PairSep::Char(c) => token.split_once(c)?,
        PairSep::Str(s) => token.split_once(s)?,
    };
    Some((a.parse().ok()?, b.parse().ok()?))
}

enum PairSep<'a> {
    Char(char),
    Str(&'a str),
}

impl From<char> for PairSep<'_> {
    fn from(c: char) -> Self {
        Self::Char(c)
    }
}

impl<'a> From<&'a str> for PairSep<'a> {
    fn from(s: &'a str) -> Self {
        Self::Str(s)
    }
}

struct LiveTagGuard {
    tinc_bin: PathBuf,
    socket: Option<PathBuf>,
    tags: Vec<String>,
}

impl Drop for LiveTagGuard {
    fn drop(&mut self) {
        for tag in &self.tags {
            let mut cmd = Command::new(&self.tinc_bin);
            if let Some(sock) = &self.socket {
                cmd.env("TINC_SOCKET", sock);
            }
            let _ = cmd
                .args(["close", "--tag", tag])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

fn resolve_tinc_bin(root: &Path, explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    let candidate = root.join("target/debug/tinc");
    if candidate.is_file() {
        return candidate;
    }
    PathBuf::from("tinc")
}

fn run_tinc(bin: &Path, socket: Option<&Path>, args: &[&str]) -> Result<(), String> {
    let mut cmd = Command::new(bin);
    if let Some(sock) = socket {
        cmd.env("TINC_SOCKET", sock);
    }
    let output = cmd
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("执行 {} {args:?} 失败: {e}", bin.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("tinc {args:?} 失败: {stderr}"));
    }
    Ok(())
}

fn run_live(root: &Path, opts: &PerfOptions) -> Result<(), String> {
    let socket = opts
        .socket
        .clone()
        .or_else(|| std::env::var_os("TINC_SOCKET").map(PathBuf::from));
    if socket.is_none() {
        return Err(
            "实时模式需要目标实例的 --socket <path>（或设置 TINC_SOCKET 环境变量）；如需分析已有日志请使用 --from-log <path>".into(),
        );
    }
    let tinc_bin = resolve_tinc_bin(root, opts.tinc_bin.as_deref());
    let pid = std::process::id();
    let sock_ref = socket.as_deref();
    let mut guard = LiveTagGuard {
        tinc_bin: tinc_bin.clone(),
        socket: socket.clone(),
        tags: Vec::new(),
    };

    for scenario in &opts.scenarios {
        println!("运行性能场景: {scenario}");
        match scenario.as_str() {
            "idle" => {
                thread::sleep(Duration::from_secs(4));
            }
            "scroll" => {
                let tag = format!("perf-{pid}-scroll");
                guard.tags.push(tag.clone());
                run_tinc(&tinc_bin, sock_ref, &["new", "--tag", &tag])?;
                run_tinc(
                    &tinc_bin,
                    sock_ref,
                    &[
                        "send",
                        "--tag",
                        &tag,
                        "--enter",
                        "--wait",
                        "done",
                        "--timeout",
                        "30000",
                        "seq 1 50000",
                    ],
                )?;
                thread::sleep(Duration::from_secs(2));
            }
            "osc7501" => {
                let tag = format!("perf-{pid}-osc7501");
                guard.tags.push(tag.clone());
                run_tinc(&tinc_bin, sock_ref, &["new", "--tag", &tag])?;
                run_tinc(
                    &tinc_bin,
                    sock_ref,
                    &[
                        "send",
                        "--tag",
                        &tag,
                        "--enter",
                        "--wait",
                        "done",
                        "--timeout",
                        "15000",
                        "printf '\\033]7501;state=working;app=perf\\007'; sleep 3; printf '\\033]7501;state=done;app=perf\\007'",
                    ],
                )?;
            }
            "bg-flood" => {
                let bg = format!("perf-{pid}-bg");
                let fg = format!("perf-{pid}-fg");
                guard.tags.push(bg.clone());
                guard.tags.push(fg.clone());
                run_tinc(&tinc_bin, sock_ref, &["new", "--tag", &bg])?;
                run_tinc(&tinc_bin, sock_ref, &["new", "--tag", &fg])?;
                run_tinc(&tinc_bin, sock_ref, &["focus", "--tag", &fg])?;
                run_tinc(
                    &tinc_bin,
                    sock_ref,
                    &["send", "--tag", &bg, "--enter", "seq 1 100000"],
                )?;
                thread::sleep(Duration::from_secs(3));
            }
            "multi-pane" => {
                let tag = format!("perf-{pid}-mp");
                guard.tags.push(tag.clone());
                run_tinc(&tinc_bin, sock_ref, &["new", "--tag", &tag])?;
                run_tinc(
                    &tinc_bin,
                    sock_ref,
                    &["split", "--target-tag", &tag, "--direction", "h"],
                )?;
                run_tinc(
                    &tinc_bin,
                    sock_ref,
                    &["split", "--target-tag", &tag, "--direction", "v"],
                )?;
                run_tinc(
                    &tinc_bin,
                    sock_ref,
                    &["send", "--tag", &tag, "--enter", "seq 1 20000"],
                )?;
                thread::sleep(Duration::from_secs(3));
            }
            other => return Err(format!("未知性能场景: {other}")),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_LOG: &str = "\
[TINC_PERF w=1] enabled (interval=2s)
[TINC_PERF w=1] fps=60.0 frames=120 skip=0 slow=0 partial=110/120 panes=1 rows=40 draw_ms(avg=1.20 p50=1.05 p95=2.40 max=3.80) redraw_ms(p50=2.10 p95=4.50 max=6.20) ptr_ms(p50=3.10 p95=5.40 max=7.00) req=130(dup=10) pty(act=240/f120 bg=12/f0) src(pty=100 in=5 move=15 wheel=0 timer=10 other=0)
[TINC_PERF w=2] fps=12.0 frames=24 skip=1 slow=2 partial=6/24 panes=4 rows=40 draw_ms(avg=3.50 p50=3.00 p95=9.50 max=12.10) redraw_ms(p50=8.00 p95=18.20 max=21.00) req=24(dup=0) pty(act=40/f24 bg=0/f0) src(pty=20 in=0 move=0 wheel=0 timer=4 other=0)
";

    #[test]
    fn parses_standard_and_ptr_lines() {
        let samples = parse_perf_log(SAMPLE_LOG);
        assert_eq!(samples.len(), 2);

        let s1 = &samples[0];
        assert_eq!(s1.window_key, 1);
        assert_eq!(s1.frames, 120);
        assert_eq!(s1.partial_frames, 110);
        assert_eq!(s1.total_frames, 120);
        assert_eq!(s1.req_total, 130);
        assert_eq!(s1.req_dup, 10);
        assert_eq!(s1.pty_act, 240);
        assert_eq!(s1.pty_act_frames, 120);
        assert_eq!(s1.pty_bg, 12);
        assert_eq!(s1.pty_bg_frames, 0);
        assert_eq!(s1.ptr_p95_ms, Some(5.40));
        assert!((s1.draw_p95_ms - 2.40).abs() < 1e-6);

        let s2 = &samples[1];
        assert_eq!(s2.window_key, 2);
        assert_eq!(s2.skip, 1);
        assert_eq!(s2.slow, 2);
        assert_eq!(s2.ptr_p95_ms, None);
    }

    #[test]
    fn summarizes_and_evaluates_thresholds() {
        let samples = parse_perf_log(SAMPLE_LOG);
        let summaries = summarize_by_window(&samples);
        assert_eq!(summaries.len(), 2);

        let w1_only = &summaries[..1];
        let strict = PerfThresholds {
            min_partial_ratio: Some(0.90),
            ..PerfThresholds::default()
        };
        assert!(evaluate_thresholds(w1_only, &strict).is_empty());

        let failures = evaluate_thresholds(&summaries, &strict);
        assert_eq!(failures.len(), 5);
        assert!(failures.iter().any(|f| f.contains("slow=2")));
        assert!(failures.iter().any(|f| f.contains("skip=1")));
        assert!(failures.iter().any(|f| f.contains("draw_p95=9.50ms")));
        assert!(failures.iter().any(|f| f.contains("redraw_p95=18.20ms")));
        assert!(failures.iter().any(|f| f.contains("partial_ratio=25.0%")));

        let md = format_report(&summaries, &failures, true);
        assert!(md.contains("| Win |"));
        assert!(md.contains("Result: FAIL"));
    }

    #[test]
    fn parse_options_validates_flags() {
        assert!(parse_options(&[]).is_err());
        assert!(parse_options(&["--from-log".into()]).is_err());
        assert!(
            parse_options(&[
                "--from-log".into(),
                "a.log".into(),
                "--min-partial-ratio".into(),
                "1.5".into()
            ])
            .is_err()
        );

        let ok = parse_options(&[
            "--from-log".into(),
            "perf.log".into(),
            "--max-draw-p95".into(),
            "4.0".into(),
            "--min-partial-ratio".into(),
            "0.8".into(),
            "--markdown".into(),
        ])
        .unwrap();
        assert_eq!(ok.from_log.as_deref(), Some(Path::new("perf.log")));
        assert!((ok.thresholds.max_draw_p95_ms - 4.0).abs() < 1e-6);
        assert_eq!(ok.thresholds.min_partial_ratio, Some(0.8));
        assert!(ok.markdown);
    }
}
