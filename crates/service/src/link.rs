use crate::proto::{Command, Reply, GUEST_PORT};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};
use vm_channel::{frame, vsock};

pub const GUEST_ANSWERS_WITHIN: Duration = Duration::from_secs(2);

const SHORTEST_SOCKET_TIMEOUT: Duration = Duration::from_micros(1);

pub trait Bounded: Read + Write {
    fn set_read_limit(&self, limit: Duration) -> io::Result<()>;

    fn set_write_limit(&self, limit: Duration) -> io::Result<()>;
}

impl Bounded for vsock::Stream {
    fn set_read_limit(&self, limit: Duration) -> io::Result<()> {
        self.set_receive_timeout(limit)
    }

    fn set_write_limit(&self, limit: Duration) -> io::Result<()> {
        self.set_send_timeout(limit)
    }
}

impl Bounded for UnixStream {
    fn set_read_limit(&self, limit: Duration) -> io::Result<()> {
        self.set_read_timeout(Some(limit))
    }

    fn set_write_limit(&self, limit: Duration) -> io::Result<()> {
        self.set_write_timeout(Some(limit))
    }
}

pub trait Dial {
    type Stream: Bounded;

    fn timeout(&self) -> Duration;

    fn dial(&self, within: Duration) -> io::Result<Self::Stream>;
}

pub struct Vsock {
    pub cid: u32,
    pub timeout: Duration,
}

impl Dial for Vsock {
    type Stream = vsock::Stream;

    fn timeout(&self) -> Duration {
        self.timeout
    }

    fn dial(&self, within: Duration) -> io::Result<Self::Stream> {
        vsock::Stream::connect_within(self.cid, GUEST_PORT, within)
    }
}

fn left_until(by: Instant) -> io::Result<Duration> {
    let left = by.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the guest did not answer in time",
        ));
    }
    Ok(left.max(SHORTEST_SOCKET_TIMEOUT))
}

struct Deadlined<'a, S> {
    stream: &'a mut S,
    by: Instant,
}

impl<S: Bounded> Read for Deadlined<'_, S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_limit(left_until(self.by)?)?;
        self.stream.read(buf)
    }
}

impl<S: Bounded> Write for Deadlined<'_, S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.set_write_limit(left_until(self.by)?)?;
        self.stream.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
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
        let by = Instant::now() + self.dial.timeout();
        let mut stream = match self.stream.take() {
            Some(stream) => stream,
            None => self.dial.dial(left_until(by)?)?,
        };
        let mut deadlined = Deadlined {
            stream: &mut stream,
            by,
        };
        let reply = frame::write_frame(&mut deadlined, command)
            .and_then(|()| Ok(frame::read_frame(&mut deadlined)?));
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

        fn timeout(&self) -> Duration {
            self.timeout
        }

        fn dial(&self, _within: Duration) -> io::Result<UnixStream> {
            let (host, guest) = UnixStream::pair()?;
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

    #[test]
    fn a_reply_trickling_in_past_the_deadline_fails_the_command_though_every_read_is_quick() {
        let timeout = Duration::from_millis(200);
        let (mut link, dialled) = link(timeout);
        let guest = thread::spawn(move || {
            let mut guest = dialled.recv().unwrap();
            let _command: Command = frame::read_frame(&mut guest).unwrap();
            let mut reply = Vec::new();
            frame::write_frame(&mut reply, &Reply::Failed("a slow guest".into())).unwrap();
            for byte in reply {
                thread::sleep(timeout / 2);
                if guest.write_all(&[byte]).is_err() {
                    return;
                }
            }
        });
        let failed = link.send(&Command::ReclaimMemory).unwrap_err();
        assert!(matches!(
            failed.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ));
        drop(link);
        guest.join().unwrap();
    }
}
