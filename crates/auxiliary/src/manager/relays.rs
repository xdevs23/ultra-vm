use crate::proto::{Relay, RelayFrame};
use crate::token;
use std::collections::HashMap;
use std::io;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};
use vm_channel::{accept, frame};
use vm_log::log;

const CARRY_WITHIN: Duration = Duration::from_secs(15);

const DETACHED_FOR: Duration = Duration::from_secs(600);

const WRITE_WITHIN: Duration = Duration::from_secs(5);

#[derive(Default)]
pub struct Relays {
    open: Mutex<HashMap<String, Arc<Open>>>,
}

struct Open {
    port: u16,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    host: Option<TcpStream>,
    attached: u64,
    detached_at: Option<Instant>,
    next_id: u64,
    waiting: HashMap<u64, TcpStream>,
    closed: bool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

impl Relays {
    pub fn open(self: &Arc<Self>) -> io::Result<Relay> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let port = listener.local_addr()?.port();
        let token = token::random().map_err(io::Error::other)?;
        let open = Arc::new(Open {
            port,
            state: Mutex::new(State {
                detached_at: Some(Instant::now()),
                ..State::default()
            }),
        });
        lock(&self.open).insert(token.clone(), Arc::clone(&open));
        let relays = Arc::clone(self);
        let watched = token.clone();
        thread::spawn(move || {
            let outage = |outage: accept::Outage<'_>| {
                log!("isolated-vm-auxiliary-manager: the relay on port {port}: {outage}");
            };
            accept::connections(&listener, outage)
                .take_while(|_| !lock(&open.state).closed)
                .for_each(|mount| open.dial(mount));
        });
        thread::spawn(move || relays.close_when_detached(&watched));
        Ok(Relay { port, token })
    }

    fn find(&self, token: &str) -> Option<Arc<Open>> {
        lock(&self.open).get(token).cloned()
    }

    pub fn knows(&self, token: &str) -> bool {
        self.find(token).is_some()
    }

    pub fn attach(&self, token: &str, host: TcpStream) -> io::Result<()> {
        let Some(open) = self.find(token) else {
            return Ok(());
        };
        host.set_write_timeout(Some(WRITE_WITHIN))?;
        let reader = host.try_clone()?;
        let attached = {
            let mut state = lock(&open.state);
            if let Some(earlier) = state.host.replace(host) {
                let _ = earlier.shutdown(Shutdown::Both);
            }
            state.attached += 1;
            state.detached_at = None;
            state.attached
        };
        thread::spawn(move || {
            let _ = io::copy(&mut &reader, &mut io::sink());
            let mut state = lock(&open.state);
            if state.attached == attached {
                state.host = None;
                state.detached_at = Some(Instant::now());
            }
        });
        Ok(())
    }

    pub fn carry(&self, token: &str, id: u64) -> Option<TcpStream> {
        lock(&self.find(token)?.state).waiting.remove(&id)
    }

    fn close_when_detached(&self, token: &str) {
        loop {
            thread::sleep(Duration::from_secs(30));
            let Some(open) = self.find(token) else { return };
            let expired = lock(&open.state)
                .detached_at
                .is_some_and(|since| since.elapsed() > DETACHED_FOR);
            if expired {
                lock(&self.open).remove(token);
                lock(&open.state).closed = true;
                let _ = TcpStream::connect(("127.0.0.1", open.port));
                return;
            }
        }
    }
}

impl Open {
    fn dial(self: &Arc<Self>, mount: TcpStream) {
        let mut state = lock(&self.state);
        state.next_id += 1;
        let id = state.next_id;
        let Some(host) = state.host.as_mut() else {
            return;
        };
        if frame::write_frame(host, &RelayFrame::Dial { id }).is_err() {
            return;
        }
        state.waiting.insert(id, mount);
        drop(state);
        let open = Arc::clone(self);
        thread::spawn(move || {
            thread::sleep(CARRY_WITHIN);
            lock(&open.state).waiting.remove(&id);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::broker::carry::Carrier;
    use crate::manager::screens::Screens;
    use crate::manager::ssh::Sshd;
    use crate::manager::Manager;
    use std::io::{Read, Write};
    use std::path::PathBuf;

    fn serve(listener: TcpListener, each: impl Fn(TcpStream) + Send + Sync + 'static) {
        let each = Arc::new(each);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let each = Arc::clone(&each);
                thread::spawn(move || each(stream));
            }
        });
    }

    #[test]
    fn a_mount_connection_reaches_the_host_file_server_through_the_relay() {
        let echo = TcpListener::bind("127.0.0.1:0").unwrap();
        let file_server = echo.local_addr().unwrap();
        serve(echo, |stream| {
            let _ = io::copy(&mut &stream, &mut &stream);
        });

        let relays = Arc::new(Relays::default());
        let manager = Arc::new(Manager {
            name: "builder".parse().unwrap(),
            sshd: Sshd {
                authorized_keys: PathBuf::from("/nonexistent/authorized_keys"),
                host_key: PathBuf::from("/nonexistent/host_key"),
            },
            screens: Arc::new(Screens::new(PathBuf::from("/nonexistent/authorized_keys"))),
            relays: Arc::clone(&relays),
        });
        let port = TcpListener::bind("127.0.0.1:0").unwrap();
        let auxiliary = port.local_addr().unwrap();
        serve(port, move |peer| {
            let _ = manager.serve(peer);
        });

        let relay = relays.open().unwrap();
        let _carrier = Carrier::start(
            "builder".parse().unwrap(),
            auxiliary,
            relay.token.clone(),
            file_server,
        );
        let started = Instant::now();
        while lock(&relays.find(&relay.token).unwrap().state)
            .host
            .is_none()
        {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "never attached"
            );
            thread::sleep(Duration::from_millis(20));
        }

        for round in 0..3 {
            let mut mount = TcpStream::connect(("127.0.0.1", relay.port)).unwrap();
            mount
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let message = format!("connection {round}");
            mount.write_all(message.as_bytes()).unwrap();
            let mut echoed = vec![0; message.len()];
            mount.read_exact(&mut echoed).unwrap();
            assert_eq!(echoed, message.as_bytes());
        }
    }

    #[test]
    fn a_wrong_token_attaches_nothing() {
        let relays = Arc::new(Relays::default());
        relays.open().unwrap();
        assert!(!relays.knows("0123"));
        assert!(relays.carry("0123", 1).is_none());
    }
}
