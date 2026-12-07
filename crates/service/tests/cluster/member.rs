use isolated_vm_service::cluster::{
    Cluster, Leadership, PeerOp, PeerResult, RequestHandler, Responder, PEER_PROTOCOL_VERSION,
};
use isolated_vm_service::doorbell::Doorbell;
use isolated_vm_service::processes::{JobSummary, Resident};
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use rustix::io::Errno;
use rustix::net::{
    bind, connect, listen, socket_with, AddressFamily, SocketAddrUnix, SocketFlags, SocketType,
};
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};

pub const GIB: u64 = 1 << 30;

pub struct Registry {
    pub base: PathBuf,
}

impl Registry {
    pub fn new() -> Self {
        static REGISTRIES: AtomicU32 = AtomicU32::new(0);
        let base = std::env::temp_dir().join(format!(
            "cluster-{}-{}",
            std::process::id(),
            REGISTRIES.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(base.join("vms")).unwrap();
        Registry { base }
    }

    pub fn register(&self, id: &str, name: &str) -> PathBuf {
        register(&self.base, id, name)
    }

    pub fn socket(&self, id: &str) -> PathBuf {
        self.base.join("vms").join(id).join("host-service.sock")
    }

    pub fn leader_lock(&self) -> fs::File {
        fs::File::options()
            .read(true)
            .write(true)
            .open(self.base.join("memory-leader.lock"))
            .unwrap()
    }
}

pub struct RawPeer {
    received: BufReader<UnixStream>,
}

impl RawPeer {
    pub fn connect(socket: &Path) -> RawPeer {
        RawPeer::from_stream(UnixStream::connect(socket).unwrap())
    }

    pub fn from_stream(stream: UnixStream) -> RawPeer {
        RawPeer {
            received: BufReader::new(stream),
        }
    }

    pub fn greet(socket: &Path, vm_id: &str, service_version: u32) -> RawPeer {
        let peer = RawPeer::connect(socket);
        let hello = serde_json::json!({ "hello": {
            "vmId": vm_id,
            "serviceVersion": service_version,
            "protocolVersion": PEER_PROTOCOL_VERSION,
        } });
        writeln!(peer.received.get_ref(), "{hello}").unwrap();
        peer
    }

    pub fn wait_to_be_hung_up(mut self) {
        let mut line = String::new();
        loop {
            line.clear();
            match self.received.read_line(&mut line) {
                Ok(0) => return,
                Ok(_) => {}
                Err(error) => {
                    assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
                    return;
                }
            }
        }
    }
}

pub struct StalledListener {
    _listener: OwnedFd,
    _queued: UnixStream,
}

impl StalledListener {
    pub fn bind(socket: &Path) -> StalledListener {
        let address = SocketAddrUnix::new(socket).unwrap();
        let listener = socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::CLOEXEC,
            None,
        )
        .unwrap();
        bind(&listener, &address).unwrap();
        listen(&listener, 0).unwrap();
        let queued = UnixStream::connect(socket).unwrap();
        let another = socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
            None,
        )
        .unwrap();
        assert_eq!(connect(&another, &address), Err(Errno::AGAIN));
        StalledListener {
            _listener: listener,
            _queued: queued,
        }
    }
}

pub fn register(base: &Path, id: &str, name: &str) -> PathBuf {
    let vm_dir = base.join("vms").join(id);
    fs::create_dir_all(&vm_dir).unwrap();
    let entry = base.join("vms").join(format!("{id}.json"));
    let json = serde_json::json!({ "id": id, "name": name, "vmDir": vm_dir });
    fs::write(&entry, json.to_string()).unwrap();
    entry
}

impl Drop for Registry {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.base).unwrap();
    }
}

pub enum Behaviour {
    Answers(Option<JobSummary>),
    JobEndsBeforeItsStop(JobSummary),
    Wedged,
}

