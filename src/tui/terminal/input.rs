//! Pure xterm input encoding. Reserved popup keys are handled by the owner;
//! this module never reads terminal state or writes to a process.
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers as M, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use vt100::{MouseProtocolEncoding as Encoding, MouseProtocolMode as Mode};

pub fn close_key(key: KeyEvent) -> bool {
    key.modifiers.contains(M::CONTROL) && matches!(key.code, KeyCode::Char('4' | '\\'))
}
pub fn key(key: KeyEvent, application: bool) -> Vec<u8> {
    if key.kind == KeyEventKind::Release {
        return vec![];
    }
    let shift = key.modifiers.contains(M::SHIFT);
    let alt = key.modifiers.contains(M::ALT);
    let ctrl = key.modifiers.contains(M::CONTROL);
    let modifier = 1 + u8::from(shift) + 2 * u8::from(alt) + 4 * u8::from(ctrl);
    let final_key = match key.code {
        KeyCode::Up => Some('A'),
        KeyCode::Down => Some('B'),
        KeyCode::Right => Some('C'),
        KeyCode::Left => Some('D'),
        KeyCode::Home => Some('H'),
        KeyCode::End => Some('F'),
        _ => None,
    };
    if let Some(final_key) = final_key {
        return if modifier != 1 {
            format!("\x1b[1;{modifier}{final_key}")
        } else {
            format!("\x1b{}{final_key}", if application { 'O' } else { '[' })
        }
        .into_bytes();
    }
    let tilde = match key.code {
        KeyCode::Insert => Some(2),
        KeyCode::Delete => Some(3),
        KeyCode::PageUp => Some(5),
        KeyCode::PageDown => Some(6),
        KeyCode::F(n @ 5..=12) => Some([15, 17, 18, 19, 20, 21, 23, 24][(n - 5) as usize]),
        _ => None,
    };
    if let Some(code) = tilde {
        return if modifier == 1 {
            format!("\x1b[{code}~")
        } else {
            format!("\x1b[{code};{modifier}~")
        }
        .into_bytes();
    }
    if let KeyCode::F(n @ 1..=4) = key.code {
        let c = (b'P' + n - 1) as char;
        return if modifier == 1 {
            format!("\x1bO{c}")
        } else {
            format!("\x1b[1;{modifier}{c}")
        }
        .into_bytes();
    }
    let mut bytes = match key.code {
        KeyCode::Char(c) if ctrl => {
            let byte = match c.to_ascii_lowercase() {
                c @ 'a'..='z' => c as u8 - b'a' + 1,
                ' ' | '@' | '2' => 0,
                '[' | '3' => 27,
                '\\' | '4' => 28,
                ']' | '5' => 29,
                '^' | '6' => 30,
                '_' | '/' | '7' => 31,
                '?' | '8' => 127,
                _ => return vec![],
            };
            vec![byte]
        }
        KeyCode::Char(c) => c.to_string().into_bytes(),
        KeyCode::Enter => vec![13],
        KeyCode::Tab => vec![9],
        KeyCode::BackTab => return b"\x1b[Z".to_vec(),
        KeyCode::Backspace => vec![127],
        KeyCode::Esc => vec![27],
        _ => return vec![],
    };
    if alt {
        bytes.insert(0, 27);
    }
    bytes
}

pub fn paste(text: &str, bracketed: bool) -> Vec<u8> {
    if bracketed {
        format!("\x1b[200~{}\x1b[201~", text.replace('\x1b', "")).into_bytes()
    } else {
        text.replace("\r\n", "\n").replace('\n', "\r").into_bytes()
    }
}

