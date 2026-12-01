use super::lock;
use super::modes::Modes;
use crate::dtach;
use nix::errno::Errno;
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use std::io::{self, ErrorKind, Read};
use std::net::Shutdown;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

enum Tracked {
    Running(Box<Modes>),
    Ended,
}

struct Tracking {
    output: UnixStream,
    tracked: Mutex<Tracked>,
}

impl Tracking {
    fn catch_up(&self) -> MutexGuard<'_, Tracked> {
        let mut tracked = lock(&self.tracked);
        if let Tracked::Running(modes) = &mut *tracked {
            if !observe_available_output(&self.output, modes) {
                *tracked = Tracked::Ended;
            }
        }
        tracked
    }
}

fn observe_available_output(mut output: &UnixStream, modes: &mut Modes) -> bool {
    let mut buffer = [0u8; 16 * 1024];
    loop {
        match output.read(&mut buffer) {
            Ok(0) => return false,
            Ok(read) => modes.observe(&buffer[..read]),
            Err(error) if error.kind() == ErrorKind::WouldBlock => return true,
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
}

pub struct ModeTracker {
    tracking: Arc<Tracking>,
    follower: Option<JoinHandle<()>>,
}

impl ModeTracker {
    pub fn start(client: dtach::Client) -> io::Result<Self> {
        let output = client.into_output();
        output.set_nonblocking(true)?;
        let tracking = Arc::new(Tracking {
            output,
            tracked: Mutex::new(Tracked::Running(Box::default())),
        });
        let follower = {
            let tracking = Arc::clone(&tracking);
            thread::spawn(move || follow(&tracking))
        };
        Ok(Self {
            tracking,
            follower: Some(follower),
        })
    }

    pub fn is_tracking(&self) -> bool {
        matches!(*self.tracking.catch_up(), Tracked::Running(_))
    }

    pub fn replay(&self) -> Vec<u8> {
        match &*self.tracking.catch_up() {
            Tracked::Running(modes) => modes.replay(),
            Tracked::Ended => Vec::new(),
        }
    }
}

fn follow(tracking: &Tracking) {
    let mut readable = [PollFd::new(tracking.output.as_fd(), PollFlags::POLLIN)];
    loop {
        match poll(&mut readable, PollTimeout::NONE) {
            Ok(_) | Err(Errno::EINTR) => {}
            Err(_) => {
                *lock(&tracking.tracked) = Tracked::Ended;
                return;
            }
        }
        if matches!(*tracking.catch_up(), Tracked::Ended) {
            return;
        }
    }
}

impl Drop for ModeTracker {
    fn drop(&mut self) {
        let _fails_only_once_already_disconnected = self.tracking.output.shutdown(Shutdown::Both);
        if let Some(follower) = self.follower.take() {
            let _a_panic_was_already_reported = follower.join();
        }
    }
}
