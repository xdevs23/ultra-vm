mod discovery;
mod leader;
mod node;
mod wire;

use crate::doorbell::Doorbell;
use crate::log;
use crate::peers::Entry;
use crate::processes::JobSummary;
pub use leader::LeaderLock;
use leader::Rank;
use node::Node;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{self, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use wire::{Hello, Message};
pub use wire::{PeerOp, PeerResult};

pub const SERVICE_VERSION: u32 = 1;

pub const PEER_PROTOCOL_VERSION: u32 = 1;

const SOCKET_NAME: &str = "host-service.sock";

const LOCK_NAME: &str = "memory-leader.lock";

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Leadership {
    Leading,
    #[default]
    Following,
}

pub trait RequestHandler: Send + 'static {
    fn take(&self, op: PeerOp, responder: Responder);
}

struct Writer {
    stream: Mutex<UnixStream>,
}

impl Writer {
    fn send(&self, message: &Message) -> io::Result<()> {
        let line = wire::encode(message)?;
        let stream = self.stream.lock().unwrap_or_else(PoisonError::into_inner);
        (&*stream).write_all(&line)
    }

    fn close(&self) -> io::Result<()> {
        let stream = self.stream.lock().unwrap_or_else(PoisonError::into_inner);
        match stream.shutdown(Shutdown::Both) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotConnected => Ok(()),
            Err(error) => Err(error),
        }
    }
}

pub struct Responder {
    id: u64,
    writer: Arc<Writer>,
    answer_by: Instant,
}

impl Responder {
    pub fn answer_by(&self) -> Instant {
        self.answer_by
    }

