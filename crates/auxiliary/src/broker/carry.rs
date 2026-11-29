use crate::name::Name;
use crate::proto::{RelayFrame, Reply, Request};
use crate::relay::splice;
use nix::sys::socket::{setsockopt, sockopt};
use std::io;
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use vm_channel::frame;
use vm_log::log;

const DIAL_TIMEOUT: Duration = Duration::from_secs(10);
const RETRY_AFTER: Duration = Duration::from_secs(5);

const PROBE_AFTER_SECONDS: u32 = 30;
const PROBE_INTERVAL_SECONDS: u32 = 10;
const UNANSWERED_PROBES: u32 = 3;

pub struct Carrier {
    stopped: Arc<AtomicBool>,
    attached: Arc<Mutex<Option<TcpStream>>>,
}

struct Route {
    name: Name,
    auxiliary: SocketAddr,
    token: String,
    file_server: SocketAddr,
    answer_within: Duration,
}

impl Carrier {
    pub fn start(
        name: Name,
        auxiliary: SocketAddr,
        token: String,
        file_server: SocketAddr,
    ) -> Self {
        let stopped = Arc::new(AtomicBool::new(false));
        let attached = Arc::new(Mutex::new(None));
        let route = Arc::new(Route {
            name,
            auxiliary,
            token,
            file_server,
            answer_within: DIAL_TIMEOUT,
        });
        let (until, holding) = (Arc::clone(&stopped), Arc::clone(&attached));
        thread::spawn(move || {
            while !until.load(Ordering::SeqCst) {
                if let Err(error) = route.carry(&holding, &until) {
                    log!(
                        "isolated-vm-share-broker: the relay on {} for {}: {error}",
                        route.auxiliary,
                        route.name
                    );
                }
                thread::sleep(RETRY_AFTER);
            }
        });
        Self { stopped, attached }
    }
}

impl Drop for Carrier {
    fn drop(&mut self) {
        let mut attached = self
            .attached
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        self.stopped.store(true, Ordering::SeqCst);
        if let Some(attached) = attached.take() {
            let _ = attached.shutdown(Shutdown::Both);
        }
    }
}

impl Route {
    fn open(&self, request: &Request, answered: fn(&Reply) -> bool) -> io::Result<TcpStream> {
        let mut auxiliary = TcpStream::connect_timeout(&self.auxiliary, DIAL_TIMEOUT)?;
        auxiliary.set_read_timeout(Some(self.answer_within))?;
        frame::write_frame(&mut auxiliary, request)?;
        let reply = frame::read_frame::<_, Reply>(&mut auxiliary)?;
        auxiliary.set_read_timeout(None)?;
        match reply {
            reply if answered(&reply) => Ok(auxiliary),
            Reply::Failed(reason) => Err(io::Error::other(reason)),
            other => Err(io::Error::other(format!(
                "the auxiliary answered {other:?}"
            ))),
        }
    }

    fn carry(
        self: &Arc<Self>,
        holding: &Mutex<Option<TcpStream>>,
        stopped: &AtomicBool,
    ) -> io::Result<()> {
        let attach = Request::Attach {
            name: self.name.clone(),
            token: self.token.clone(),
        };
        let mut attached = self.open(&attach, |reply| matches!(reply, Reply::Attached))?;
        probe_when_idle(&attached)?;
        if let Ok(mut holding) = holding.lock() {
            if stopped.load(Ordering::SeqCst) {
                return Ok(());
            }
            *holding = Some(attached.try_clone()?);
        }
        loop {
            let RelayFrame::Dial { id } = frame::read_frame(&mut attached)?;
            let route = Arc::clone(self);
            thread::spawn(move || {
                if let Err(error) = route.connect(id) {
                    log!(
                        "isolated-vm-share-broker: connection {id} for {}: {error}",
                        route.name
                    );
                }
            });
        }
    }

    fn connect(&self, id: u64) -> io::Result<()> {
        let carry = Request::Carry {
            name: self.name.clone(),
            token: self.token.clone(),
            id,
        };
        let data = self.open(&carry, |reply| matches!(reply, Reply::Carrying))?;
        let file_server = TcpStream::connect_timeout(&self.file_server, DIAL_TIMEOUT)?;
        splice(data, file_server)
    }
}

fn probe_when_idle(attachment: &TcpStream) -> io::Result<()> {
    setsockopt(attachment, sockopt::KeepAlive, &true)?;
    setsockopt(attachment, sockopt::TcpKeepIdle, &PROBE_AFTER_SECONDS)?;
    setsockopt(
        attachment,
        sockopt::TcpKeepInterval,
        &PROBE_INTERVAL_SECONDS,
    )?;
    setsockopt(attachment, sockopt::TcpKeepCount, &UNANSWERED_PROBES)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn route(auxiliary: SocketAddr, answer_within: Duration) -> Arc<Route> {
        Arc::new(Route {
            name: "builder".parse().unwrap(),
            auxiliary,
            token: "token".into(),
            file_server: auxiliary,
            answer_within,
        })
    }

    #[test]
    fn an_auxiliary_that_never_answers_does_not_keep_the_carrier() {
        let silent = TcpListener::bind("127.0.0.1:0").unwrap();
        let route = route(silent.local_addr().unwrap(), Duration::from_millis(1));
        let auxiliary = thread::spawn(move || silent.accept().unwrap().0);

        let carried = route.carry(&Mutex::new(None), &AtomicBool::new(false));

        assert!(carried.is_err());
        drop(auxiliary.join().unwrap());
    }

    #[test]
    fn an_attachment_is_probed_while_it_carries_nothing() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let route = route(listener.local_addr().unwrap(), DIAL_TIMEOUT);
        let auxiliary = thread::spawn(move || {
            let (mut peer, _) = listener.accept().unwrap();
            let _: Request = frame::read_frame(&mut peer).unwrap();
            frame::write_frame(&mut peer, &Reply::Attached).unwrap();
        });
        let attachment = Mutex::new(None);

        let _ended = route.carry(&attachment, &AtomicBool::new(false));

        auxiliary.join().unwrap();
        let attachment = attachment.lock().unwrap().take().unwrap();
        assert!(nix::sys::socket::getsockopt(&attachment, sockopt::KeepAlive).unwrap());
    }
}