pub fn mouse(event: MouseEvent, area: Rect, mode: Mode, encoding: Encoding) -> Vec<u8> {
    if mode == Mode::None || !area.contains((event.column, event.row).into()) {
        return vec![];
    }
    let button = |b| match b {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
    };
    let release = matches!(event.kind, MouseEventKind::Up(_));
    let mut b = match event.kind {
        MouseEventKind::Down(b) => button(b),
        MouseEventKind::Up(b) if mode != Mode::Press => button(b),
        MouseEventKind::Drag(b) if matches!(mode, Mode::ButtonMotion | Mode::AnyMotion) => {
            button(b) + 32
        }
        MouseEventKind::Moved if mode == Mode::AnyMotion => 35,
        MouseEventKind::ScrollUp => 64,
        MouseEventKind::ScrollDown => 65,
        _ => return vec![],
    };
    if release && encoding != Encoding::Sgr {
        b = 3;
    }
    if event.modifiers.contains(M::SHIFT) {
        b += 4;
    }
    if event.modifiers.contains(M::ALT) {
        b += 8;
    }
    if event.modifiers.contains(M::CONTROL) {
        b += 16;
    }
    let x = event.column - area.x + 1;
    let y = event.row - area.y + 1;
    match encoding {
        Encoding::Sgr => {
            format!("\x1b[<{b};{x};{y}{}", if release { 'm' } else { 'M' }).into_bytes()
        }
        Encoding::Default if x <= 223 && y <= 223 => {
            vec![27, b'[', b'M', 32 + b, 32 + x as u8, 32 + y as u8]
        }
        Encoding::Utf8 if x <= 2015 && y <= 2015 => format!(
            "\x1b[M{}{}{}",
            char::from(32 + b),
            char::from_u32(32 + x as u32).unwrap(),
            char::from_u32(32 + y as u32).unwrap()
        )
        .into_bytes(),
        _ => vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn control_forms_and_keys() {
        for (c, byte) in [
            ('4', 28),
            ('5', 29),
            ('6', 30),
            ('7', 31),
            (' ', 0),
            ('h', 8),
            ('c', 3),
            ('8', 127),
        ] {
            assert_eq!(
                key(KeyEvent::new(KeyCode::Char(c), M::CONTROL), false),
                [byte]
            );
            assert_eq!(
                key(KeyEvent::new(KeyCode::Char(c), M::CONTROL | M::ALT), false),
                [27, byte]
            );
        }
        for (code, normal, app) in [
            (KeyCode::Up, "\x1b[A", "\x1bOA"),
            (KeyCode::Home, "\x1b[H", "\x1bOH"),
            (KeyCode::F(1), "\x1bOP", "\x1bOP"),
            (KeyCode::F(12), "\x1b[24~", "\x1b[24~"),
        ] {
            assert_eq!(key(KeyEvent::new(code, M::NONE), false), normal.as_bytes());
            assert_eq!(key(KeyEvent::new(code, M::NONE), true), app.as_bytes());
        }
        assert_eq!(
            key(KeyEvent::new(KeyCode::Up, M::CONTROL | M::SHIFT), true),
            b"\x1b[1;6A"
        );
        assert_eq!(
            key(KeyEvent::new(KeyCode::F(5), M::ALT), false),
            b"\x1b[15;3~"
        );
    }
    #[test]
    fn paste_delimiters_and_newlines() {
        assert_eq!(paste("a\r\nb\nc", false), b"a\rb\rc");
        assert_eq!(
            paste("a\x1b[201~b\x1b[200~c", true),
            b"\x1b[200~a[201~b[200~c\x1b[201~"
        );
    }
    #[test]
    fn bracketed_paste_cannot_rebuild_escape_sequences() {
        assert_eq!(
            paste("\x1b[20\x1b[201~1~", true),
            b"\x1b[200~[20[201~1~\x1b[201~"
        );
    }
    #[test]
    fn mouse_filters_coordinates_and_limits() {
        let area = Rect::new(2, 3, 300, 20);
        let mut event = MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Right),
            column: 2,
            row: 3,
            modifiers: M::NONE,
        };
        assert!(mouse(event, area, Mode::Press, Encoding::Sgr).is_empty());
        assert_eq!(
            mouse(event, area, Mode::PressRelease, Encoding::Sgr),
            b"\x1b[<2;1;1m"
        );
        assert_eq!(
            mouse(event, area, Mode::PressRelease, Encoding::Default),
            [27, 91, 77, 35, 33, 33]
        );
        event.column = 225;
        assert!(mouse(event, area, Mode::AnyMotion, Encoding::Default).is_empty());
        assert!(!mouse(event, area, Mode::AnyMotion, Encoding::Utf8).is_empty());
        event.column = 0;
        assert!(mouse(event, area, Mode::AnyMotion, Encoding::Sgr).is_empty());
    }
}
