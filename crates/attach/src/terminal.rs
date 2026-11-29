use hostdo::tty::{self, RawMode};
use isolated_vm_service::session::Size;
use std::io::{self, Write};
use std::os::fd::AsFd;

pub struct Terminal {
    _raw: RawMode,
}

impl Terminal {
    pub fn open() -> io::Result<Self> {
        let stdin = io::stdin();
        if !tty::is_terminal(stdin.as_fd()) {
            return Err(io::Error::other("attaching needs a terminal"));
        }
        Ok(Self {
            _raw: RawMode::enable(stdin.as_fd())?,
        })
    }

    pub fn size(&self) -> Size {
        let (rows, cols) = tty::window_size(io::stdin().as_fd()).unwrap_or((24, 80));
        Size { rows, cols }
    }

    pub fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        let mut out = io::stdout().lock();
        out.write_all(bytes)?;
        out.flush()
    }
}

#[cfg(test)]
impl Terminal {
    pub(crate) fn test_pair() -> (Self, std::os::fd::OwnedFd) {
        let pty = tty::open_pty(24, 80).unwrap();
        let terminal = Self {
            _raw: RawMode::enable(&pty.slave).unwrap(),
        };
        (terminal, pty.master)
    }
}
