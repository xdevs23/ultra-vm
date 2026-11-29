use vte::{Params, Parser, Perform};

const CTRL_Z: u8 = 0x1a;
const CTRL_BACKSLASH: u8 = 0x1c;

const CTRL: u16 = 4;
const LOCKS: u16 = 64 | 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    CtrlZ,
    CtrlBackslash,
    Left,
    Right,
    Char(char),
    Other,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Typed {
    pub key: Key,
    pub bytes: Vec<u8>,
}

#[derive(Default)]
struct Seen {
    event: Option<Event>,
}

enum Event {
    Print(char),
    Execute(u8),
    Csi {
        values: Vec<(u16, u16)>,
        intermediates: Vec<u8>,
        action: char,
    },
    Esc {
        intermediates: Vec<u8>,
        byte: u8,
    },
    Other,
}

impl Perform for Seen {
    fn print(&mut self, c: char) {
        self.event = Some(Event::Print(c));
    }

    fn execute(&mut self, byte: u8) {
        self.event = Some(Event::Execute(byte));
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], _ignore: bool, action: char) {
        let values = params
            .iter()
            .map(|param| {
                (
                    param.first().copied().unwrap_or(0),
                    param.get(1).copied().unwrap_or(0),
                )
            })
            .collect();
        self.event = Some(Event::Csi {
            values,
            intermediates: intermediates.to_vec(),
            action,
        });
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], _ignore: bool, byte: u8) {
        self.event = Some(Event::Esc {
            intermediates: intermediates.to_vec(),
            byte,
        });
    }

    fn osc_dispatch(&mut self, _params: &[&[u8]], _bell_terminated: bool) {
        self.event = Some(Event::Other);
    }

    fn unhook(&mut self) {
        self.event = Some(Event::Other);
    }
}

pub struct Keyboard {
    parser: Parser,
    pending: Vec<u8>,
    single_shift: bool,
    pasting: bool,
}

impl Keyboard {
    pub fn new() -> Self {
        Self {
            parser: Parser::new(),
            pending: Vec::new(),
            single_shift: false,
            pasting: false,
        }
    }

    pub fn feed(&mut self, input: &[u8]) -> Vec<Typed> {
        let mut typed = Vec::new();
        for &byte in input {
            self.pending.push(byte);
            let mut seen = Seen::default();
            self.parser.advance(&mut seen, &[byte]);
            let Some(event) = seen.event else { continue };
            if let Some(key) = self.key(event) {
                typed.push(Typed {
                    key,
                    bytes: std::mem::take(&mut self.pending),
                });
            }
        }
        typed
    }

