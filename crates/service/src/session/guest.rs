use super::clipboard::{Clipboard, Pasted};
use super::mode_tracker::ModeTracker;
use super::outbox::Outbox;
use super::{lock, Hello, ToGuest, ToHost, STALL_LIMIT, TO_GUEST_LIMIT, VERSION};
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
    mode_tracker: Mutex<Option<ModeTracker>>,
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
            mode_tracker: Mutex::new(None),
        }
    }

    pub fn track_modes_of_each_start(
        &self,
    ) -> io::Result<impl Iterator<Item = io::Result<()>> + '_> {
        Ok(dtach::each_socket_change(&self.socket)?
            .map(|change| change.and_then(|()| self.track_modes())))
    }

    pub fn serve<C: Connection>(&self, mut host: C) -> io::Result<()> {
        host.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        host.set_write_timeout(Some(self.stall_limit))?;
        let hello: Hello = frame::read_frame(&mut host)?;
        host.set_read_timeout(None)?;

        if let Err(reason) = self.admit(&hello) {
            return frame::write_frame(&mut host, &ToHost::Refused(reason));
        }
        let (mut client, replay) = match self.join() {
            Ok(joined) => joined,
            Err(error) => {
                let reason = format!("the session could not be joined: {error}");
                return frame::write_frame(&mut host, &ToHost::Refused(reason));
            }
        };

        let output = client.output()?;
        let mut writing_end = host.try_clone()?;
        let outbox = Arc::new(Outbox::default());
        if !replay.is_empty() {
            let _an_outbox_nothing_took_from_yet_is_open = outbox.output(replay);
        }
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

        let mut sent = client.redraw(hello.size);
        let ended = loop {
            if sent.is_err() {
                break Ok(());
            }
            sent = match frame::read_frame_within::<_, ToGuest>(&mut host, TO_GUEST_LIMIT) {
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

    fn join(&self) -> io::Result<(dtach::Client, Vec<u8>)> {
        let _starting = lock(&self.starting);
        if let Ok(joined) = self.attach() {
            return Ok(joined);
        }
        let status = Command::new(&self.start).status()?;
        if !status.success() {
            return Err(io::Error::other(format!("starting it failed: {status}")));
        }
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            match self.attach() {
                Ok(joined) => return Ok(joined),
                Err(error) if Instant::now() >= deadline => return Err(error),
                Err(_) => thread::sleep(Duration::from_millis(50)),
            }
        }
    }

    fn attach(&self) -> io::Result<(dtach::Client, Vec<u8>)> {
        let mut slot = lock(&self.mode_tracker);
        if let Some(tracker) = slot.as_ref().filter(|tracker| tracker.is_tracking()) {
            let client = dtach::Client::connect(&self.socket)?;
            return Ok((client, tracker.replay()));
        }
        let (tracked, client) = dtach::Client::connect_pair(&self.socket)?;
        let tracker = slot.insert(ModeTracker::start(tracked)?);
        Ok((client, tracker.replay()))
    }

    fn track_modes(&self) -> io::Result<()> {
        let mut slot = lock(&self.mode_tracker);
        if !slot.as_ref().is_some_and(ModeTracker::is_tracking) {
            *slot = Some(ModeTracker::start(dtach::Client::connect(&self.socket)?)?);
        }
        Ok(())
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
