#![allow(missing_docs)]

use std::hint::black_box;
use std::time::Instant;

use tinc_pty::protocol::{
    CtrlRequest, CtrlResponse, FrameDecoder, RawFrame, SessionInfo, decode_ctrl_request,
    decode_ctrl_response, decode_pty_message, encode_ctrl_request, encode_ctrl_response,
    encode_pty_message,
};
use winc_pty::Terminal;
use winc_pty::protocol::FromHelper;

fn sample_frame() -> FromHelper {
    let mut term = Terminal::new(80, 24, 100);
    for row in 0..24 {
        let line = format!(
            "\x1b[38;2;97;175;239m[{row:02}]\x1b[0m tinc-pty frame benchmark payload row={row:02} \x1b[32mOK\x1b[0m\r\n"
        );
        term.feed(line.as_bytes());
    }
    let frame = term.take_frame().expect("frame produced");
    FromHelper::Frame { tab: 1, frame }
}

fn bench_pty_frame_codec(iterations: usize) {
    let msg = sample_frame();
    let mut wire = Vec::with_capacity(64 * 1024);
    let mut decoder = FrameDecoder::default();
    let mut total_bytes = 0usize;

    let start = Instant::now();
    for _ in 0..iterations {
        wire.clear();
        encode_pty_message(&msg, &mut wire).expect("encode frame");
        total_bytes += wire.len();
        decoder.push(&wire);
        let raw = decoder
            .next_frame()
            .expect("decode outer frame")
            .expect("frame present");
        if let RawFrame::Pty(payload) = raw {
            let decoded: FromHelper = decode_pty_message(&payload).expect("decode pty message");
            black_box(decoded);
        } else {
            panic!("expected RawFrame::Pty");
        }
    }
    let elapsed = start.elapsed();
    let mib = total_bytes as f64 / (1024.0 * 1024.0);
    let secs = elapsed.as_secs_f64().max(1e-9);
    println!(
        "{:<24} {:>6} iters  {:>8.2} ms  {:>8.0} frames/s  {:>7.1} MiB/s",
        "pty_frame_encode_decode",
        iterations,
        secs * 1000.0,
        iterations as f64 / secs,
        mib / secs
    );
}

fn bench_ctrl_roundtrip(iterations: usize) {
    let req = CtrlRequest::ReconcileDetached {
        request_id: 42,
        keep_sessions: vec!["s-001".into(), "s-002".into(), "s-003".into()],
        kill_busy_unclaimed: true,
    };
    let sessions: Vec<SessionInfo> = (0..8)
        .map(|i| SessionInfo {
            session_id: format!("session-{i:03}"),
            pid: 1000 + i,
            attached: i % 2 == 0,
            title: format!("tab-{i}"),
            cwd: "/Users/example/work/project".into(),
            cols: 120,
            rows: 40,
        })
        .collect();
    let resp = CtrlResponse::SessionList(sessions);

    let mut req_wire = Vec::with_capacity(1024);
    let mut resp_wire = Vec::with_capacity(4096);
    let mut decoder = FrameDecoder::default();
    let mut total_bytes = 0usize;

    let start = Instant::now();
    for _ in 0..iterations {
        req_wire.clear();
        encode_ctrl_request(&req, &mut req_wire).expect("encode ctrl req");
        total_bytes += req_wire.len();
        decoder.push(&req_wire);
        if let Some(RawFrame::Ctrl(payload)) = decoder.next_frame().expect("frame") {
            black_box(decode_ctrl_request(&payload).expect("decode req"));
        } else {
            panic!("expected RawFrame::Ctrl");
        }

        resp_wire.clear();
        encode_ctrl_response(&resp, &mut resp_wire).expect("encode ctrl resp");
        total_bytes += resp_wire.len();
        decoder.push(&resp_wire);
        if let Some(RawFrame::Ctrl(payload)) = decoder.next_frame().expect("frame") {
            black_box(decode_ctrl_response(&payload).expect("decode resp"));
        } else {
            panic!("expected RawFrame::Ctrl");
        }
    }
    let elapsed = start.elapsed();
    let mib = total_bytes as f64 / (1024.0 * 1024.0);
    let secs = elapsed.as_secs_f64().max(1e-9);
    println!(
        "{:<24} {:>6} iters  {:>8.2} ms  {:>8.0} ops/s     {:>7.1} MiB/s",
        "ctrl_roundtrip",
        iterations,
        secs * 1000.0,
        iterations as f64 / secs,
        mib / secs
    );
}

fn main() {
    println!("tinc-pty protocol throughput benchmarks:");
    bench_pty_frame_codec(10_000);
    bench_ctrl_roundtrip(20_000);
}
