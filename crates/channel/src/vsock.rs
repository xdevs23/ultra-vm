use nix::sys::socket::{
    accept4, bind, connect, getpeername, listen, setsockopt, shutdown, socket, sockopt,
    AddressFamily, Backlog, Shutdown, SockFlag, SockType, VsockAddr,
};
use nix::sys::time::TimeVal;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::time::Duration;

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
