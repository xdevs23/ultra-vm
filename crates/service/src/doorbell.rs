use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;

pub struct Doorbell {
    button: UnixStream,
    bell: UnixStream,
}

impl Doorbell {
    pub fn new() -> io::Result<Self> {
        let (button, bell) = UnixStream::pair()?;
        button.set_nonblocking(true)?;
        bell.set_nonblocking(true)?;
        Ok(Doorbell { button, bell })
    }

    pub fn ring(&self) -> io::Result<()> {
        match (&self.button).write(&[1]) {
            Ok(_) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(()),
            Err(error) => Err(error),
        }
    }

    pub fn answer(&self) -> io::Result<()> {
        let mut rings = [0; 64];
        loop {
            match (&self.bell).read(&mut rings) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) => return Err(error),
            }
        }
    }
}

impl AsFd for Doorbell {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.bell.as_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::poll::{poll, PollFd, PollFlags, PollTimeout};

    fn rung(doorbell: &Doorbell) -> bool {
        let mut fds = [PollFd::new(doorbell.as_fd(), PollFlags::POLLIN)];
        poll(&mut fds, PollTimeout::ZERO).unwrap() == 1
    }

    #[test]
    fn a_ring_wakes_a_poll_until_it_is_answered() {
        let doorbell = Doorbell::new().unwrap();
        assert!(!rung(&doorbell));
        doorbell.ring().unwrap();
        doorbell.ring().unwrap();
        assert!(rung(&doorbell));
        doorbell.answer().unwrap();
        assert!(!rung(&doorbell));
    }

    #[test]
    fn rings_beyond_what_the_socket_holds_still_leave_it_rung() {
        let doorbell = Doorbell::new().unwrap();
        for _ in 0..100_000 {
            doorbell.ring().unwrap();
        }
        assert!(rung(&doorbell));
        doorbell.answer().unwrap();
        assert!(!rung(&doorbell));
    }
}
