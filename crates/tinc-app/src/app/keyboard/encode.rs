//! 键盘事件到 PTY 字节的编码逻辑；从 `keyboard.rs` 拆出。

use super::*;

fn encode_macos_super_key(
    logical_key: &Key,
    m: ModifiersState,
    modes: Modes,
    keyboard: u8,
) -> Option<Vec<u8>> {
    let encode = |key, mods| {
        let mut bytes = Vec::new();
        input::encode(key, mods, modes, keyboard, &mut bytes).then_some(bytes)
    };
    let alternate = modes.has(Modes::ALT_SCREEN);
    let editing = !alternate && keyboard == 0;
    // 主屏按程序请求的键盘协议发送 ⌃A、⌃E；备用屏发送 Home、End，避免在 Vim 等程序中误触发修改命令。
    if !editing && m != ModifiersState::SUPER {
        return None;
    }
    let plain = Mods::default();
    let ctrl = Mods {
        ctrl: true,
        ..plain
    };
    match logical_key {
        Key::Named(NamedKey::ArrowLeft) if alternate => encode(TermKey::Home, plain),
        Key::Named(NamedKey::ArrowRight) if alternate => encode(TermKey::End, plain),
        Key::Named(NamedKey::ArrowLeft) => encode(TermKey::Char('a'), ctrl),
        Key::Named(NamedKey::ArrowRight) => encode(TermKey::Char('e'), ctrl),
        Key::Named(NamedKey::Backspace) if editing => encode(TermKey::Char('u'), ctrl),
        _ => None,
    }
}

pub(super) fn encode_key(
    event: &KeyEvent,
    m: ModifiersState,
    option_meta: bool,
    shift_enter_newline: bool,
    modes: Modes,
    keyboard: u8,
) -> Option<Vec<u8>> {
    let alt_meta = m.alt_key() && option_meta;
    let mods = Mods {
        shift: m.shift_key(),
        alt: alt_meta,
        ctrl: m.control_key(),
    };
    if shift_enter_newline
        && keyboard == 0
        && mods.shift
        && !mods.ctrl
        && !alt_meta
        && !m.super_key()
        && matches!(&event.logical_key, Key::Named(NamedKey::Enter))
    {
        return Some(b"\x1b[13;2u".to_vec());
    }
    let encode = |key, mods| {
        let mut bytes = Vec::new();
        input::encode(key, mods, modes, keyboard, &mut bytes).then_some(bytes)
    };
    let editing = !modes.has(Modes::ALT_SCREEN) && keyboard == 0;
    if cfg!(target_os = "macos") && m.super_key() {
        return encode_macos_super_key(&event.logical_key, m, modes, keyboard);
    }
    if alt_meta && !mods.ctrl && editing {
        match &event.logical_key {
            Key::Named(NamedKey::ArrowLeft) => return Some(b"\x1bb".to_vec()),
            Key::Named(NamedKey::ArrowRight) => return Some(b"\x1bf".to_vec()),
            Key::Named(NamedKey::Backspace) => return Some(b"\x1b\x7f".to_vec()),
            _ => {}
        }
    }
    let key = match &event.logical_key {
        Key::Named(NamedKey::Process) if mods.ctrl || mods.alt => {
            let c = key_base_char(event, m)?;
            let c = if mods.shift && keyboard == 0 {
                shifted(c)
            } else {
                c
            };
            TermKey::Char(c)
        }
        Key::Named(named) => match named {
            NamedKey::Enter => TermKey::Enter,
            NamedKey::Tab => TermKey::Tab,
            NamedKey::Backspace => TermKey::Backspace,
            NamedKey::Escape => TermKey::Escape,
            NamedKey::ArrowUp => TermKey::Up,
            NamedKey::ArrowDown => TermKey::Down,
            NamedKey::ArrowLeft => TermKey::Left,
            NamedKey::ArrowRight => TermKey::Right,
            NamedKey::Home => TermKey::Home,
            NamedKey::End => TermKey::End,
            NamedKey::PageUp => TermKey::PageUp,
            NamedKey::PageDown => TermKey::PageDown,
            NamedKey::Insert => TermKey::Insert,
            NamedKey::Delete => TermKey::Delete,
            NamedKey::Space if mods.ctrl || mods.alt => TermKey::Char(' '),
            NamedKey::Space => TermKey::Text(" "),
            NamedKey::F1 => TermKey::F(1),
            NamedKey::F2 => TermKey::F(2),
            NamedKey::F3 => TermKey::F(3),
            NamedKey::F4 => TermKey::F(4),
            NamedKey::F5 => TermKey::F(5),
            NamedKey::F6 => TermKey::F(6),
            NamedKey::F7 => TermKey::F(7),
            NamedKey::F8 => TermKey::F(8),
            NamedKey::F9 => TermKey::F(9),
            NamedKey::F10 => TermKey::F(10),
            NamedKey::F11 => TermKey::F(11),
            NamedKey::F12 => TermKey::F(12),
            _ => return None,
        },
        _ if mods.ctrl || mods.alt => {
            let c = key_base_char(event, m)?;
            let c = if mods.shift && keyboard == 0 {
                shifted(c)
            } else {
                c
            };
            TermKey::Char(c)
        }
        _ => {
            let text = event.text.as_deref()?;
            if text.chars().any(char::is_control) {
                return None;
            }
            TermKey::Text(text)
        }
    };
    encode(key, mods)
}

