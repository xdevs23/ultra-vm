use nix::fcntl::{fcntl, FcntlArg, FdFlag};
use nix::libc;
use nix::pty::{OpenptyResult, Winsize};
use nix::sys::termios::{self, SetArg, Termios};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};

nix::ioctl_read_bad!(get_winsize, libc::TIOCGWINSZ, Winsize);
nix::ioctl_write_ptr_bad!(set_winsize, libc::TIOCSWINSZ, Winsize);
nix::ioctl_none_bad!(set_controlling_terminal, libc::TIOCSCTTY);

pub fn is_terminal<F: AsFd>(fd: F) -> bool {
    termios::tcgetattr(fd).is_ok()
}

pub fn window_size<F: AsFd>(fd: F) -> io::Result<(u16, u16)> {
    let mut size = Winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: the descriptor is borrowed for the call and the buffer is ours.
    unsafe { get_winsize(fd.as_fd().as_raw_fd(), &mut size) }?;
    Ok((size.ws_row, size.ws_col))
}

pub fn set_window_size<F: AsFd>(fd: F, rows: u16, cols: u16) -> io::Result<()> {
    let size = Winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: the descriptor is borrowed for the call and the buffer is ours.
    unsafe { set_winsize(fd.as_fd().as_raw_fd(), &size) }?;
    Ok(())
}

pub fn open_pty(rows: u16, cols: u16) -> io::Result<OpenptyResult> {
    let size = Winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let pty = nix::pty::openpty(&size, None)?;
    close_on_exec(pty.master.as_fd())?;
    close_on_exec(pty.slave.as_fd())?;
    Ok(pty)
}

fn close_on_exec(fd: BorrowedFd<'_>) -> io::Result<()> {
    fcntl(fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
    Ok(())
}

pub fn claim_controlling_terminal(fd: BorrowedFd<'_>) -> io::Result<()> {
    // SAFETY: TIOCSCTTY takes no pointer argument, so the ioctl reads and
    // writes no memory of this process, and the borrow keeps `fd` open for the
    // call. nix exposes every ioctl as unsafe and offers no safe wrapper.
    unsafe { set_controlling_terminal(fd.as_raw_fd()) }?;
    Ok(())
}

pub struct RawMode {
    fd: std::os::fd::OwnedFd,
    original: Termios,
}

impl RawMode {
    pub fn enable<F: AsFd>(fd: F) -> io::Result<Self> {
        let owned = fd.as_fd().try_clone_to_owned()?;
        let original = termios::tcgetattr(&owned)?;
        let mut raw = original.clone();
        termios::cfmakeraw(&mut raw);
        termios::tcsetattr(&owned, SetArg::TCSANOW, &raw)?;
        Ok(Self {
            fd: owned,
            original,
        })
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = termios::tcsetattr(&self.fd, SetArg::TCSANOW, &self.original);
    }
}