    pub fn respond(self, result: PeerResult) -> io::Result<()> {
        let sent = self.writer.send(&Message::Response {
            id: self.id,
            result,
        });
        if sent.is_err() {
            self.writer.close()?;
        }
        sent
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallFailure {
    TimedOut,
    Gone,
    Refused(String),
    Unexpected(PeerResult),
}

impl fmt::Display for CallFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CallFailure::TimedOut => write!(f, "it did not answer in time"),
            CallFailure::Gone => write!(f, "it left before it answered"),
            CallFailure::Refused(reason) => write!(f, "it could not: {reason}"),
            CallFailure::Unexpected(result) => write!(f, "it answered with {result:?}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub vm_id: String,
    pub outcome: Result<PeerResult, CallFailure>,
}

pub fn outcome_of(result: PeerResult) -> Result<PeerResult, CallFailure> {
    match result {
        PeerResult::Error(reason) => Err(CallFailure::Refused(reason)),
        result => Ok(result),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inspected {
    pub largest_job: Option<JobSummary>,
    pub vm_resident: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inspection {
    pub vm_id: String,
    pub outcome: Result<Inspected, CallFailure>,
}

impl From<Answer> for Inspection {
    fn from(answer: Answer) -> Self {
        Inspection {
            vm_id: answer.vm_id,
            outcome: answer.outcome.and_then(|result| match result {
                PeerResult::Inspected {
                    largest_job,
                    vm_resident,
                } => Ok(Inspected {
                    largest_job,
                    vm_resident,
                }),
                other => Err(CallFailure::Unexpected(other)),
            }),
        }
    }
}

struct Live {
    connection: u64,
    rank: Rank,
    writer: Arc<Writer>,
}

struct Waiter {
    vm_id: String,
    connection: u64,
    answers: Sender<Answer>,
}

impl Waiter {
    fn answer(self, outcome: Result<PeerResult, CallFailure>) {
        let answer = Answer {
            vm_id: self.vm_id,
            outcome,
        };
        if let Err(mpsc::SendError(late)) = self.answers.send(answer) {
            log!(
                "the answer of {} came after its caller stopped waiting",
                late.vm_id
            );
        }
    }
}

#[derive(Default)]
struct Table {
    leadership: Leadership,
    acts_in_flight: usize,
    peers: HashMap<String, Live>,
    waiters: HashMap<u64, Waiter>,
    next_request: u64,
}

impl Table {
    fn fail_waiters_of(&mut self, connection: u64) {
        let failed: Vec<u64> = self
            .waiters
            .iter()
            .filter(|(_, waiter)| waiter.connection == connection)
            .map(|(&id, _)| id)
            .collect();
        for id in failed {
            if let Some(waiter) = self.waiters.remove(&id) {
                waiter.answer(Err(CallFailure::Gone));
            }
        }
    }
}

#[derive(Default)]
struct Shared {
    table: Mutex<Table>,
    acted: Condvar,
}

impl Shared {
    fn with_table<R>(&self, change: impl FnOnce(&mut Table) -> R) -> R {
        change(&mut self.table.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn wait_for_every_act_to_end(&self) {
        let table = self.table.lock().unwrap_or_else(PoisonError::into_inner);
        drop(
            self.acted
                .wait_while(table, |table| table.acts_in_flight > 0)
                .unwrap_or_else(PoisonError::into_inner),
        );
    }
}

struct Acting<'a> {
    cluster: &'a Cluster,
}

impl Drop for Acting<'_> {
    fn drop(&mut self) {
        let stepped_down = self.cluster.shared.with_table(|table| {
            table.acts_in_flight -= 1;
            table.acts_in_flight == 0 && table.leadership == Leadership::Following
        });
        self.cluster.shared.acted.notify_all();
        if stepped_down {
            if let Err(error) = self.cluster.acted.ring() {
                log!("cannot tell the peer thread that the last act of this leader ended, so it hands the lead over only at its next wakeup: {error}");
            }
        }
    }
}

pub struct Asked {
    answer_by: Instant,
    shared: Arc<Shared>,
    answers: Receiver<Answer>,
    outstanding: HashMap<u64, String>,
    unreachable: Vec<String>,
}

impl Asked {
    pub fn collect(self) -> Vec<Answer> {
        let deadline = self.answer_by;
        let mut collected: Vec<Answer> = self
            .unreachable
            .into_iter()
            .map(|vm_id| Answer {
                vm_id,
                outcome: Err(CallFailure::Gone),
            })
            .collect();
        let mut answered = HashSet::new();
        while answered.len() < self.outstanding.len() {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.answers.recv_timeout(left) {
                Ok(answer) => {
                    answered.insert(answer.vm_id.clone());
                    collected.push(answer);
                }
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => break,
            }
        }
        self.shared.with_table(|table| {
            for id in self.outstanding.keys() {
                table.waiters.remove(id);
            }
        });
        collected.extend(
            self.outstanding
                .into_values()
                .filter(|vm_id| !answered.contains(vm_id))
                .map(|vm_id| Answer {
                    vm_id,
                    outcome: Err(CallFailure::TimedOut),
                }),
        );
        collected.sort_by(|first, second| first.vm_id.cmp(&second.vm_id));
        collected
    }
}

pub struct Cluster {
    vm_id: String,
    shared: Arc<Shared>,
    acted: Arc<Doorbell>,
    stop: Option<UnixStream>,
    node: Option<JoinHandle<()>>,
}

#[derive(Debug)]
pub enum JoinError {
    NoEntry(PathBuf),
    NoRegistry(PathBuf),
    Bind(PathBuf, io::Error),
    Watch(io::Error),
    Start(io::Error),
}

impl fmt::Display for JoinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            JoinError::NoEntry(path) => {
                write!(f, "cannot read the registry entry {}", path.display())
            }
            JoinError::NoRegistry(path) => {
                write!(
                    f,
                    "the registry entry {} has no registry around it",
                    path.display()
                )
            }
            JoinError::Bind(path, error) => write!(f, "cannot serve {}: {error}", path.display()),
            JoinError::Watch(error) => write!(f, "cannot watch the registry: {error}"),
            JoinError::Start(error) => write!(f, "cannot start the peer thread: {error}"),
        }
    }
}

impl std::error::Error for JoinError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            JoinError::NoEntry(_) | JoinError::NoRegistry(_) => None,
            JoinError::Bind(_, error) | JoinError::Watch(error) | JoinError::Start(error) => {
                Some(error)
            }
        }
    }
}

pub fn leader_lock_of(entry: &Path) -> Result<LeaderLock, JoinError> {
    leader_lock_path(entry).map(LeaderLock::new)
}

fn leader_lock_path(entry: &Path) -> Result<PathBuf, JoinError> {
    entry
        .parent()
        .and_then(Path::parent)
        .map(|registry_parent| registry_parent.join(LOCK_NAME))
        .ok_or_else(|| JoinError::NoRegistry(entry.into()))
}

