use std::collections::BTreeMap;
use vte::{Params, Parser, Perform};

const ESC: u8 = 0x1b;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;

const ON_BY_DEFAULT: [u16; 2] = [7, 25];

const SYNCHRONIZED_OUTPUT: u16 = 2026;

const MODIFY_OTHER_KEYS: u16 = 4;

pub fn title_sequence(title: &[u8]) -> Vec<u8> {
    let mut sequence = b"\x1b]0;".to_vec();
    sequence.extend_from_slice(title);
    sequence.push(0x07);
    sequence
}

#[derive(Default)]
struct State {
    private: BTreeMap<u16, bool>,
    kitty: Vec<u16>,
    other_keys: Option<u16>,
    title: Option<Vec<u8>>,
    title_changed: bool,
}

#[derive(Default)]
pub struct Modes {
    parser: Parser,
    state: State,
    in_sequence: bool,
}

impl Modes {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn observe(&mut self, output: &[u8]) {
        for &byte in output {
            let mut observer = Observer {
                state: &mut self.state,
                dispatched: false,
            };
            self.parser.advance(&mut observer, &[byte]);
            self.in_sequence = match byte {
                ESC => true,
                CAN | SUB => false,
                _ if observer.dispatched => false,
                _ => self.in_sequence,
            };
        }
    }

    pub fn between_sequences(&self) -> bool {
        !self.in_sequence
    }

    pub fn title(&self) -> Option<&[u8]> {
        self.state.title.as_deref()
    }

    pub fn title_changed(&mut self) -> bool {
        std::mem::take(&mut self.state.title_changed)
    }

    pub fn off(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"\x1b[0m");
        if self.state.other_keys.is_some() {
            out.extend_from_slice(format!("\x1b[>{MODIFY_OTHER_KEYS}m").as_bytes());
        }
        if !self.state.kitty.is_empty() {
            out.extend_from_slice(format!("\x1b[<{}u", self.state.kitty.len()).as_bytes());
        }
        for (&mode, &on) in self.state.private.iter().rev() {
            let default = ON_BY_DEFAULT.contains(&mode);
            if on != default {
                out.extend_from_slice(private(mode, default).as_bytes());
            }
        }
        out
    }

    pub fn on(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for (&mode, &on) in &self.state.private {
            if mode != SYNCHRONIZED_OUTPUT && on != ON_BY_DEFAULT.contains(&mode) {
                out.extend_from_slice(private(mode, on).as_bytes());
            }
        }
        for flags in &self.state.kitty {
            out.extend_from_slice(format!("\x1b[>{flags}u").as_bytes());
        }
        if let Some(level) = self.state.other_keys {
            out.extend_from_slice(format!("\x1b[>{MODIFY_OTHER_KEYS};{level}m").as_bytes());
        }
        out
    }

    pub fn replay(&self) -> Vec<u8> {
        let mut out = self.on();
        if let Some(title) = self.title() {
            out.extend_from_slice(&title_sequence(title));
        }
        out
    }
}

fn private(mode: u16, on: bool) -> String {
    format!("\x1b[?{mode}{}", if on { 'h' } else { 'l' })
}

fn values(params: &Params) -> impl Iterator<Item = u16> + '_ {
    params
        .iter()
        .map(|param| param.first().copied().unwrap_or(0))
}

struct Observer<'a> {
    state: &'a mut State,
    dispatched: bool,
}

