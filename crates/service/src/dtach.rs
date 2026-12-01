use crate::session::Size;
use nix::errno::Errno;
use nix::libc;
use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify};
use std::io::{self, ErrorKind, Read, Write};
use std::iter;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::thread;
use std::time::Duration;

const PUSH: u8 = 0;
const ATTACH: u8 = 1;
const WINCH: u8 = 3;
const REDRAW: u8 = 4;

const REDRAW_WINCH: u8 = 3;

// Linux delivers SIGWINCH as a standard signal, so two resizes that land before the guest
// handles the first collapse into one, and the guest reads back the size it already had.
// Holding the narrower size briefly gives the guest's event loop time to observe it.
const NARROWER_SIZE_HELD: Duration = Duration::from_millis(50);

const PAYLOAD: usize = 8;
const _: () = assert!(std::mem::size_of::<libc::winsize>() == PAYLOAD);

fn packet(kind: u8, len: u8, payload: [u8; PAYLOAD]) -> [u8; 2 + PAYLOAD] {
    let mut packet = [0; 2 + PAYLOAD];
    packet[0] = kind;
    packet[1] = len;
    packet[2..].copy_from_slice(&payload);
    packet
}

fn winsize(size: Size) -> [u8; PAYLOAD] {
    let mut payload = [0; PAYLOAD];
    payload[0..2].copy_from_slice(&size.rows.to_ne_bytes());
    payload[2..4].copy_from_slice(&size.cols.to_ne_bytes());
    payload
}

pub struct Client {
    socket: UnixStream,
}

impl Client {
    pub fn connect(path: &Path) -> io::Result<Self> {
        let client = Self::ask_to_attach(path)?;
        wait_until_handled(path)?;
        Ok(client)
    }

    pub fn connect_pair(path: &Path) -> io::Result<(Self, Self)> {
        let first = Self::ask_to_attach(path)?;
        let second = Self::ask_to_attach(path)?;
        wait_until_handled(path)?;
        Ok((first, second))
    }

    fn ask_to_attach(path: &Path) -> io::Result<Self> {
        let mut client = Self {
            socket: UnixStream::connect(path)?,
        };
        client.send(packet(ATTACH, 0, [0; PAYLOAD]))?;
        Ok(client)
    }

    pub fn output(&self) -> io::Result<UnixStream> {
        self.socket.try_clone()
    }

    pub fn into_output(self) -> UnixStream {
        self.socket
    }

    pub fn push(&mut self, input: &[u8]) -> io::Result<()> {
        for chunk in input.chunks(PAYLOAD) {
            let mut payload = [0; PAYLOAD];
            payload[..chunk.len()].copy_from_slice(chunk);
            self.send(packet(PUSH, chunk.len() as u8, payload))?;
        }
        Ok(())
    }

    pub fn resize(&mut self, size: Size) -> io::Result<()> {
        self.send(packet(WINCH, 0, winsize(size)))
    }

    pub fn redraw(&mut self, size: Size) -> io::Result<()> {
        let narrower = Size {
            rows: size.rows,
            cols: if size.cols > 1 {
                size.cols - 1
            } else {
                size.cols + 1
            },
        };
        self.resize(narrower)?;
        thread::sleep(NARROWER_SIZE_HELD);
        self.send(packet(REDRAW, REDRAW_WINCH, winsize(size)))
    }

    pub fn leave(&self) {
        let _ = self.socket.shutdown(Shutdown::Both);
    }

    fn send(&mut self, packet: [u8; 2 + PAYLOAD]) -> io::Result<()> {
        self.socket.write_all(&packet)
    }
}

// dtach acknowledges no packet. Its master accepts one connection per turn of its loop, reads a
// connection's packets only from the turn after accepting it, and closes a connection at its end
// of file, so a connection opened after a packet was sent closes only once that packet was
// handled. Checked on 2026-12-01 against
// https://github.com/crigler/dtach/blob/b027c27b2439081064d07a86883c8e0b20a183c9/master.c#L370-L390
// and #L502-L566 of the same file.
fn wait_until_handled(path: &Path) -> io::Result<()> {
    let mut probe = UnixStream::connect(path)?;
    probe.shutdown(Shutdown::Write)?;
    probe.read_to_end(&mut Vec::new())?;
    Ok(())
}

// dtach changes the mode of its socket once it listens on it. Checked on 2026-12-01 against
// https://github.com/crigler/dtach/blob/b027c27b2439081064d07a86883c8e0b20a183c9/master.c#L203-L226
pub fn each_socket_change(path: &Path) -> io::Result<impl Iterator<Item = io::Result<()>>> {
    let (Some(directory), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("{} names no file in a directory", path.display()),
        ));
    };
    let inotify = Inotify::init(InitFlags::IN_CLOEXEC)?;
    let _watch_ends_with_the_inotify_instance =
        inotify.add_watch(directory, AddWatchFlags::IN_ATTRIB)?;
    let name = name.to_owned();
    let mut failed = false;
    let changed = iter::from_fn(move || loop {
        if failed {
            return None;
        }
        let events = match inotify.read_events() {
            Ok(events) => events,
            Err(Errno::EINTR) => continue,
            Err(errno) => {
                failed = true;
                return Some(Err(errno.into()));
            }
        };
        if events
            .iter()
            .any(|event| event.mask.contains(AddWatchFlags::IN_IGNORED))
        {
            return None;
        }
        if events
            .iter()
            .any(|event| event.name.as_ref() == Some(&name))
        {
            return Some(Ok(()));
        }
    });
    Ok(path.exists().then_some(Ok(())).into_iter().chain(changed))
}
