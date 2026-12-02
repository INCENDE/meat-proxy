//! Turning key events and pastes into the bytes a terminal would send.
//!
//! The terminal inside the pane is a plain xterm-style one: Claude never
//! gets an answer to its kitty keyboard query, so it reads legacy encodings,
//! and that is what `encode` produces whatever the outer terminal reports.

use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use tui_term::vt100::MouseProtocolEncoding;

/// The bytes for `key`, or `None` for keys a legacy terminal can't send
/// (media keys, bare modifiers, F13+, …). `app_cursor` is DECCKM
/// (application cursor keys), which changes the arrow and Home/End codes.
pub fn encode(key: &KeyEvent, app_cursor: bool) -> Option<Vec<u8>> {
    let mods = key.modifiers;
    let shift = mods.contains(KeyModifiers::SHIFT);
    let alt = mods.contains(KeyModifiers::ALT);
    let ctrl = mods.contains(KeyModifiers::CONTROL);
    // xterm's modifier parameter: 1 + shift + 2·alt + 4·ctrl.
    let m = 1 + u8::from(shift) + 2 * u8::from(alt) + 4 * u8::from(ctrl);

    let with_alt = |mut bytes: Vec<u8>| {
        if alt {
            bytes.insert(0, 0x1b);
        }
        bytes
    };
    // CSI {n} ~, or CSI {n};{m} ~ with modifiers.
    let tilde = |n: u8| {
        if m == 1 {
            format!("\x1b[{n}~").into_bytes()
        } else {
            format!("\x1b[{n};{m}~").into_bytes()
        }
    };
    // SS3 {c} / CSI {c} without modifiers, CSI 1;{m} {c} with.
    let letter = |c: char, ss3: bool| {
        if m != 1 {
            format!("\x1b[1;{m}{c}").into_bytes()
        } else if ss3 {
            format!("\x1bO{c}").into_bytes()
        } else {
            format!("\x1b[{c}").into_bytes()
        }
    };

    Some(match key.code {
        KeyCode::Char(c) if ctrl => with_alt(vec![ctrl_byte(c)?]),
        // The kitty protocol reports ⌥⇧J as ⌥⇧ plus the base key, j.
        KeyCode::Char(c) if shift => with_alt(c.to_ascii_uppercase().to_string().into_bytes()),
        KeyCode::Char(c) => with_alt(c.to_string().into_bytes()),
        KeyCode::Enter if shift || alt => b"\x1b\r".to_vec(),
        // Legacy terminals have no Ctrl+Enter; it arrives as a plain Enter.
        KeyCode::Enter => b"\r".to_vec(),
        KeyCode::Tab => b"\t".to_vec(),
        KeyCode::BackTab => b"\x1b[Z".to_vec(),
        KeyCode::Backspace if ctrl => with_alt(vec![0x08]),
        KeyCode::Backspace => with_alt(vec![0x7f]),
        KeyCode::Esc => with_alt(vec![0x1b]),
        KeyCode::Up => letter('A', app_cursor),
        KeyCode::Down => letter('B', app_cursor),
        KeyCode::Right => letter('C', app_cursor),
        KeyCode::Left => letter('D', app_cursor),
        KeyCode::Home => letter('H', app_cursor),
        KeyCode::End => letter('F', app_cursor),
        KeyCode::Insert => tilde(2),
        KeyCode::Delete => tilde(3),
        KeyCode::PageUp => tilde(5),
        KeyCode::PageDown => tilde(6),
        KeyCode::F(n @ 1..=4) => letter(char::from(b'P' + n - 1), true),
        KeyCode::F(n @ 5..=12) => tilde([15, 17, 18, 19, 20, 21, 23, 24][usize::from(n - 5)]),
        _ => return None,
    })
}

