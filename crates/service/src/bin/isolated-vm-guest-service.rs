use isolated_vm_service::cleanup::{Cleaner, Tools};
use isolated_vm_service::commands::{self, Commands};
use isolated_vm_service::episodes::REPEAT;
use isolated_vm_service::log;
use isolated_vm_service::memory::Memory;
use isolated_vm_service::memory_files::{self, MemoryMount};
use isolated_vm_service::processes::{self, Resident};
use isolated_vm_service::proto::{
    Cleanup, CleanupReport, CpuReport, GuestUse, Reply, Report, RescueReport, Status,
    StorageReport, GUEST_PORT,
};
use isolated_vm_service::session::{self, guest::Session};
use isolated_vm_service::space::Volume;
use isolated_vm_service::victim::{self, Protection, StoppedJob};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use vm_channel::{accept, vsock};

fn main() {
    match session_from_env() {
        Some(session) => {
            let session = Arc::new(session);
            if let Some(socket) = std::env::var_os("ISOLATED_VM_CLIPBOARD_SOCKET") {
                let session = Arc::clone(&session);
                thread::spawn(move || serve_clipboard(session, PathBuf::from(socket)));
            }
            {
                let session = Arc::clone(&session);
                thread::spawn(move || track_modes_of_each_start(&session));
            }
            thread::spawn(move || serve_sessions(session));
        }
        None => log!("no session is configured; only management commands are served"),
    }
    serve_management();
}

fn outage(served: &'static str) -> impl FnMut(accept::Outage<'_>) {
    move |outage| log!("{served}: {outage}")
}

fn spawn_for_connection(what: &str, serve: impl FnOnce() + Send + 'static) {
    if let Err(error) = thread::Builder::new().spawn(serve) {
        log!("cannot start a thread for {what}: {error}");
    }
}

fn serve_clipboard(session: Arc<Session>, socket: PathBuf) {
    let _ = fs::remove_file(&socket);
    let listener = match UnixListener::bind(&socket) {
        Ok(listener) => listener,
        Err(error) => {
            log!(
                "isolated-vm-guest-service: cannot serve the clipboard at {}: {error}",
                socket.display()
            );
            std::process::exit(1);
        }
    };
    for connection in accept::connections(&listener, outage("clipboard calls")) {
        let session = Arc::clone(&session);
        spawn_for_connection("a clipboard call", move || {
            if let Err(error) = session.clipboard.serve_shim(connection) {
                log!("a clipboard call failed: {error}");
            }
        });
    }
}

fn track_modes_of_each_start(session: &Session) {
    let starts = match session.track_modes_of_each_start() {
        Ok(starts) => starts,
        Err(error) => {
            log!("the terminal modes of a session are tracked only from the first terminal attaching to it: {error}");
            return;
        }
    };
    for tracked in starts {
        if let Err(error) = tracked {
            log!("the terminal modes of a newly started session are not tracked: {error}");
        }
    }
}

fn session_from_env() -> Option<Session> {
    let path = |name: &str| std::env::var_os(name).map(PathBuf::from);
    Some(Session::new(
        path(session::SOCKET_VARIABLE)?,
        path("ISOLATED_VM_SESSION_START")?,
        path("ISOLATED_VM_SESSION_TOKEN")?,
    ))
}

fn listen(port: u32) -> vsock::Listener {
    match vsock::Listener::bind(port) {
        Ok(listener) => listener,
        Err(error) => {
            log!("isolated-vm-guest-service: cannot listen on vsock port {port}: {error}");
            std::process::exit(1);
        }
    }
}

fn serve_sessions(session: Arc<Session>) {
    let listener = listen(session::PORT);
    for (stream, cid) in accept::connections(&listener, outage("session connections")) {
        if cid != vsock::CID_HOST {
            continue;
        }
        let session = Arc::clone(&session);
        spawn_for_connection("a session connection", move || {
            if let Err(error) = session.serve(stream) {
                log!("a session connection ended with an error: {error}");
            }
        });
    }
}

fn serve_management() {
    let listener = listen(GUEST_PORT);
    let protection = Protection::from_env()
        .inspect_err(|error| log!("no process will be stopped for the host: {error}"))
        .ok();
    let cleaner = Tools::from_env()
        .inspect_err(|error| log!("no storage is ever cleaned up: {error}"))
        .ok()
        .and_then(|tools| {
            Cleaner::spawn(tools, deliver_cleanup_reports())
                .inspect_err(|error| log!("cannot start the cleanup worker: {error}"))
                .ok()
        });
    let commands = Arc::new(Commands::new(ThisGuest {
        protection,
        cleaner,
    }));
    for (stream, cid) in accept::connections(&listener, outage("management connections")) {
        if cid != vsock::CID_HOST {
            continue;
        }
        let commands = Arc::clone(&commands);
        spawn_for_connection("a management connection", move || {
            if let Err(error) = commands.serve(stream) {
                log!("a management connection ended with an error: {error}");
            }
        });
    }
}