fn shifted(c: char) -> char {
    match c {
        'a'..='z' => c.to_ascii_uppercase(),
        '1' => '!',
        '2' => '@',
        '3' => '#',
        '4' => '$',
        '5' => '%',
        '6' => '^',
        '7' => '&',
        '8' => '*',
        '9' => '(',
        '0' => ')',
        '-' => '_',
        '=' => '+',
        '[' => '{',
        ']' => '}',
        '\\' => '|',
        ';' => ':',
        '\'' => '"',
        ',' => '<',
        '.' => '>',
        '/' => '?',
        '`' => '~',
        _ => c,
    }
}

#[cfg(test)]
mod tests {
    use super::encode_macos_super_key;
    use winc_pty::protocol::Modes;
    use winit::keyboard::{Key, ModifiersState, NamedKey};

    #[test]
    fn macos_command_arrows_encode_by_screen_and_keyboard_protocol() {
        let mut alt = Modes::default();
        alt.set(Modes::ALT_SCREEN, true);
        let cmd = ModifiersState::SUPER;

        // 主屏普通模式：⌃A / ⌃E / ⌃U
        assert_eq!(
            encode_macos_super_key(&Key::Named(NamedKey::ArrowLeft), cmd, Modes::default(), 0),
            Some(vec![0x01])
        );
        assert_eq!(
            encode_macos_super_key(&Key::Named(NamedKey::ArrowRight), cmd, Modes::default(), 0),
            Some(vec![0x05])
        );
        assert_eq!(
            encode_macos_super_key(&Key::Named(NamedKey::Backspace), cmd, Modes::default(), 0),
            Some(vec![0x15])
        );

        // 备用屏：发送 Home / End，避免误触发 Vim ⌃A
        assert_eq!(
            encode_macos_super_key(&Key::Named(NamedKey::ArrowLeft), cmd, alt, 0).as_deref(),
            Some(&b"\x1b[H"[..])
        );
        assert_eq!(
            encode_macos_super_key(&Key::Named(NamedKey::ArrowRight), cmd, alt, 0).as_deref(),
            Some(&b"\x1b[F"[..])
        );
        assert_eq!(
            encode_macos_super_key(&Key::Named(NamedKey::Backspace), cmd, alt, 0),
            None
        );

        // 启用 Kitty 键盘协议的主屏：按协议编码 ⌃A，且不吞掉额外修饰键
        assert!(
            encode_macos_super_key(&Key::Named(NamedKey::ArrowLeft), cmd, Modes::default(), 1)
                .is_some()
        );
        assert_eq!(
            encode_macos_super_key(
                &Key::Named(NamedKey::ArrowLeft),
                cmd | ModifiersState::SHIFT,
                Modes::default(),
                1
            ),
            None
        );
    }
}