    pub fn waiting(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn flush(&mut self) -> Option<Typed> {
        self.parser = Parser::new();
        self.single_shift = false;
        (!self.pending.is_empty()).then(|| Typed {
            key: Key::Other,
            bytes: std::mem::take(&mut self.pending),
        })
    }

    fn key(&mut self, event: Event) -> Option<Key> {
        if std::mem::take(&mut self.single_shift) {
            return Some(match event {
                Event::Print('C') => Key::Right,
                Event::Print('D') => Key::Left,
                _ => Key::Other,
            });
        }
        if let Event::Csi {
            values,
            intermediates,
            action: '~',
        } = &event
        {
            if intermediates.is_empty() {
                match values.first().map(|value| value.0) {
                    Some(200) => self.pasting = true,
                    Some(201) => self.pasting = false,
                    _ => {}
                }
            }
        }
        if self.pasting {
            return Some(Key::Other);
        }
        Some(match event {
            Event::Print(c) => Key::Char(c),
            Event::Execute(CTRL_Z) => Key::CtrlZ,
            Event::Execute(CTRL_BACKSLASH) => Key::CtrlBackslash,
            Event::Execute(_) => Key::Other,
            Event::Esc {
                intermediates,
                byte: b'O',
            } if intermediates.is_empty() => {
                self.single_shift = true;
                return None;
            }
            Event::Esc { .. } | Event::Other => Key::Other,
            Event::Csi {
                values,
                intermediates,
                action,
            } => {
                if !intermediates.is_empty() {
                    return Some(Key::Other);
                }
                csi_key(&values, action)
            }
        })
    }
}

fn csi_key(values: &[(u16, u16)], action: char) -> Key {
    let value = |index: usize| values.get(index).map(|value| value.0);
    let only_ctrl = |modifiers: Option<u16>| {
        modifiers.is_some_and(|modifiers| modifiers.saturating_sub(1) & !LOCKS == CTRL)
    };
    let unmodified = |modifiers: Option<u16>| {
        modifiers.is_none_or(|modifiers| modifiers.saturating_sub(1) & !LOCKS == 0)
    };
    let control = |code: Option<u16>| match code {
        Some(122) => Key::CtrlZ,
        Some(92) => Key::CtrlBackslash,
        _ => Key::Other,
    };
    match action {
        'u' if only_ctrl(value(1)) => control(value(0)),
        '~' if value(0) == Some(27) && only_ctrl(value(1)) => control(value(2)),
        'C' if unmodified(value(1)) => Key::Right,
        'D' if unmodified(value(1)) => Key::Left,
        _ => Key::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(input: &[u8]) -> Vec<Key> {
        Keyboard::new()
            .feed(input)
            .into_iter()
            .map(|typed| typed.key)
            .collect()
    }

    #[test]
    fn ctrl_z_is_read_in_every_encoding() {
        assert_eq!(keys(b"\x1a"), [Key::CtrlZ]);
        assert_eq!(keys(b"\x1b[122;5u"), [Key::CtrlZ]);
        assert_eq!(keys(b"\x1b[122;5:1u"), [Key::CtrlZ]);
        assert_eq!(keys(b"\x1b[27;5;122~"), [Key::CtrlZ]);
        assert_eq!(keys(b"\x1b[122;133u"), [Key::CtrlZ]);
    }

    #[test]
    fn ctrl_shift_z_is_not_ctrl_z() {
        assert_eq!(keys(b"\x1b[122;6u"), [Key::Other]);
    }

    #[test]
    fn ctrl_backslash_is_read_in_every_encoding() {
        assert_eq!(keys(b"\x1c"), [Key::CtrlBackslash]);
        assert_eq!(keys(b"\x1b[92;5u"), [Key::CtrlBackslash]);
        assert_eq!(keys(b"\x1b[27;5;92~"), [Key::CtrlBackslash]);
    }

    #[test]
    fn arrows_are_read_in_both_cursor_modes() {
        assert_eq!(keys(b"\x1b[C\x1b[D"), [Key::Right, Key::Left]);
        assert_eq!(keys(b"\x1bOC\x1bOD"), [Key::Right, Key::Left]);
        assert_eq!(keys(b"\x1b[1;2C"), [Key::Other]);
    }

    #[test]
    fn every_byte_is_kept_exactly() {
        let input = b"a\xc3\xa4\x1b[122;5u\x1bOC\x1b[1;2D\x1bx";
        let typed = Keyboard::new().feed(input);
        let rejoined: Vec<u8> = typed.iter().flat_map(|typed| typed.bytes.clone()).collect();
        assert_eq!(rejoined, input);
        assert_eq!(typed[1].key, Key::Char('ä'));
    }

    #[test]
    fn nothing_inside_a_paste_is_a_key() {
        assert_eq!(
            keys(b"\x1b[200~a\x1a\x1b[D\x1b[201~\x1a"),
            [
                Key::Other,
                Key::Other,
                Key::Other,
                Key::Other,
                Key::Other,
                Key::CtrlZ
            ]
        );
    }

    #[test]
    fn a_lone_escape_waits_and_is_flushed_whole() {
        let mut keyboard = Keyboard::new();
        assert!(keyboard.feed(b"\x1b").is_empty());
        assert!(keyboard.waiting());
        let flushed = keyboard.flush().unwrap();
        assert_eq!(flushed.bytes, b"\x1b");
        assert!(!keyboard.waiting());
        let after: Vec<Key> = keyboard
            .feed(b"z")
            .into_iter()
            .map(|typed| typed.key)
            .collect();
        assert_eq!(after, [Key::Char('z')]);
    }

    #[test]
    fn a_key_split_across_reads_is_put_back_together() {
        let mut keyboard = Keyboard::new();
        assert!(keyboard.feed(b"\x1b[12").is_empty());
        let typed = keyboard.feed(b"2;5u");
        assert_eq!(
            typed,
            [Typed {
                key: Key::CtrlZ,
                bytes: b"\x1b[122;5u".to_vec()
            }]
        );
    }
}