impl Perform for Observer<'_> {
    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], ignore: bool, action: char) {
        self.dispatched = true;
        if ignore {
            return;
        }
        let state = &mut *self.state;
        match (intermediates, action) {
            ([b'?'], 'h' | 'l') => {
                for mode in values(params) {
                    state.private.insert(mode, action == 'h');
                }
            }
            ([b'>'], 'u') => state.kitty.push(values(params).next().unwrap_or(0)),
            ([b'<'], 'u') => {
                let count = values(params)
                    .next()
                    .filter(|&count| count > 0)
                    .unwrap_or(1);
                for _ in 0..count {
                    state.kitty.pop();
                }
            }
            ([b'='], 'u') => {
                let mut values = values(params);
                let flags = values.next().unwrap_or(0);
                let current = state.kitty.last().copied().unwrap_or(0);
                let changed = match values.next().unwrap_or(1) {
                    2 => current | flags,
                    3 => current & !flags,
                    _ => flags,
                };
                match state.kitty.last_mut() {
                    Some(top) => *top = changed,
                    None => state.kitty.push(changed),
                }
            }
            ([b'>'], 'm') => {
                let mut values = values(params);
                if values.next() == Some(MODIFY_OTHER_KEYS) {
                    state.other_keys = values.next().filter(|&level| level > 0);
                }
            }
            _ => {}
        }
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], _ignore: bool, byte: u8) {
        self.dispatched = true;
        if intermediates.is_empty() && byte == b'c' {
            *self.state = State {
                title: self.state.title.take(),
                ..State::default()
            };
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], _bell_terminated: bool) {
        self.dispatched = true;
        if let [b"0" | b"2", title @ ..] = params {
            self.state.title = Some(title.join(&b';'));
            self.state.title_changed = true;
        }
    }

    fn unhook(&mut self) {
        self.dispatched = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(output: &str) -> Modes {
        let mut modes = Modes::new();
        modes.observe(output.as_bytes());
        modes
    }

    fn text(bytes: Vec<u8>) -> String {
        String::from_utf8(bytes).unwrap()
    }

    const SESSION_START: &str =
        "\x1b[?2004h\x1b[?1004h\x1b[>1u\x1b[>4;2m\x1b[?25l\x1b[?1000h\x1b[?1006h";

    #[test]
    fn everything_the_session_switches_on_is_switched_off_again() {
        let off = text(read(SESSION_START).off());
        for expected in [
            "\x1b[?2004l",
            "\x1b[?1004l",
            "\x1b[<1u",
            "\x1b[>4m",
            "\x1b[?25h",
            "\x1b[?1000l",
            "\x1b[?1006l",
        ] {
            assert!(off.contains(expected), "{expected:?} missing from {off:?}");
        }
    }

    #[test]
    fn switching_back_on_restores_the_same_state() {
        let on = text(read(SESSION_START).on());
        for expected in [
            "\x1b[?2004h",
            "\x1b[?1004h",
            "\x1b[>1u",
            "\x1b[>4;2m",
            "\x1b[?25l",
            "\x1b[?1000h",
            "\x1b[?1006h",
        ] {
            assert!(on.contains(expected), "{expected:?} missing from {on:?}");
        }
    }

    #[test]
    fn a_mode_switched_off_again_is_left_alone() {
        let modes = read("\x1b[?1004h\x1b[?1004l\x1b[>1u\x1b[<u");
        assert_eq!(text(modes.off()), "\x1b[0m");
        assert_eq!(text(modes.on()), "");
    }

    #[test]
    fn synchronized_output_is_ended_but_never_restarted() {
        let modes = read("\x1b[?2026h");
        assert!(text(modes.off()).contains("\x1b[?2026l"));
        assert!(!text(modes.on()).contains("2026"));
    }

    #[test]
    fn a_full_reset_forgets_every_mode() {
        let modes = read("\x1b[?1004h\x1b[>1u\x1bc");
        assert_eq!(text(modes.off()), "\x1b[0m");
    }

    #[test]
    fn a_sequence_split_across_reads_is_not_a_boundary() {
        let mut modes = Modes::new();
        modes.observe(b"text \x1b[?10");
        assert!(!modes.between_sequences());
        modes.observe(b"04h more");
        assert!(modes.between_sequences());
        assert!(text(modes.off()).contains("\x1b[?1004l"));
    }

    #[test]
    fn a_title_ended_by_a_string_terminator_ends_on_its_last_byte() {
        let mut modes = Modes::new();
        modes.observe(b"\x1b]0;\xe2\x9c\xb3 tests\x1b");
        assert!(!modes.between_sequences());
        modes.observe(b"\\");
        assert!(modes.between_sequences());
    }

    #[test]
    fn the_last_title_is_kept_whichever_way_it_ends() {
        let mut modes = read("\x1b]0;\u{2733} Fix the tests\x07");
        assert_eq!(modes.title(), Some("\u{2733} Fix the tests".as_bytes()));
        assert!(modes.title_changed());
        assert!(!modes.title_changed());
        modes.observe(b"\x1b]2;one;two\x1b\\");
        assert_eq!(modes.title(), Some(&b"one;two"[..]));
        assert!(modes.title_changed());
    }

    #[test]
    fn a_replay_restores_the_modes_and_the_title_but_never_synchronized_output() {
        let modes = read("\x1b[?1049h\x1b[?1000h\x1b[?2026h\x1b[?25l\x1b]2;one;two\x1b\\");
        assert_eq!(
            text(modes.replay()),
            "\x1b[?25l\x1b[?1000h\x1b[?1049h\x1b]0;one;two\x07"
        );
    }

    #[test]
    fn a_replay_of_an_untouched_terminal_is_empty() {
        assert_eq!(text(read("plain text").replay()), "");
    }

    #[test]
    fn a_cancelled_sequence_is_a_boundary() {
        let mut modes = Modes::new();
        modes.observe(b"\x1b[?10\x18");
        assert!(modes.between_sequences());
    }
}