struct ThisGuest {
    protection: Option<Protection>,
    cleaner: Option<Cleaner>,
}

impl commands::Guest for ThisGuest {
    fn reclaim_memory(&self) -> Reply {
        reclaim_memory()
    }

    fn deliver_memory_report(&self, report: &Report) -> Reply {
        deliver_memory_report(report)
    }

    fn deliver_cpu_report(&self, report: &CpuReport) -> Reply {
        deliver_cpu_report(report)
    }

    fn deliver_rescue_report(&self, report: &RescueReport) -> Reply {
        deliver("ISOLATED_VM_RESCUE_REPORT", report)
    }

    fn publish(&self, status: &Status) -> Reply {
        publish(status)
    }

    fn inspect_stoppable(&self) -> Reply {
        let Some(protection) = &self.protection else {
            return Reply::Failed("the processes to protect are not configured".into());
        };
        match victim::heaviest_stoppable_job(protection) {
            Ok(job) => Reply::Stoppable(job),
            Err(error) => Reply::Failed(format!("cannot list the processes: {error}")),
        }
    }

    fn stop_largest_job(&self) -> Reply {
        let Some(protection) = &self.protection else {
            return Reply::Failed("the processes to protect are not configured".into());
        };
        match victim::stop_heaviest_job(protection) {
            Ok(Some(job)) => stopped_job(job),
            Ok(None) => Reply::NothingToStop,
            Err(error) => Reply::Failed(format!("cannot list the processes: {error}")),
        }
    }

    fn measure(&self) -> Reply {
        Reply::Measured(GuestUse {
            store: store_volume(),
            in_memory: memory_files::read().map(|mounts| memory_files::total(&mounts)),
        })
    }

    fn deliver_storage_report(&self, report: &StorageReport) -> Reply {
        let delivery = StorageDelivery {
            report,
            memory_mounts: memory_files::read(),
        };
        deliver("ISOLATED_VM_STORAGE_REPORT", &delivery)
    }

    fn clean(&self, cleanup: Cleanup) -> Reply {
        let Some(cleaner) = &self.cleaner else {
            return Reply::Failed("the cleanup tools are not configured".into());
        };
        log!("cleaning up, as the host asked: {cleanup:?}");
        match cleaner.start(cleanup) {
            Ok(()) => Reply::Done,
            Err(refusal) => Reply::Failed(refusal.to_string()),
        }
    }
}

fn stopped_job(job: StoppedJob) -> Reply {
    for stopped in &job.stopped {
        log!("stopped {stopped}, as the host is running out of memory");
    }
    for missed in &job.missed {
        log!("did not stop {}: {}", missed.process, missed.failure);
    }
    if let Some(error) = &job.unswept {
        log!("cannot look for processes the stopped job forked while it was stopped: {error}");
    }
    if !job.stopped.is_empty() {
        return Reply::Stopped(job.stopped);
    }
    match job
        .missed
        .iter()
        .find(|missed| missed.failure.left_it_running())
    {
        Some(missed) => Reply::Failed(format!(
            "cannot stop {}: {}",
            missed.process, missed.failure
        )),
        None => Reply::NothingToStop,
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StorageDelivery<'a> {
    #[serde(flatten)]
    report: &'a StorageReport,
    memory_mounts: Option<Vec<MemoryMount>>,
}

#[derive(Serialize)]
struct FinishedCleanup {
    id: u128,
    #[serde(flatten)]
    report: CleanupReport,
}

#[derive(Serialize)]
struct CleanupReports<'a> {
    reports: Vec<&'a FinishedCleanup>,
}