/// The C0 byte for Ctrl+`c`. crossterm reports legacy 0x1C–0x1F as
/// Ctrl+'4'..'7' and 0x00 as Ctrl+' ', so both spellings are accepted.
/// The kitty protocol reports keys as typed (Ctrl+'/', Ctrl+'1'), so those
/// get what xterm sends: Ctrl-/ is 0x1F, and digits with no control
/// code stay digits.
fn ctrl_byte(c: char) -> Option<u8> {
    Some(match c {
        '1' | '9' | '0' => c as u8,
        'a'..='z' => c as u8 - b'a' + 1,
        'A'..='Z' => c as u8 - b'A' + 1,
        ' ' | '@' | '2' => 0x00,
        '[' | '3' => 0x1b,
        '\\' | '4' => 0x1c,
        ']' | '5' => 0x1d,
        '^' | '6' => 0x1e,
        '_' | '-' | '/' | '7' => 0x1f,
        '?' | '8' => 0x7f,
        _ => return None,
    })
}

/// The bytes for pasting `text`. Newlines become CR, as a terminal sends
/// them. ESC is always removed, so the paste can neither end the bracket
/// early (`ESC [201~`) nor inject key sequences; without bracketed paste the
/// other control characters (except tab and CR) go too, so a pasted 0x03
/// isn't a Ctrl-C.
pub fn paste_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    let text = text.replace("\r\n", "\r").replace('\n', "\r");
    let body = text
        .chars()
        .filter(|&c| c != '\x1b')
        .filter(|&c| bracketed || !c.is_ascii_control() || c == '\t' || c == '\r');
    let mut out = Vec::with_capacity(text.len() + 12);
    if bracketed {
        out.extend_from_slice(b"\x1b[200~");
    }
    out.extend(body.collect::<String>().into_bytes());
    if bracketed {
        out.extend_from_slice(b"\x1b[201~");
    }
    out
}

