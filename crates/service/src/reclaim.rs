use crate::link::{Dial, Link};
use crate::proto::{Command, Reply};
use std::io;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

pub struct Reclaimed<P> {
    pub purpose: P,
    pub outcome: io::Result<Reply>,
}

pub struct Reclaimer<P> {
    asked: Sender<P>,
    done: Receiver<Reclaimed<P>>,
    outstanding: usize,
}

impl<P: Send + 'static> Reclaimer<P> {
    pub fn start<D>(mut link: Link<D>) -> io::Result<Self>
    where
        D: Dial + Send + 'static,
        D::Stream: Send,
    {
        let (asked, orders) = mpsc::channel::<P>();
        let (finished, done) = mpsc::channel();
        thread::Builder::new()
            .name("reclaim".into())
            .spawn(move || {
                for purpose in orders {
                    let outcome = link.send(&Command::ReclaimMemory);
                    let reclaimed = Reclaimed { purpose, outcome };
                    if finished.send(reclaimed).is_err() {
                        return;
                    }
                }
            })?;
        Ok(Self {
            asked,
            done,
            outstanding: 0,
        })
    }

    pub fn ask(&mut self, purpose: P) {
        if self.asked.send(purpose).is_ok() {
            self.outstanding += 1;
        }
    }

    pub fn is_idle(&self) -> bool {
        self.outstanding == 0
    }

    pub fn finished(&mut self) -> Option<Reclaimed<P>> {
        let finished = self.done.try_recv().ok()?;
        self.outstanding -= 1;
        Some(finished)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;
    use vm_channel::frame;

    struct Pairs(Sender<UnixStream>);

    impl Dial for Pairs {
        type Stream = UnixStream;

        fn timeout(&self) -> Duration {
            Duration::from_secs(60)
        }

        fn dial(&self, _within: Duration) -> io::Result<UnixStream> {
            let (host, guest) = UnixStream::pair()?;
            self.0.send(guest).map_err(io::Error::other)?;
            Ok(host)
        }
    }

    #[test]
    fn a_reclaim_in_progress_does_not_hold_the_one_who_asked() {
        let (guests, dialled) = mpsc::channel();
        let mut reclaimer = Reclaimer::start(Link::new(Pairs(guests))).unwrap();
        assert!(reclaimer.is_idle());

        reclaimer.ask("pressure");
        reclaimer.ask("release");
        let mut guest = dialled.recv().unwrap();
        let _order: Command = frame::read_frame(&mut guest).unwrap();
        assert!(!reclaimer.is_idle());
        assert!(reclaimer.finished().is_none());

        frame::write_frame(&mut guest, &Reply::Done).unwrap();
        let _order: Command = frame::read_frame(&mut guest).unwrap();
        frame::write_frame(&mut guest, &Reply::Failed("busy".into())).unwrap();
        drop(guest);

        let outcomes: Vec<_> = reclaimer
            .done
            .iter()
            .take(2)
            .map(|reclaimed| (reclaimed.purpose, reclaimed.outcome))
            .collect();
        assert!(matches!(outcomes[0], ("pressure", Ok(Reply::Done))));
        assert!(matches!(outcomes[1], ("release", Ok(Reply::Failed(_)))));
    }
}
