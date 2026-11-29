use std::io::{self, Write};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};

pub struct StalledHost {
    entered: Sender<()>,
    released: Receiver<()>,
    written: Arc<Mutex<Vec<u8>>>,
}

pub struct Stall {
    pub entered: Receiver<()>,
    pub release: Sender<()>,
    pub written: Arc<Mutex<Vec<u8>>>,
}

pub fn stalled_host() -> (StalledHost, Stall) {
    let (entered_sender, entered) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let written = Arc::new(Mutex::new(Vec::new()));
    let host = StalledHost {
        entered: entered_sender,
        released,
        written: Arc::clone(&written),
    };
    let stall = Stall {
        entered,
        release,
        written,
    };
    (host, stall)
}

impl Write for StalledHost {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let _test_may_have_ended = self.entered.send(());
        let _released_by_the_drop = self.released.recv();
        self.written.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
