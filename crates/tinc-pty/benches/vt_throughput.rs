#![allow(missing_docs)]

use std::hint::black_box;
use std::time::Instant;

use winc_pty::Terminal;

fn repeat_to_bytes(pattern: &[u8], target_len: usize) -> Vec<u8> {
    let mut buf = Vec::with_capacity(target_len + pattern.len());
    while buf.len() < target_len {
        buf.extend_from_slice(pattern);
    }
    buf.truncate(target_len);
    buf
}

fn bench_feed(name: &str, cols: usize, rows: usize, payload: &[u8]) {
    let mut term = Terminal::new(cols, rows, 4096);
    let chunk_size = 64 * 1024;
    let start = Instant::now();
    for chunk in payload.chunks(chunk_size) {
        term.feed(chunk);
    }
    let frame = term.take_frame();
    black_box(&frame);
    let elapsed = start.elapsed();
    let mib = payload.len() as f64 / (1024.0 * 1024.0);
    let mib_per_s = mib / elapsed.as_secs_f64().max(1e-9);
    println!(
        "{name:<22} {:>6.2} MiB  {:>8.2} ms  {:>8.1} MiB/s",
        mib,
        elapsed.as_secs_f64() * 1000.0,
        mib_per_s
    );
}

fn bench_scroll_frames(name: &str, total_lines: usize, batch_lines: usize) {
    let mut term = Terminal::new(120, 40, 10_000);
    let mut batch = String::with_capacity(batch_lines * 48);
    let mut frames = 0u64;
    let start = Instant::now();
    let mut i = 0usize;
    while i < total_lines {
        batch.clear();
        let end = (i + batch_lines).min(total_lines);
        for line in i..end {
            batch.push_str("log line ");
            batch.push_str(&line.to_string());
            batch.push_str(" status=ok latency=1.2ms\r\n");
        }
        term.feed(batch.as_bytes());
        if let Some(frame) = term.take_frame() {
            black_box(frame);
            frames += 1;
        }
        i = end;
    }
    let elapsed = start.elapsed();
    let lines_per_s = total_lines as f64 / elapsed.as_secs_f64().max(1e-9);
    println!(
        "{name:<22} {:>6} lines {:>8.2} ms  {:>8.0} lines/s (frames={frames})",
        total_lines,
        elapsed.as_secs_f64() * 1000.0,
        lines_per_s
    );
}

fn main() {
    println!("winc-pty VT throughput benchmarks:");
    let ascii = repeat_to_bytes(
        b"2026-12-30T09:00:00Z INFO tinc::pty worker processed packet seq=12345 bytes=4096 status=ok\r\n",
        16 * 1024 * 1024,
    );
    bench_feed("ascii_16mib", 120, 40, &ascii);

    let truecolor = repeat_to_bytes(
        b"\x1b[38;2;97;175;239mINFO\x1b[0m \x1b[38;2;152;195;121mOK\x1b[0m \x1b[48;2;40;44;52m\x1b[38;2;224;108;117mpayload=0xDEADBEEF\x1b[0m\r\n",
        8 * 1024 * 1024,
    );
    bench_feed("truecolor_8mib", 120, 40, &truecolor);

    let cjk_emoji = repeat_to_bytes(
        "终端渲染性能基准测试 🚀 status=运行中 elapsed=1.25ms 中文宽度与Emoji混排 ✅\r\n".as_bytes(),
        4 * 1024 * 1024,
    );
    bench_feed("cjk_emoji_4mib", 120, 40, &cjk_emoji);

    bench_scroll_frames("scroll_frames_100k", 100_000, 64);
}
