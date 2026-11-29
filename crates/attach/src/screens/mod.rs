pub mod approval;
pub mod auxiliary;
pub mod session;

use crate::keys::Typed;
use crate::terminal::Terminal;
use isolated_vm_service::session::Size;
use nix::sys::signal::Signal;
use std::io;
use std::os::fd::BorrowedFd;
use vm_channel::frame::ReadError;

pub enum Exit {
    Detached(Detach),
    Ended,
    Refused(String),
}

impl Exit {
    pub fn after_failed_read(error: ReadError) -> io::Result<Self> {
        match error {
            ReadError::Closed | ReadError::Io(_) => Ok(Self::Ended),
            not_a_frame => Err(not_a_frame.into()),
        }
    }
}

pub enum Detach {
    Key,
    Signal(Signal),
    InputClosed,
}

pub enum Event {
    TakeOver,
    Release,
    Exit(Exit),
    Notice(Notice),
}

#[derive(Clone, Copy)]
pub enum Notice {
    Waiting(usize),
}

pub trait Screen {
    fn start(&mut self, _terminal: &mut Terminal) -> io::Result<Vec<Event>> {
        Ok(Vec::new())
    }

    fn sources(&self) -> Vec<BorrowedFd<'_>>;

    fn ready(
        &mut self,
        source: usize,
        shown: bool,
        terminal: &mut Terminal,
    ) -> io::Result<Vec<Event>>;

    fn typed(&mut self, typed: Typed, terminal: &mut Terminal) -> io::Result<Vec<Event>>;

    fn can_hide(&self) -> bool {
        true
    }

    fn show(&mut self, terminal: &mut Terminal) -> io::Result<()>;

    fn hide(&mut self, terminal: &mut Terminal) -> io::Result<()>;

    fn resize(&mut self, size: Size, shown: bool, terminal: &mut Terminal) -> io::Result<()>;

    fn notice(
        &mut self,
        _notice: Notice,
        _shown: bool,
        _terminal: &mut Terminal,
    ) -> io::Result<()> {
        Ok(())
    }

    fn finish(&mut self, shown: bool, terminal: &mut Terminal) -> io::Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use vm_channel::frame;

    fn failed_read(bytes: &[u8]) -> ReadError {
        frame::read_frame::<_, (u32, u32)>(&mut &bytes[..]).unwrap_err()
    }

    #[test]
    fn a_connection_that_is_gone_ends_the_session() {
        let reset = ReadError::Io(io::ErrorKind::ConnectionReset.into());
        for gone in [failed_read(&[]), reset] {
            assert!(matches!(Exit::after_failed_read(gone), Ok(Exit::Ended)));
        }
    }

    #[test]
    fn bytes_that_are_no_frame_are_an_error_and_not_the_end_of_the_session() {
        let mut text = Vec::new();
        frame::write_frame(&mut text, &"text").unwrap();
        let refused = Exit::after_failed_read(failed_read(&text));
        assert!(matches!(refused, Err(error) if error.kind() == io::ErrorKind::InvalidData));
    }
}