impl Cluster {
    pub fn join(
        entry: &Path,
        service_version: u32,
        handler: impl RequestHandler,
        doorbell: Arc<Doorbell>,
    ) -> Result<Self, JoinError> {
        let own = Entry::read(entry).ok_or_else(|| JoinError::NoEntry(entry.into()))?;
        let registry = entry
            .parent()
            .ok_or_else(|| JoinError::NoRegistry(entry.into()))?;
        let lock = leader_lock_path(entry)?;
        let socket = own.vm_dir.join(SOCKET_NAME);
        let vm_id = own.id;
        let hello = Hello {
            vm_id: vm_id.clone(),
            service_version,
            protocol_version: PEER_PROTOCOL_VERSION,
        };
        let shared = Arc::new(Shared::default());
        let acted = Arc::new(Doorbell::new().map_err(JoinError::Start)?);
        let (stop, stopped) = UnixStream::pair().map_err(JoinError::Start)?;
        let node = Node::start(node::Setup {
            hello,
            registry: registry.into(),
            socket,
            lock,
            shared: Arc::clone(&shared),
            handler: Box::new(handler),
            doorbell,
            acted: Arc::clone(&acted),
            stop: stopped,
        })?;
        let node = thread::Builder::new()
            .name("cluster".into())
            .spawn(move || {
                if let Err(error) = node.run() {
                    log!("the peer thread failed and stopped, so this VM takes no part in the memory rescue of the host until it joins its peers again: {error}");
                }
            })
            .map_err(JoinError::Start)?;
        Ok(Cluster {
            vm_id,
            shared,
            acted,
            stop: Some(stop),
            node: Some(node),
        })
    }

    pub fn is_running(&self) -> bool {
        self.node.as_ref().is_some_and(|node| !node.is_finished())
    }

    pub fn lead<R>(&self, act: impl FnOnce(&Cluster) -> R) -> Option<R> {
        let leading = self.shared.with_table(|table| {
            let leading = table.leadership == Leadership::Leading;
            if leading {
                table.acts_in_flight += 1;
            }
            leading
        });
        if !leading {
            return None;
        }
        let acting = Acting { cluster: self };
        let acted = act(self);
        drop(acting);
        Some(acted)
    }

    pub fn vm_id(&self) -> &str {
        &self.vm_id
    }

    pub fn leadership(&self) -> Leadership {
        self.shared.with_table(|table| table.leadership)
    }

    pub fn peers(&self) -> Vec<String> {
        let mut peers: Vec<String> = self
            .shared
            .with_table(|table| table.peers.keys().cloned().collect());
        peers.sort();
        peers
    }

    pub fn ask_all(&self, op: PeerOp, within: Duration) -> Asked {
        let peers: Vec<String> = self.peers();
        self.ask(&peers, op, within)
    }

    pub fn ask(&self, vm_ids: &[String], op: PeerOp, within: Duration) -> Asked {
        let answer_by = Instant::now() + within;
        let (answers, received) = mpsc::channel();
        let mut outstanding = HashMap::new();
        let mut unreachable = Vec::new();
        for vm_id in vm_ids {
            let asked = self.shared.with_table(|table| {
                let live = table.peers.get(vm_id)?;
                let id = table.next_request;
                table.next_request += 1;
                table.waiters.insert(
                    id,
                    Waiter {
                        vm_id: vm_id.clone(),
                        connection: live.connection,
                        answers: answers.clone(),
                    },
                );
                Some((id, Arc::clone(&live.writer)))
            });
            let Some((id, writer)) = asked else {
                unreachable.push(vm_id.clone());
                continue;
            };
            outstanding.insert(id, vm_id.clone());
            if let Err(error) = writer.send(&Message::Request { id, op, within }) {
                log!("cannot ask {vm_id} to {op:?}: {error}");
                if let Err(error) = writer.close() {
                    log!("cannot close the connection to {vm_id}: {error}");
                }
            }
        }
        Asked {
            answer_by,
            shared: Arc::clone(&self.shared),
            answers: received,
            outstanding,
            unreachable,
        }
    }

    pub fn inspect_all(&self, within: Duration) -> Vec<Inspection> {
        self.ask_all(PeerOp::Inspect, within)
            .collect()
            .into_iter()
            .map(Inspection::from)
            .collect()
    }

    pub fn reclaim_all(&self, within: Duration) -> Vec<Answer> {
        self.ask_all(PeerOp::Reclaim, within).collect()
    }

    pub fn stop_job(&self, vm_id: &str, within: Duration) -> Answer {
        let vm_id = vm_id.to_owned();
        self.ask(std::slice::from_ref(&vm_id), PeerOp::StopJob, within)
            .collect()
            .pop()
            .unwrap_or(Answer {
                vm_id,
                outcome: Err(CallFailure::Gone),
            })
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(node) = self.node.take() {
            if node.join().is_err() {
                log!("the peer thread ended in a panic");
            }
        }
    }
}
