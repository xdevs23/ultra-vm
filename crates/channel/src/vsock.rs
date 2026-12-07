use nix::errno::Errno;
use nix::fcntl::{fcntl, FcntlArg, OFlag};
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use nix::sys::socket::{
    accept4, bind, connect, getpeername, getsockopt, listen, setsockopt, shutdown, socket, sockopt,
    AddressFamily, Backlog, Shutdown, SockFlag, SockType, VsockAddr,
};
use nix::sys::time::TimeVal;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

pub const CID_HOST: u32 = 2;
pub const CID_ANY: u32 = u32::MAX;

pub struct Stream {
    fd: OwnedFd,
}

impl Stream {
    pub fn connect(cid: u32, port: u32) -> io::Result<Self> {
        let fd = socket(
            AddressFamily::Vsock,
            SockType::Stream,
            SockFlag::SOCK_CLOEXEC,
            None,
        )?;
        connect(fd.as_raw_fd(), &VsockAddr::new(cid, port))?;
        Ok(Self { fd })
    }

    pub fn connect_within(cid: u32, port: u32, within: Duration) -> io::Result<Self> {
        let by = Instant::now() + within;
        let fd = socket(
            AddressFamily::Vsock,
            SockType::Stream,
            SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
            None,
        )?;
        match connect(fd.as_raw_fd(), &VsockAddr::new(cid, port)) {
            Ok(()) => {}
            Err(Errno::EINPROGRESS) => wait_to_connect(&fd, by)?,
            Err(errno) => return Err(errno.into()),
        }
        let flags = OFlag::from_bits_truncate(fcntl(&fd, FcntlArg::F_GETFL)?);
        fcntl(&fd, FcntlArg::F_SETFL(flags - OFlag::O_NONBLOCK))?;
        Ok(Self { fd })
    }

    pub fn set_timeout(&self, timeout: Duration) -> io::Result<()> {
        self.set_receive_timeout(timeout)?;
        self.set_send_timeout(timeout)
    }

    pub fn set_receive_timeout(&self, timeout: Duration) -> io::Result<()> {
        Ok(setsockopt(
            &self.fd,
            sockopt::ReceiveTimeout,
            &time_limit(timeout),
        )?)
    }

    pub fn set_send_timeout(&self, timeout: Duration) -> io::Result<()> {
        Ok(setsockopt(
            &self.fd,
            sockopt::SendTimeout,
            &time_limit(timeout),
        )?)
    }

    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            fd: self.fd.try_clone()?,
        })
    }

    pub fn hang_up(&self) -> io::Result<()> {
        Ok(shutdown(self.fd.as_raw_fd(), Shutdown::Both)?)
    }
}

fn wait_to_connect(fd: &OwnedFd, by: Instant) -> io::Result<()> {
    loop {
        let left = by.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the connection was not taken in time",
            ));
        }
        let rounded_up = left.saturating_add(Duration::from_nanos(999_999));
        let timeout = PollTimeout::try_from(rounded_up).unwrap_or(PollTimeout::MAX);
        let mut ready = [PollFd::new(fd.as_fd(), PollFlags::POLLOUT)];
        match poll(&mut ready, timeout) {
            Ok(0) | Err(Errno::EINTR) => {}
            Ok(_) => break,
            Err(errno) => return Err(errno.into()),
        }
    }
    match getsockopt(fd, sockopt::SocketError)? {
        0 => Ok(()),
        code => Err(io::Error::from_raw_os_error(code)),
    }
}

fn time_limit(timeout: Duration) -> TimeVal {
    TimeVal::new(timeout.as_secs() as _, timeout.subsec_micros() as _)
}

impl AsFd for Stream {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        Ok(nix::unistd::read(self.fd.as_fd(), buf)?)
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        Ok(nix::unistd::write(self.fd.as_fd(), buf)?)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct Listener {
    fd: OwnedFd,
}

impl Listener {
    pub fn bind(port: u32) -> io::Result<Self> {
        let fd = socket(
            AddressFamily::Vsock,
            SockType::Stream,
            SockFlag::SOCK_CLOEXEC,
            None,
        )?;
        bind(fd.as_raw_fd(), &VsockAddr::new(CID_ANY, port))?;
        listen(&fd, Backlog::new(16)?)?;
        Ok(Self { fd })
    }

    pub fn accept(&self) -> io::Result<(Stream, u32)> {
        let raw = accept4(self.fd.as_raw_fd(), SockFlag::SOCK_CLOEXEC)?;
        // SAFETY: `accept4` returns a fresh descriptor this call now owns.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let peer: VsockAddr = getpeername(fd.as_raw_fd())?;
        Ok((Stream { fd }, peer.cid()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::fcntl::{fcntl, FcntlArg, FdFlag};

    #[test]
    fn a_listener_is_closed_by_an_exec() {
        let port = 60000 + (std::process::id() % 4000);
        let Ok(listener) = Listener::bind(port) else {
            eprintln!("vsock is unavailable here, so the flag was not checked");
            return;
        };
        let flags =
            FdFlag::from_bits_truncate(fcntl(listener.fd.as_fd(), FcntlArg::F_GETFD).unwrap());
        assert!(flags.contains(FdFlag::FD_CLOEXEC));
    }
}