/// The bytes for a mouse event at the 0-based cell (`col`, `row`) of the
/// pane, in the encoding the program asked for, or `None` for events no
/// terminal reports (a release of no button). The older encodings can't
/// name a cell past 223 (UTF-8: 1983), so events beyond land on the last
/// one they can.
pub fn mouse(
    event: &MouseEvent,
    col: u16,
    row: u16,
    encoding: MouseProtocolEncoding,
) -> Option<Vec<u8>> {
    let button = |b: MouseButton| match b {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
    };
    let (code, release): (u32, bool) = match event.kind {
        MouseEventKind::Down(b) => (button(b), false),
        MouseEventKind::Up(b) => (button(b), true),
        MouseEventKind::Drag(b) => (32 + button(b), false),
        MouseEventKind::Moved => (32 + 3, false),
        MouseEventKind::ScrollUp => (64, false),
        MouseEventKind::ScrollDown => (65, false),
        MouseEventKind::ScrollLeft => (66, false),
        MouseEventKind::ScrollRight => (67, false),
    };
    let mods = event.modifiers;
    let code = code
        + 4 * u32::from(mods.contains(KeyModifiers::SHIFT))
        + 8 * u32::from(mods.contains(KeyModifiers::ALT))
        + 16 * u32::from(mods.contains(KeyModifiers::CONTROL));
    let (x, y) = (u32::from(col) + 1, u32::from(row) + 1);
    if encoding == MouseProtocolEncoding::Sgr {
        let end = if release { 'm' } else { 'M' };
        return Some(format!("\x1b[<{code};{x};{y}{end}").into_bytes());
    }
    // The older encodings say only that some button was released.
    let code = if release { code & !3 | 3 } else { code };
    // Each value as one character, 32 + value: a byte, or a UTF-8
    // character.
    let utf8 = encoding == MouseProtocolEncoding::Utf8;
    let max = if utf8 { 2015 - 32 } else { 255 - 32 };
    let mut out = b"\x1b[M".to_vec();
    for v in [code, x.min(max), y.min(max)] {
        let v = 32 + v;
        if utf8 {
            let c = char::from_u32(v).expect("below the surrogates");
            out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
        } else {
            out.push(v as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }
    fn enc(code: KeyCode, mods: KeyModifiers) -> Option<Vec<u8>> {
        encode(&k(code, mods), false)
    }
    fn enc_b(code: KeyCode, mods: KeyModifiers) -> Vec<u8> {
        enc(code, mods).expect("encodes")
    }
    const N: KeyModifiers = KeyModifiers::NONE;
    const S: KeyModifiers = KeyModifiers::SHIFT;
    const A: KeyModifiers = KeyModifiers::ALT;
    const C: KeyModifiers = KeyModifiers::CONTROL;

    #[test]
    fn encode_plain_and_utf8() {
        assert_eq!(enc_b(KeyCode::Char('a'), N), b"a");
        assert_eq!(enc_b(KeyCode::Char('A'), S), b"A");
        assert_eq!(enc_b(KeyCode::Char('é'), N), "é".as_bytes());
    }

    #[test]
    fn encode_ctrl_letters() {
        assert_eq!(enc_b(KeyCode::Char('a'), C), [0x01]);
        assert_eq!(enc_b(KeyCode::Char('A'), C | S), [0x01]);
        assert_eq!(enc_b(KeyCode::Char('j'), C), [0x0a]);
        assert_eq!(enc_b(KeyCode::Char('z'), C), [0x1a]);
    }

    #[test]
    fn encode_ctrl_symbols_both_forms() {
        for (chars, byte) in [
            (&['\\', '4'][..], 0x1c),
            (&[']', '5'], 0x1d),
            (&['^', '6'], 0x1e),
            (&['_', '7', '/'], 0x1f),
            (&[' '], 0x00),
            (&['['], 0x1b),
            (&['?'], 0x7f),
        ] {
            for &c in chars {
                assert_eq!(enc_b(KeyCode::Char(c), C), [byte], "ctrl+{c}");
            }
        }
    }

    #[test]
    fn encode_ctrl_digits_like_xterm() {
        for (c, bytes) in [
            ('1', b"1"),
            ('9', b"9"),
            ('0', b"0"),
            ('2', b"\0"),
            ('8', b"\x7f"),
        ] {
            assert_eq!(enc_b(KeyCode::Char(c), C), bytes, "ctrl+{c}");
        }
    }

    #[test]
    fn encode_alt() {
        assert_eq!(enc_b(KeyCode::Char('x'), A), b"\x1bx");
        assert_eq!(enc_b(KeyCode::Char('a'), A | C), [0x1b, 0x01]);
        assert_eq!(enc_b(KeyCode::Backspace, A), [0x1b, 0x7f]);
        assert_eq!(enc_b(KeyCode::Char('j'), A | S), b"\x1bJ");
        assert_eq!(enc_b(KeyCode::Char('J'), A | S), b"\x1bJ");
    }

    #[test]
    fn encode_enter_variants() {
        assert_eq!(enc_b(KeyCode::Enter, N), b"\r");
        assert_eq!(enc_b(KeyCode::Enter, S), b"\x1b\r");
        assert_eq!(enc_b(KeyCode::Enter, A), b"\x1b\r");
        assert_eq!(enc_b(KeyCode::Enter, C), b"\r");
    }

    #[test]
    fn encode_cursor_keys() {
        assert_eq!(enc_b(KeyCode::Up, N), b"\x1b[A");
        assert_eq!(enc_b(KeyCode::Left, N), b"\x1b[D");
        assert_eq!(encode(&k(KeyCode::Up, N), true).unwrap(), b"\x1bOA");
        assert_eq!(encode(&k(KeyCode::Right, N), true).unwrap(), b"\x1bOC");
        assert_eq!(enc_b(KeyCode::Right, C), b"\x1b[1;5C");
        assert_eq!(enc_b(KeyCode::Up, S), b"\x1b[1;2A");
        assert_eq!(encode(&k(KeyCode::Up, S), true).unwrap(), b"\x1b[1;2A");
        assert_eq!(enc_b(KeyCode::Home, N), b"\x1b[H");
        assert_eq!(enc_b(KeyCode::End, N), b"\x1b[F");
        assert_eq!(encode(&k(KeyCode::Home, N), true).unwrap(), b"\x1bOH");
        assert_eq!(encode(&k(KeyCode::End, N), true).unwrap(), b"\x1bOF");
    }

    #[test]
    fn encode_tilde_and_fkeys() {
        assert_eq!(enc_b(KeyCode::Insert, N), b"\x1b[2~");
        assert_eq!(enc_b(KeyCode::Delete, N), b"\x1b[3~");
        assert_eq!(enc_b(KeyCode::PageUp, N), b"\x1b[5~");
        assert_eq!(enc_b(KeyCode::PageDown, N), b"\x1b[6~");
        assert_eq!(enc_b(KeyCode::Delete, C), b"\x1b[3;5~");
        assert_eq!(enc_b(KeyCode::F(1), N), b"\x1bOP");
        assert_eq!(enc_b(KeyCode::F(4), N), b"\x1bOS");
        assert_eq!(enc_b(KeyCode::F(1), S), b"\x1b[1;2P");
        assert_eq!(enc_b(KeyCode::F(5), N), b"\x1b[15~");
        assert_eq!(enc_b(KeyCode::F(12), N), b"\x1b[24~");
        assert_eq!(enc_b(KeyCode::F(5), S), b"\x1b[15;2~");
        assert_eq!(enc(KeyCode::F(13), N), None);
    }

    #[test]
    fn encode_misc() {
        assert_eq!(enc_b(KeyCode::Tab, N), b"\t");
        assert_eq!(enc_b(KeyCode::BackTab, S), b"\x1b[Z");
        assert_eq!(enc_b(KeyCode::Esc, N), b"\x1b");
        assert_eq!(enc_b(KeyCode::Backspace, N), b"\x7f");
        assert_eq!(enc_b(KeyCode::Backspace, C), [0x08]);
        assert_eq!(enc(KeyCode::CapsLock, N), None);
        assert_eq!(enc(KeyCode::Char('.'), C), None);
    }

    #[test]
    fn mouse_encodings() {
        use MouseProtocolEncoding::*;
        let m = |kind, modifiers| MouseEvent {
            kind,
            column: 0,
            row: 0,
            modifiers,
        };
        let left = MouseButton::Left;
        let enc = |kind, mods, col, row, e| mouse(&m(kind, mods), col, row, e).unwrap();
        let up = MouseEventKind::ScrollUp;
        assert_eq!(enc(up, N, 0, 0, Sgr), b"\x1b[<64;1;1M");
        assert_eq!(
            enc(MouseEventKind::ScrollDown, N, 9, 4, Sgr),
            b"\x1b[<65;10;5M"
        );
        assert_eq!(
            enc(MouseEventKind::Down(left), N, 2, 3, Sgr),
            b"\x1b[<0;3;4M"
        );
        assert_eq!(
            enc(MouseEventKind::Drag(left), N, 2, 3, Sgr),
            b"\x1b[<32;3;4M"
        );
        assert_eq!(enc(MouseEventKind::Moved, N, 2, 3, Sgr), b"\x1b[<35;3;4M");
        let right_up = MouseEventKind::Up(MouseButton::Right);
        assert_eq!(enc(right_up, N, 2, 3, Sgr), b"\x1b[<2;3;4m");
        assert_eq!(enc(right_up, N, 2, 3, Default), b"\x1b[M##$");
        assert_eq!(
            enc(MouseEventKind::Down(left), S | C, 0, 0, Sgr),
            b"\x1b[<20;1;1M"
        );
        assert_eq!(enc(up, N, 0, 1, Default), b"\x1b[M`!\"");
        assert_eq!(enc(up, N, 300, 0, Default), b"\x1b[M`\xff!");
        assert_eq!(enc(up, N, 300, 0, Utf8), "\x1b[M`\u{14d}!".as_bytes());
    }

    #[test]
    fn paste_bracketed_wraps_and_strips_esc() {
        assert_eq!(
            paste_bytes("a\x1b[201~b\r\nc", true),
            b"\x1b[200~a[201~b\rc\x1b[201~"
        );
    }

    #[test]
    fn paste_unbracketed_strips_controls() {
        assert_eq!(paste_bytes("x\x03y\tz\n", false), b"xy\tz\r");
    }
}
