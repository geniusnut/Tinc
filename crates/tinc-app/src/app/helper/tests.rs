//! `app/helper.rs` 内联测试模块，按模块治理要求独立成文件。

use super::{
    PaneActiveReason, PaneRoute, PaneSessionActivity, classify_pane_session_activity,
    resolve_pane_route, should_keep_daemon_session,
};
use crate::app::settings::prefs::LocalKeepAlive;

#[test]
fn resolve_route_selects_daemon_for_keep_alive_modes_and_saved_session() {
    assert_eq!(
        resolve_pane_route(LocalKeepAlive::Off, None, None),
        PaneRoute::Pipe
    );
    assert_eq!(
        resolve_pane_route(LocalKeepAlive::BusyOnly, None, None),
        PaneRoute::Daemon { socket: None }
    );
    assert_eq!(
        resolve_pane_route(LocalKeepAlive::All, None, None),
        PaneRoute::Daemon { socket: None }
    );
    assert_eq!(
        resolve_pane_route(
            LocalKeepAlive::Off,
            Some("sess-42"),
            Some("/tmp/tinc-pty/daemon-v1-100.sock"),
        ),
        PaneRoute::Daemon {
            socket: Some("/tmp/tinc-pty/daemon-v1-100.sock".to_owned()),
        }
    );
    assert_eq!(
        resolve_pane_route(LocalKeepAlive::Off, Some("sess-42"), None),
        PaneRoute::Daemon { socket: None }
    );
}

#[test]
fn should_keep_daemon_session_enforces_busy_only_all_and_off() {
    assert!(!should_keep_daemon_session(LocalKeepAlive::Off, true, false));
    assert!(!should_keep_daemon_session(LocalKeepAlive::Off, false, false));

    assert!(should_keep_daemon_session(LocalKeepAlive::BusyOnly, true, false));
    assert!(!should_keep_daemon_session(LocalKeepAlive::BusyOnly, false, false));
    assert!(!should_keep_daemon_session(LocalKeepAlive::BusyOnly, true, true));

    assert!(should_keep_daemon_session(LocalKeepAlive::All, true, false));
    assert!(should_keep_daemon_session(LocalKeepAlive::All, false, false));
    assert!(!should_keep_daemon_session(LocalKeepAlive::All, false, true));
}

#[test]
fn classify_session_activity_separates_active_from_idle() {
    // 本地空闲 Shell：不活跃，BusyOnly 不保活。
    let local_idle = classify_pane_session_activity(false, false, false, false);
    assert_eq!(local_idle, PaneSessionActivity::Inactive);
    assert!(!should_keep_daemon_session(
        LocalKeepAlive::BusyOnly,
        local_idle.is_active(),
        false
    ));

    // 未退出的空闲 Agent 会话：活跃，BusyOnly 保活。
    let agent_idle = classify_pane_session_activity(false, false, false, true);
    assert_eq!(
        agent_idle,
        PaneSessionActivity::Active(PaneActiveReason::AgentSession)
    );
    assert!(should_keep_daemon_session(
        LocalKeepAlive::BusyOnly,
        agent_idle.is_active(),
        false
    ));

    // 未退出的空闲远程/提权会话：活跃，BusyOnly 保活。
    let remote_idle = classify_pane_session_activity(false, false, true, false);
    assert_eq!(
        remote_idle,
        PaneSessionActivity::Active(PaneActiveReason::ExternalSession)
    );
    assert!(should_keep_daemon_session(
        LocalKeepAlive::BusyOnly,
        remote_idle.is_active(),
        false
    ));

    // 运行中任务优先级最高。
    assert_eq!(
        classify_pane_session_activity(false, true, true, true),
        PaneSessionActivity::Active(PaneActiveReason::RunningTask)
    );

    // 已退出后无论原会话类型均不活跃，也不保活。
    let exited_agent = classify_pane_session_activity(true, true, true, true);
    assert_eq!(exited_agent, PaneSessionActivity::Inactive);
    assert!(!should_keep_daemon_session(
        LocalKeepAlive::BusyOnly,
        exited_agent.is_active(),
        true
    ));
}

#[test]
fn apply_frame_with_smooth_scroll_handles_slack_clear_and_requested() {
    use winc_pty::protocol::{Cursor, Frame, Line, Modes, Size};

    let make_tab = |history_end: u64, slack: f32| {
        let mut tab = crate::app::terminal::TermTab::new(
            1,
            Size {
                cols: 80,
                rows: 4,
                width: 0,
                height: 0,
            },
        );
        tab.rows = (0..4)
            .map(|i| Line {
                text: format!("row-{i}"),
                ..Line::default()
            })
            .collect();
        tab.history = (0, history_end);
        tab.slack = slack;
        tab.requested = Some((0, 10));
        tab
    };
    let make_frame = |history_end: u64, scroll: u16, cleared: u64| Frame {
        cols: 80,
        rows: 4,
        full: false,
        scroll,
        lines: Vec::new(),
        cursor: Cursor::default(),
        modes: Modes::default(),
        keyboard: 0,
        history: (0, history_end),
        cleared,
    };

    // 首次滚屏扣除 `slack` 消除顶部停滞死区，同时预填缓存且不覆盖在途 `requested`。
    let mut tab = make_tab(0, 0.3);
    let (clear, grown) = super::apply_frame_with_smooth_scroll(&mut tab, make_frame(1, 1, 0), true);
    assert!(!clear);
    assert!((grown - 0.7).abs() < 1e-6);
    assert_eq!(tab.requested, Some((0, 10)));
    assert_eq!(tab.line(0).map(|l| l.text.as_str()), Some("row-0"));

    // 清屏（`cleared` 变化）立即请求清除平滑滚动动画。
    let mut cleared_tab = make_tab(5, 0.0);
    let (clear2, grown2) =
        super::apply_frame_with_smooth_scroll(&mut cleared_tab, make_frame(6, 1, 5), true);
    assert!(clear2);
    assert_eq!(grown2, 0.0);

    // 高度变化（拖拽缩放期间 `grid_rows != rows.len()`）不触发平滑滚动。
    let mut resizing_tab = make_tab(5, 0.0);
    resizing_tab.shown = 6;
    let (clear3, grown3) =
        super::apply_frame_with_smooth_scroll(&mut resizing_tab, make_frame(6, 1, 0), true);
    assert!(clear3);
    assert_eq!(grown3, 0.0);
}