struct TestVm {
    behaviour: Mutex<Behaviour>,
    taken: Mutex<Sender<PeerOp>>,
    held: Mutex<Vec<Responder>>,
}

pub fn job(total_resident: u64, pid: i32) -> JobSummary {
    JobSummary {
        total_resident,
        process_count: 2,
        largest: Resident {
            pid,
            binary: None,
            name: Some("cc".into()),
            resident: total_resident / 2,
        },
    }
}

pub fn inspected(largest_job: Option<JobSummary>) -> PeerResult {
    PeerResult::Inspected {
        vm_resident: largest_job
            .as_ref()
            .map_or(0, |job| i64::try_from(job.total_resident).unwrap()),
        largest_job,
    }
}

pub fn stopped(job: Option<JobSummary>) -> PeerResult {
    PeerResult::Stopped {
        total_resident: job.as_ref().map_or(0, |job| job.total_resident),
        stopped: job.map(|job| vec![job.largest]).unwrap_or_default(),
    }
}

impl RequestHandler for TestVm {
    fn take(&self, op: PeerOp, responder: Responder) {
        self.taken.lock().unwrap().send(op).unwrap();
        let result = match (&mut *self.behaviour.lock().unwrap(), op) {
            (Behaviour::Wedged, _) => None,
            (Behaviour::Answers(_) | Behaviour::JobEndsBeforeItsStop(_), PeerOp::Reclaim) => {
                Some(PeerResult::Reclaimed { started: true })
            }
            (Behaviour::Answers(job), PeerOp::Inspect) => Some(inspected(job.clone())),
            (Behaviour::Answers(job), PeerOp::StopJob) => Some(stopped(job.take())),
            (Behaviour::JobEndsBeforeItsStop(job), PeerOp::Inspect) => {
                Some(inspected(Some(job.clone())))
            }
            (Behaviour::JobEndsBeforeItsStop(_), PeerOp::StopJob) => Some(stopped(None)),
        };
        match result {
            Some(result) => responder.respond(result).unwrap(),
            None => self.held.lock().unwrap().push(responder),
        }
    }
}

pub struct Member {
    pub id: String,
    pub cluster: Cluster,
    doorbell: Arc<Doorbell>,
    pub taken: Receiver<PeerOp>,
}

impl Member {
    pub fn join(registry: &Registry, id: &str, version: u32, behaviour: Behaviour) -> Member {
        Member::join_at(&registry.base, id, version, behaviour)
    }

    pub fn join_at(base: &Path, id: &str, version: u32, behaviour: Behaviour) -> Member {
        let entry = register(base, id, "");
        let (taken, received) = mpsc::channel();
        let doorbell = Arc::new(Doorbell::new().unwrap());
        let vm = TestVm {
            behaviour: Mutex::new(behaviour),
            taken: Mutex::new(taken),
            held: Mutex::new(Vec::new()),
        };
        let cluster = Cluster::join(&entry, version, vm, Arc::clone(&doorbell)).unwrap();
        Member {
            id: id.into(),
            cluster,
            doorbell,
            taken: received,
        }
    }

    fn wait_until(&self, condition: impl Fn(&Member) -> bool) {
        loop {
            if condition(self) {
                return;
            }
            let mut fds = [PollFd::new(self.doorbell.as_fd(), PollFlags::POLLIN)];
            poll(&mut fds, PollTimeout::NONE).unwrap();
            self.doorbell.answer().unwrap();
        }
    }

    pub fn wait_for_peers(&self, count: usize) {
        self.wait_until(|member| member.cluster.peers().len() == count);
    }

    pub fn wait_to_lead(&self) {
        self.wait_until(|member| member.cluster.leadership() == Leadership::Leading);
    }

    pub fn wait_to_follow(&self) {
        self.wait_until(|member| member.cluster.leadership() == Leadership::Following);
    }
}

pub fn answering(total_resident: u64, pid: i32) -> Behaviour {
    Behaviour::Answers(Some(job(total_resident, pid)))
}
