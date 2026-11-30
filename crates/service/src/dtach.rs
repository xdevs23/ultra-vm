use crate::session::Size;
use nix::libc;
use std::io::{self, Write};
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
    pub fn attach(path: &Path, size: Size) -> io::Result<Self> {
        let mut client = Self {
            socket: UnixStream::connect(path)?,
        };
        client.send(packet(ATTACH, 0, [0; PAYLOAD]))?;
        client.redraw(size)?;
        Ok(client)
    }

    pub fn output(&self) -> io::Result<UnixStream> {
        self.socket.try_clone()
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
        let _ = self.socket.shutdown(std::net::Shutdown::Both);
    }

    fn send(&mut self, packet: [u8; 2 + PAYLOAD]) -> io::Result<()> {
        self.socket.write_all(&packet)
    }
}
