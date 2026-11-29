use crate::proto::{Command, Reply, GUEST_PORT};
use std::io::{self, Read, Write};
use std::time::Duration;
use vm_channel::{frame, vsock};

pub trait Dial {
    type Stream: Read + Write;

    fn dial(&self) -> io::Result<Self::Stream>;
}

pub struct Vsock {
    pub cid: u32,
    pub timeout: Duration,
}

impl Dial for Vsock {
    type Stream = vsock::Stream;

    fn dial(&self) -> io::Result<Self::Stream> {
        let stream = vsock::Stream::connect(self.cid, GUEST_PORT)?;
        stream.set_timeout(self.timeout)?;
        Ok(stream)
    }
}

pub struct Link<D: Dial> {
    dial: D,
    stream: Option<D::Stream>,
}

impl<D: Dial> Link<D> {
    pub fn new(dial: D) -> Self {
        Self { dial, stream: None }
    }

    pub fn send(&mut self, command: &Command) -> io::Result<Reply> {
        let mut stream = match self.stream.take() {
            Some(stream) => stream,
            None => self.dial.dial()?,
        };
        let reply = frame::write_frame(&mut stream, command)
            .and_then(|()| Ok(frame::read_frame(&mut stream)?));
        if reply.is_ok() {
            self.stream = Some(stream);
        }
        reply
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::thread;

    struct Pairs {
        guests: Sender<UnixStream>,
        timeout: Duration,
    }

    impl Dial for Pairs {
        type Stream = UnixStream;

        fn dial(&self) -> io::Result<UnixStream> {
            let (host, guest) = UnixStream::pair()?;
            host.set_read_timeout(Some(self.timeout))?;
            self.guests.send(guest).map_err(io::Error::other)?;
            Ok(host)
        }
    }

    fn link(timeout: Duration) -> (Link<Pairs>, Receiver<UnixStream>) {
        let (guests, dialled) = mpsc::channel();
        (Link::new(Pairs { guests, timeout }), dialled)
    }

    fn answer(guest: &mut UnixStream, reply: Reply) {
        let _command: Command = frame::read_frame(guest).unwrap();
        frame::write_frame(guest, &reply).unwrap();
    }

    #[test]
    fn commands_share_one_connection_while_the_guest_answers() {
        let (mut link, dialled) = link(Duration::from_secs(60));
        let guest = thread::spawn(move || {
            let mut guest = dialled.recv().unwrap();
            answer(&mut guest, Reply::Done);
            answer(&mut guest, Reply::Release(4));
            dialled.try_recv().is_err()
        });
        assert!(matches!(
            link.send(&Command::ReclaimMemory),
            Ok(Reply::Done)
        ));
        assert!(matches!(
            link.send(&Command::ReclaimMemory),
            Ok(Reply::Release(4))
        ));
        assert!(guest.join().unwrap(), "a second connection was dialled");
    }

    #[test]
    fn a_guest_that_stops_answering_fails_the_command_and_the_next_one_dials_again() {
        let (mut link, dialled) = link(Duration::from_millis(100));
        assert!(link.send(&Command::ReclaimMemory).is_err());
        let _silent = dialled.recv().unwrap();

        let guest = thread::spawn(move || answer(&mut dialled.recv().unwrap(), Reply::Done));
        assert!(matches!(
            link.send(&Command::ReclaimMemory),
            Ok(Reply::Done)
        ));
        guest.join().unwrap();
    }
}
