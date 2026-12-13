// SPDX-License-Identifier: MIT

//! Host-side Wayland translating proxy and policy/approval broker for `isolated-vm`.

#![forbid(unsafe_code)]

use std::io;
use std::os::fd::BorrowedFd;
use std::time::{Duration, Instant};

use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::io::{read, Errno};
use rustix::net::{shutdown, Shutdown};
use vm_log::log;

pub mod broker;
pub mod proxy;
pub mod sanitize;
pub mod secctx;
pub mod seqpacket;

const SHUTDOWN_DRAIN_DEADLINE: Duration = Duration::from_millis(50);

pub(crate) fn duration_to_timespec(duration: Duration) -> Timespec {
    Timespec {
        tv_sec: i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
        tv_nsec: i64::from(duration.subsec_nanos()),
    }
}

pub(crate) fn shutdown_unix_stream_cleanly(fd: BorrowedFd<'_>) {
    match shutdown(fd, Shutdown::Write) {
        Ok(()) | Err(Errno::NOTCONN | Errno::PIPE) => {}
        Err(err) => {
            log!(
                "display-host: failed to shut down Unix stream write half: {}",
                io::Error::from(err)
            );
        }
    }

    let deadline = Instant::now() + SHUTDOWN_DRAIN_DEADLINE;
    let mut scratch = [0u8; 4096];

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return;
        }

        let timeout = duration_to_timespec(remaining);
        let mut fds = [PollFd::new(&fd, PollFlags::IN)];
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) => return,
            Ok(_) => {
                let revents = fds[0].revents();
                if revents.intersects(PollFlags::HUP | PollFlags::ERR)
                    && !revents.contains(PollFlags::IN)
                {
                    return;
                }
            }
            Err(Errno::INTR) => continue,
            Err(err) => {
                log!(
                    "display-host: poll failed while draining Unix stream during shutdown: {}",
                    io::Error::from(err)
                );
                return;
            }
        }

        loop {
            match read(fd, &mut scratch) {
                Ok(0) | Err(Errno::CONNRESET | Errno::PIPE | Errno::NOTCONN) => return,
                Ok(_) => {
                    if Instant::now() >= deadline {
                        return;
                    }
                }
                Err(Errno::INTR) => {}
                Err(err) if err == Errno::AGAIN || err == Errno::WOULDBLOCK => break,
                Err(err) => {
                    log!(
                        "display-host: error draining Unix stream during shutdown: {}",
                        io::Error::from(err)
                    );
                    return;
                }
            }
        }
    }
}
