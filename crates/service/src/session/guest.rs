use super::clipboard::{Clipboard, Pasted};
use super::outbox::Outbox;
use super::{Hello, Size, ToGuest, ToHost, STALL_LIMIT, TO_GUEST_LIMIT, VERSION};
use crate::dtach;
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use vm_channel::frame::{self, ReadError};
use vm_channel::vsock;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

const START_TIMEOUT: Duration = Duration::from_secs(10);

pub trait Connection: Read + Write + Send + Sized + 'static {
    fn try_clone(&self) -> io::Result<Self>;
    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()>;
    fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()>;
    fn hang_up(&self);
}

impl Connection for vsock::Stream {
    fn try_clone(&self) -> io::Result<Self> {
        vsock::Stream::try_clone(self)
    }

    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.set_receive_timeout(timeout.unwrap_or(Duration::ZERO))
    }

    fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.set_send_timeout(timeout.unwrap_or(Duration::ZERO))
    }

    fn hang_up(&self) {
        let _ = vsock::Stream::hang_up(self);
    }
}

impl Connection for UnixStream {
    fn try_clone(&self) -> io::Result<Self> {
        UnixStream::try_clone(self)
    }

    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        UnixStream::set_read_timeout(self, timeout)
    }

    fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        UnixStream::set_write_timeout(self, timeout)
    }

    fn hang_up(&self) {
        let _ = self.shutdown(std::net::Shutdown::Both);
    }
}

pub struct Session {
    pub socket: PathBuf,
    pub start: PathBuf,
    pub token: PathBuf,
    pub clipboard: Clipboard,
    pub stall_limit: Duration,
    starting: Mutex<()>,
}

impl Session {
    pub fn new(socket: PathBuf, start: PathBuf, token: PathBuf) -> Self {
        Self {
            socket,
            start,
            token,
            clipboard: Clipboard::default(),
            stall_limit: STALL_LIMIT,
            starting: Mutex::new(()),
        }
    }

    pub fn serve<C: Connection>(&self, mut host: C) -> io::Result<()> {
        host.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        host.set_write_timeout(Some(self.stall_limit))?;
        let hello: Hello = frame::read_frame(&mut host)?;
        host.set_read_timeout(None)?;

        if let Err(reason) = self.admit(&hello) {
            return frame::write_frame(&mut host, &ToHost::Refused(reason));
        }
        let mut client = match self.join(hello.size) {
            Ok(client) => client,
            Err(error) => {
                let reason = format!("the session could not be joined: {error}");
                return frame::write_frame(&mut host, &ToHost::Refused(reason));
            }
        };

        let output = client.output()?;
        let mut writing_end = host.try_clone()?;
        let outbox = Arc::new(Outbox::default());
        let route = self.clipboard.attach(Arc::clone(&outbox));
        let writer = {
            let outbox = Arc::clone(&outbox);
            thread::spawn(move || {
                outbox.write_to(&mut writing_end);
                writing_end.hang_up();
            })
        };
        let pump = {
            let outbox = Arc::clone(&outbox);
            thread::spawn(move || {
                send_output(output, &outbox);
                outbox.close();
            })
        };

        let ended = loop {
            let sent = match frame::read_frame_within::<_, ToGuest>(&mut host, TO_GUEST_LIMIT) {
                Ok(ToGuest::Input(input)) => {
                    self.clipboard.typed(&route);
                    client.push(&input)
                }
                Ok(ToGuest::Resize(size)) => client.resize(size),
                Ok(ToGuest::Redraw(size)) => client.redraw(size),
                Ok(ToGuest::Clipboard { id, exit, stdout }) => {
                    let stdout = stdout.into_vec();
                    route.answer(id, Pasted { exit, stdout });
                    Ok(())
                }
                Err(ReadError::Closed) => break Ok(()),
                Err(error) => break Err(error.into()),
            };
            if sent.is_err() {
                break Ok(());
            }
        };
        self.clipboard.detach(&route);
        client.leave();
        outbox.close();
        host.hang_up();
        let _ = pump.join();
        let _ = writer.join();
        ended
    }

    fn admit(&self, hello: &Hello) -> Result<(), String> {
        if hello.version != VERSION {
            return Err("the guest speaks a different version of the session protocol".into());
        }
        let expected = fs::read(&self.token)
            .map_err(|error| format!("the guest has no session token: {error}"))?;
        if !same(expected.trim_ascii(), &hello.token) {
            return Err("the session token does not match this VM's".into());
        }
        Ok(())
    }

    fn join(&self, size: Size) -> io::Result<dtach::Client> {
        let _starting = self
            .starting
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Ok(client) = dtach::Client::attach(&self.socket, size) {
            return Ok(client);
        }
        let status = Command::new(&self.start).status()?;
        if !status.success() {
            return Err(io::Error::other(format!("starting it failed: {status}")));
        }
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            match dtach::Client::attach(&self.socket, size) {
                Ok(client) => return Ok(client),
                Err(error) if Instant::now() >= deadline => return Err(error),
                Err(_) => thread::sleep(Duration::from_millis(50)),
            }
        }
    }
}

fn same(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .fold(0u8, |difference, (l, r)| difference | (l ^ r))
            == 0
}

fn send_output(mut output: UnixStream, host: &Outbox) {
    let mut buffer = [0u8; 16 * 1024];
    loop {
        let read = match output.read(&mut buffer) {
            Ok(0) => return,
            Ok(read) => read,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return,
        };
        if !host.output(buffer[..read].to_vec()) {
            return;
        }
    }
}