fn deliver_cleanup_reports() -> impl FnMut(CleanupReport) {
    let mut recent: Vec<(Instant, FinishedCleanup)> = Vec::new();
    move |report| {
        log!("cleaned up: {:?}", report.outcome);
        let now = Instant::now();
        recent.retain(|(finished, _)| now.duration_since(*finished) < REPEAT);
        recent.push((
            now,
            FinishedCleanup {
                id: now_ms(),
                report,
            },
        ));
        let reports = CleanupReports {
            reports: recent.iter().map(|(_, finished)| finished).collect(),
        };
        let written = env_path("ISOLATED_VM_CLEANUP_REPORT")
            .map_err(|_| "no ISOLATED_VM_CLEANUP_REPORT is configured".to_owned())
            .and_then(|path| {
                write_atomically(&path, &reports)
                    .map_err(|error| format!("{}: {error}", path.display()))
            });
        if let Err(error) = written {
            log!("the cleanup report did not reach the session: {error}");
        }
    }
}

fn store_volume() -> Option<Volume> {
    env_path("ISOLATED_VM_STORE_VOLUME")
        .ok()
        .and_then(Volume::read)
}

fn reclaim_memory() -> Reply {
    nix::unistd::sync();
    let result = fs::write("/proc/sys/vm/drop_caches", "3")
        .and_then(|()| fs::write("/proc/sys/vm/compact_memory", "1"));
    match result {
        Ok(()) => {
            log!("dropped caches and compacted memory, as the host asked");
            Reply::Done
        }
        Err(error) => Reply::Failed(error.to_string()),
    }
}

fn env_path(name: &str) -> Result<PathBuf, Reply> {
    std::env::var_os(name)
        .map(PathBuf::from)
        .ok_or_else(|| Reply::Failed(format!("no {name} is configured")))
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

const LARGEST_PROCESSES: usize = 5;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MemoryUse {
    memory_mounts: Option<Vec<MemoryMount>>,
    largest: Option<Vec<Resident>>,
}

impl MemoryUse {
    fn read() -> Self {
        MemoryUse {
            memory_mounts: memory_files::read(),
            largest: processes::largest(LARGEST_PROCESSES),
        }
    }
}

#[derive(Serialize)]
struct MemoryDelivery<'a> {
    #[serde(flatten)]
    report: &'a Report,
    guest: MemoryUse,
}

fn deliver_memory_report(report: &Report) -> Reply {
    let delivery = MemoryDelivery {
        report,
        guest: MemoryUse::read(),
    };
    deliver("ISOLATED_VM_MEMORY_REPORT", &delivery)
}

fn deliver_cpu_report(report: &CpuReport) -> Reply {
    deliver("ISOLATED_VM_CPU_REPORT", report)
}

#[derive(Serialize)]
struct Delivery<'a, R> {
    id: u128,
    #[serde(flatten)]
    report: &'a R,
}

fn deliver<R: Serialize>(path_variable: &str, report: &R) -> Reply {
    let path = match env_path(path_variable) {
        Ok(path) => path,
        Err(reply) => return reply,
    };
    let delivery = Delivery {
        id: now_ms(),
        report,
    };
    match write_atomically(&path, &delivery) {
        Ok(()) => Reply::Done,
        Err(error) => Reply::Failed(format!("{}: {error}", path.display())),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Published<'a> {
    received_at: u128,
    host: &'a Status,
    guest: GuestFacts,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GuestFacts {
    vcpus: Option<usize>,
    memory: Option<Memory>,
    store: Option<Volume>,
    usage: MemoryUse,
}

#[derive(Deserialize)]
struct ReleaseRequest {
    id: u64,
}

fn publish(status: &Status) -> Reply {
    let path = match env_path("ISOLATED_VM_HOST_STATUS") {
        Ok(path) => path,
        Err(reply) => return reply,
    };
    let published = Published {
        received_at: now_ms(),
        host: status,
        guest: GuestFacts {
            vcpus: thread::available_parallelism().ok().map(usize::from),
            memory: Memory::read(),
            store: store_volume(),
            usage: MemoryUse::read(),
        },
    };
    if let Err(error) = write_atomically(&path, &published) {
        return Reply::Failed(format!("{}: {error}", path.display()));
    }
    match release_request() {
        Some(id) if status.release.is_new(id) => Reply::Release(id),
        _ => Reply::Done,
    }
}

fn release_request() -> Option<u64> {
    let path = env_path("ISOLATED_VM_RELEASE_REQUEST").ok()?;
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str::<ReleaseRequest>(&text)
        .ok()
        .map(|request| request.id)
}

fn write_atomically<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    static WRITES: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let write = WRITES.fetch_add(1, Ordering::Relaxed);
    let partial = path.with_extension(format!("partial-{write}"));
    let json = serde_json::to_vec(value).map_err(io::Error::other)?;
    fs::write(&partial, json)?;
    fs::rename(&partial, path)
}
