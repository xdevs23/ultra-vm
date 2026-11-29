use crate::keys::{Key, Typed};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    Char(char),
    Tab,
    BackTab,
    Up,
    Down,
    Enter,
    Backspace,
    Escape,
    Repaint,
    Other,
}

impl From<&Typed> for Input {
    fn from(typed: &Typed) -> Self {
        match typed.bytes.as_slice() {
            b"\t" => Self::Tab,
            b"\x1b[Z" => Self::BackTab,
            b"\x1b[A" | b"\x1bOA" => Self::Up,
            b"\x1b[B" | b"\x1bOB" => Self::Down,
            b"\r" | b"\n" => Self::Enter,
            b"\x7f" | b"\x08" => Self::Backspace,
            b"\x1b" => Self::Escape,
            b"\x0c" => Self::Repaint,
            _ => match typed.key {
                Key::Char(c) => Self::Char(c),
                _ => Self::Other,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(bytes: &[u8], key: Key) -> Input {
        Input::from(&Typed {
            key,
            bytes: bytes.to_vec(),
        })
    }

    #[test]
    fn keys_are_read_from_their_bytes() {
        assert_eq!(input(b"\t", Key::Other), Input::Tab);
        assert_eq!(input(b"\x1b[Z", Key::Other), Input::BackTab);
        assert_eq!(input(b"\x1bOB", Key::Other), Input::Down);
        assert_eq!(input(b"\x7f", Key::Other), Input::Backspace);
        assert_eq!(input(b"a", Key::Char('a')), Input::Char('a'));
    }
}
