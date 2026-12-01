use crate::clipboard::Clipboard;
use crate::registry::Vm;
use isolated_vm_service::session::modes::Modes;
use isolated_vm_service::session::{Hello, Size, ToGuest, ToHost, PORT, STALL_LIMIT, VERSION};
use serde_bytes::ByteBuf;
use std::fmt;
use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::sync::{Arc, Mutex};
use std::thread;
use vm_channel::frame::{self, ReadError};
use vm_channel::vsock;

#[derive(Debug)]
pub struct Stalled;

impl fmt::Display for Stalled {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "the VM took no input for {} s",
            STALL_LIMIT.as_secs()
        )
    }
}

impl std::error::Error for Stalled {}

pub struct Session {
    reader: vsock::Stream,
    writer: Arc<Mutex<vsock::Stream>>,
    clipboard: Arc<Clipboard>,
    pub modes: Modes,
}

impl Session {
    pub fn connect(vm: &Vm, size: Size) -> io::Result<Self> {
        let token = vm
            .session_token()
            .map_err(|error| io::Error::other(format!("cannot read the session token: {error}")))?;
        let mut stream = vsock::Stream::connect(vm.vsock_cid, PORT)
            .map_err(|error| io::Error::other(format!("the VM is not answering: {error}")))?;
        stream.set_send_timeout(STALL_LIMIT)?;
        let hello = Hello {
            version: VERSION,
            token: ByteBuf::from(token),
            size,
        };
        frame::write_frame(&mut stream, &hello)?;
        Ok(Self {
            writer: Arc::new(Mutex::new(stream.try_clone()?)),
            reader: stream,
            clipboard: Arc::new(Clipboard::new()),
            modes: Modes::new(),
        })
    }

    pub fn input(&mut self, bytes: Vec<u8>) -> io::Result<()> {
        send(&self.writer, &ToGuest::Input(ByteBuf::from(bytes)))
    }

    pub fn resize(&mut self, size: Size) -> io::Result<()> {
        send(&self.writer, &ToGuest::Resize(size))
    }

    pub fn redraw(&mut self, size: Size) -> io::Result<()> {
        send(&self.writer, &ToGuest::Redraw(size))
    }

    pub fn receive(&mut self) -> Result<ToHost, ReadError> {
        frame::read_frame(&mut self.reader)
    }

    pub fn answer_clipboard(&self, id: u64, argv: Vec<String>) {
        let writer = Arc::clone(&self.writer);
        let clipboard = Arc::clone(&self.clipboard);
        thread::spawn(move || {
            let (exit, stdout) = clipboard.read(&argv);
            let stdout = ByteBuf::from(stdout);
            let _ = send(&writer, &ToGuest::Clipboard { id, exit, stdout });
        });
    }
}

fn send(writer: &Mutex<vsock::Stream>, message: &ToGuest) -> io::Result<()> {
    let mut writer = writer
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    frame::write_frame(&mut *writer, message).map_err(|error| match error.kind() {
        io::ErrorKind::WouldBlock => io::Error::new(io::ErrorKind::TimedOut, Stalled),
        _ => error,
    })
}

impl AsFd for Session {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.reader.as_fd()
    }
}
