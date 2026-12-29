//! 序列解析辅助函数的测试：base64 解码、`file://` 地址取路径、256 色表的颜色值。

use super::*;

#[test]
fn malformed_or_unsigned_open_requests_are_ignored() {
    let mut terminal = crate::Terminal::new(80, 24, 0);
    let send = |terminal: &mut crate::Terminal, request: &str| {
        terminal.feed(format!("\x1b]777;winc-open;{request}\x07").as_bytes());
        assert!(terminal.take_events().is_empty(), "{request}");
    };
    send(&mut terminal, "nonce=secret;file;0;0;/a.rs");
    terminal.set_nonce(String::new());
    send(&mut terminal, "nonce=;file;0;0;/a.rs");
    terminal.set_nonce("secret".into());
    for request in [
        "nonce=wrong;file;0;0;/a.rs",
        "file;0;0;/a.rs",
        "nonce=secret;file;0;0;/a.rs;extra",
        "nonce=secret;other;0;0;/a.rs",
        "nonce=secret;file;0;0;a.rs",
        "nonce=secret;file;0;0;",
        "nonce=secret;file;0;0;/a%00.rs",
        "nonce=secret;file;0;0;/a%0A.rs",
        "nonce=secret;file;0;0;/a%7F.rs",
        "nonce=secret;file;0;0;/a%C2%85.rs",
        "nonce=secret;file;0;0;/a/%2e%2e/b.rs",
        "nonce=secret;dir;1;0;/src",
        "nonce=secret;dir;0;1;/src",
        "nonce=secret;file;0;1;/a.rs",
        "nonce=secret;file;+1;0;/a.rs",
        "nonce=secret;file;18446744073709551616;0;/a.rs",
    ] {
        send(&mut terminal, request);
    }
    send(
        &mut terminal,
        &format!("nonce=secret;file;0;0;/{}", "x".repeat(MAX_OPEN)),
    );
}

#[test]
fn osc_color_queries_and_mode_2031_reply_with_theme() {
    use crate::protocol::Theme;

    let light = Theme {
        fg: [0x11, 0x22, 0x33],
        bg: [0xfa, 0xfb, 0xfc],
        cursor: [0x44, 0x55, 0x66],
        palette: [[0xaa, 0xbb, 0xcc]; 16],
    };
    let dark = Theme {
        fg: [0xee, 0xee, 0xee],
        bg: [0x10, 0x12, 0x14],
        cursor: [0xff, 0xff, 0xff],
        palette: [[0x22, 0x33, 0x44]; 16],
    };

    // 未设置主题时静默忽略。
    let mut terminal = crate::Terminal::new(80, 24, 0);
    terminal.feed(b"\x1b]11;?\x07\x1b]11;?\x1b\\\x1b[?996n");
    assert!(terminal.take_responses().is_empty());

    // 设置浅色主题后：BEL / ST / 逐字节分片均正常回复。
    terminal.set_theme(Some(light));
    terminal.feed(b"\x1b]11;?\x07");
    let expected_bel = if cfg!(windows) {
        "\x1b]11;rgb:fafa/fbfb/fcfc\x1b\\"
    } else {
        "\x1b]11;rgb:fafa/fbfb/fcfc\x07"
    };
    assert_eq!(
        String::from_utf8(terminal.take_responses()).unwrap(),
        expected_bel
    );

    // ST 结束符 + 逐字节分片喂入。
    for &b in b"\x1b]11;?\x1b\\" {
        terminal.feed(&[b]);
    }
    assert_eq!(
        String::from_utf8(terminal.take_responses()).unwrap(),
        "\x1b]11;rgb:fafa/fbfb/fcfc\x1b\\"
    );

    // OSC 10 / 12 / 4 与 Mode 2031 查询和切换推送。
    terminal.feed(b"\x1b]10;?\x1b\\\x1b]12;?\x1b\\\x1b]4;0;?\x1b\\\x1b[?996n\x1b[?2031h");
    assert_eq!(
        String::from_utf8(terminal.take_responses()).unwrap(),
        "\x1b]10;rgb:1111/2222/3333\x1b\\\x1b]12;rgb:4444/5555/6666\x1b\\\x1b]4;0;rgb:aaaa/bbbb/cccc\x1b\\\x1b[?997;2n"
    );

    terminal.set_theme(Some(dark));
    assert_eq!(
        String::from_utf8(terminal.take_responses()).unwrap(),
        "\x1b[?997;1n"
    );
}
