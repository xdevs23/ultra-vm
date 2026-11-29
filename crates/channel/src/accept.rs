// SPDX-License-Identifier: MIT
use crate::vsock;
use std::fmt;
use std::io;
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::thread;
use std::time::Duration;

const FIRST_RETRY: Duration = Duration::from_millis(10);

const SLOWEST_RETRY: Duration = Duration::from_secs(1);

pub trait Accept {
    type Connection;

    fn accept(&self) -> io::Result<Self::Connection>;
}

impl Accept for vsock::Listener {
    type Connection = (vsock::Stream, u32);

    fn accept(&self) -> io::Result<Self::Connection> {
        vsock::Listener::accept(self)
    }
}

impl Accept for UnixListener {
    type Connection = UnixStream;

    fn accept(&self) -> io::Result<Self::Connection> {
        UnixListener::accept(self).map(|(connection, _)| connection)
    }
}

impl Accept for TcpListener {
    type Connection = TcpStream;

    fn accept(&self) -> io::Result<Self::Connection> {
        TcpListener::accept(self).map(|(connection, _)| connection)
    }
}

#[derive(Debug)]
pub enum Outage<'a> {
    Began(&'a io::Error),
    Ended { failed: u32 },
}

impl fmt::Display for Outage<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Began(error) => write!(
                formatter,
                "accepting a connection fails and is tried again until it works: {error}"
            ),
            Self::Ended { failed } => write!(
                formatter,
                "accepting connections works again after {failed} failed attempts"
            ),
        }
    }
}

pub struct Connections<'a, L, R, P = fn(Duration)> {
    listener: &'a L,
    report: R,
    pause: P,
    failed: u32,
}

pub fn connections<L: Accept, R: FnMut(Outage<'_>)>(
    listener: &L,
    report: R,
) -> Connections<'_, L, R> {
    Connections {
        listener,
        report,
        pause: thread::sleep,
        failed: 0,
    }
}

fn retry_delay(failed: u32) -> Duration {
    2u32.checked_pow(failed.saturating_sub(1))
        .and_then(|doublings| FIRST_RETRY.checked_mul(doublings))
        .map_or(SLOWEST_RETRY, |delay| delay.min(SLOWEST_RETRY))
}

impl<L: Accept, R: FnMut(Outage<'_>), P: FnMut(Duration)> Iterator for Connections<'_, L, R, P> {
    type Item = L::Connection;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match self.listener.accept() {
                Ok(connection) => {
                    if self.failed > 0 {
                        (self.report)(Outage::Ended {
                            failed: self.failed,
                        });
                        self.failed = 0;
                    }
                    return Some(connection);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => {
                    if self.failed == 0 {
                        (self.report)(Outage::Began(&error));
                    }
                    self.failed = self.failed.saturating_add(1);
                    (self.pause)(retry_delay(self.failed));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    struct Scripted(RefCell<VecDeque<io::Result<u32>>>);

    impl Accept for Scripted {
        type Connection = u32;

        fn accept(&self) -> io::Result<u32> {
            self.0
                .borrow_mut()
                .pop_front()
                .expect("an accept past the end of the script")
        }
    }

    fn out_of_descriptors() -> io::Result<u32> {
        Err(io::Error::from_raw_os_error(nix::libc::EMFILE))
    }

    #[derive(Debug, PartialEq)]
    enum Reported {
        Began,
        Ended(u32),
    }

    struct Served {
        connections: Vec<u32>,
        pauses: Vec<Duration>,
        reports: Vec<Reported>,
    }

    fn serve(script: Vec<io::Result<u32>>) -> Served {
        let accepted = script.iter().filter(|step| step.is_ok()).count();
        let listener = Scripted(RefCell::new(script.into()));
        let pauses = RefCell::new(Vec::new());
        let reports = RefCell::new(Vec::new());
        let connections = Connections {
            listener: &listener,
            report: |outage: Outage<'_>| {
                reports.borrow_mut().push(match outage {
                    Outage::Began(_) => Reported::Began,
                    Outage::Ended { failed } => Reported::Ended(failed),
                })
            },
            pause: |delay| pauses.borrow_mut().push(delay),
            failed: 0,
        }
        .take(accepted)
        .collect();
        Served {
            connections,
            pauses: pauses.into_inner(),
            reports: reports.into_inner(),
        }
    }

    #[test]
    fn a_listener_that_keeps_failing_is_tried_again_ever_more_slowly() {
        let failures = 40;
        let mut script: Vec<_> = (0..failures).map(|_| out_of_descriptors()).collect();
        script.push(Ok(7));
        let served = serve(script);

        assert_eq!(served.connections, [7]);
        assert_eq!(served.pauses.len(), failures);
        assert!(served.pauses.iter().all(|pause| !pause.is_zero()));
        assert!(served.pauses.windows(2).all(|pair| pair[0] <= pair[1]));
        assert!(served.pauses.windows(2).any(|pair| pair[0] < pair[1]));
        assert_eq!(served.pauses.iter().max(), Some(&SLOWEST_RETRY));
    }

    #[test]
    fn an_outage_is_reported_when_it_begins_and_when_it_ends_however_long_it_lasts() {
        let mut script: Vec<_> = (0..1000).map(|_| out_of_descriptors()).collect();
        script.push(Ok(7));
        let served = serve(script);
        assert_eq!(served.reports, [Reported::Began, Reported::Ended(1000)]);
    }

    #[test]
    fn a_listener_that_works_is_neither_paused_nor_reported() {
        let served = serve(vec![Ok(1), Ok(2), Ok(3)]);
        assert_eq!(served.connections, [1, 2, 3]);
        assert!(served.pauses.is_empty());
        assert!(served.reports.is_empty());
    }

    #[test]
    fn the_retries_of_a_second_outage_start_fast_again() {
        let served = serve(vec![
            out_of_descriptors(),
            out_of_descriptors(),
            out_of_descriptors(),
            Ok(1),
            out_of_descriptors(),
            Ok(2),
        ]);
        assert_eq!(served.connections, [1, 2]);
        assert_eq!(served.pauses.first(), served.pauses.last());
        assert_eq!(
            served.reports,
            [
                Reported::Began,
                Reported::Ended(3),
                Reported::Began,
                Reported::Ended(1)
            ]
        );
    }

    #[test]
    fn an_interrupted_accept_is_tried_again_at_once() {
        let served = serve(vec![Err(io::ErrorKind::Interrupted.into()), Ok(1)]);
        assert_eq!(served.connections, [1]);
        assert!(served.pauses.is_empty());
        assert!(served.reports.is_empty());
    }
}
