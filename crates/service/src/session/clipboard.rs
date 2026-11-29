use super::outbox::Outbox;
use super::CLIPBOARD_TIMEOUT;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard};

#[derive(Debug, PartialEq, Eq)]
pub struct Pasted {
    pub exit: i32,
    pub stdout: Vec<u8>,
}

impl Pasted {
    pub fn nothing() -> Self {
        Self {
            exit: 1,
            stdout: Vec::new(),
        }
    }
}

pub struct Route {
    host: Arc<Outbox>,
    replies: Mutex<HashMap<u64, Sender<Pasted>>>,
}

impl Route {
    pub fn answer(&self, id: u64, pasted: Pasted) {
        if let Some(waiting) = lock(&self.replies).remove(&id) {
            let _ = waiting.send(pasted);
        }
    }
}

#[derive(Default)]
pub struct Clipboard {
    routes: Mutex<Vec<Arc<Route>>>,
    next_call: AtomicU64,
}

#[derive(Deserialize)]
struct ShimRequest {
    argv: Vec<String>,
}

#[derive(Serialize)]
struct ShimHeader {
    exit: i32,
    len: usize,
}

impl Clipboard {
    pub fn attach(&self, host: Arc<Outbox>) -> Arc<Route> {
        let route = Arc::new(Route {
            host,
            replies: Mutex::new(HashMap::new()),
        });
        lock(&self.routes).push(Arc::clone(&route));
        route
    }

    pub fn detach(&self, route: &Arc<Route>) {
        lock(&self.routes).retain(|attached| !Arc::ptr_eq(attached, route));
        lock(&route.replies).clear();
    }

    pub fn typed(&self, route: &Arc<Route>) {
        let mut routes = lock(&self.routes);
        if routes.last().is_some_and(|last| Arc::ptr_eq(last, route)) {
            return;
        }
        if let Some(position) = routes.iter().position(|other| Arc::ptr_eq(other, route)) {
            let typed = routes.remove(position);
            routes.push(typed);
        }
    }

    pub fn call(&self, argv: Vec<String>) -> Pasted {
        let Some(route) = lock(&self.routes).last().cloned() else {
            return Pasted::nothing();
        };
        let id = self.next_call.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = mpsc::channel();
        lock(&route.replies).insert(id, sender);
        let answer = route
            .host
            .call(id, argv)
            .then(|| receiver.recv_timeout(CLIPBOARD_TIMEOUT).ok())
            .flatten();
        lock(&route.replies).remove(&id);
        answer.unwrap_or_else(Pasted::nothing)
    }

    pub fn serve_shim(&self, connection: UnixStream) -> io::Result<()> {
        connection.set_read_timeout(Some(CLIPBOARD_TIMEOUT))?;
        connection.set_write_timeout(Some(CLIPBOARD_TIMEOUT))?;
        let mut line = String::new();
        BufReader::new(&connection).read_line(&mut line)?;
        let pasted = match serde_json::from_str::<ShimRequest>(&line) {
            Ok(request) => self.call(request.argv),
            Err(_) => Pasted::nothing(),
        };
        let header = ShimHeader {
            exit: pasted.exit,
            len: pasted.stdout.len(),
        };
        let mut connection = connection;
        let mut reply = serde_json::to_vec(&header).map_err(io::Error::other)?;
        reply.push(b'\n');
        reply.extend_from_slice(&pasted.stdout);
        connection.write_all(&reply)
    }
}

fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::super::stalled_host::stalled_host;
    use super::*;
    use std::thread;

    #[test]
    fn a_call_to_a_host_that_takes_nothing_comes_back_empty() {
        let clipboard = Clipboard::default();
        let outbox = Arc::new(Outbox::default());
        let (mut host, stall) = stalled_host();
        let writer = {
            let outbox = Arc::clone(&outbox);
            thread::spawn(move || outbox.write_to(&mut host))
        };
        let route = clipboard.attach(Arc::clone(&outbox));
        assert!(outbox.output(b"output the host never takes".to_vec()));
        stall.entered.recv().unwrap();

        assert_eq!(clipboard.call(vec!["-l".into()]), Pasted::nothing());

        clipboard.detach(&route);
        outbox.close();
        drop(stall.release);
        writer.join().unwrap();
    }
}
