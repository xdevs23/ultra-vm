#![forbid(unsafe_code)]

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
use nix::sys::signal::{SigSet, Signal};
use serde::{Deserialize, Serialize};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::mem;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use vm_channel::{accept, vsock};

fn main() {
    let shutdown_replies = Arc::new(Mutex::new(()));
    stop_on_sigterm_once_shutdown_replies_are_written(Arc::clone(&shutdown_replies));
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
    serve_management(shutdown_replies);
}

fn stop_on_sigterm_once_shutdown_replies_are_written(shutdown_replies: Arc<Mutex<()>>) {
    let mut sigterm = SigSet::empty();
    sigterm.add(Signal::SIGTERM);
    if let Err(error) = sigterm.thread_block() {
        log!("SIGTERM can cut off a shutdown answer to the host, as it cannot be blocked: {error}");
        return;
    }
    let waiter = thread::Builder::new().spawn(move || stop_on(sigterm, &shutdown_replies));
    if let Err(error) = waiter {
        log!("SIGTERM can cut off a shutdown answer to the host, as nothing can wait for it: {error}");
        if let Err(error) = sigterm.thread_unblock() {
            log!("SIGTERM cannot stop this service, as it stays blocked: {error}");
        }
    }
}

fn stop_on(signals: SigSet, shutdown_replies: &Mutex<()>) {
    match signals.wait() {
        Ok(signal) => {
            let replies = shutdown_replies
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            mem::forget(replies);
            log!("stopping on {signal}");
            process::exit(0);
        }
        Err(error) => {
            log!("cannot wait for SIGTERM, so stopping now: {error}");
            process::exit(1);
        }
    }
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

fn serve_management(shutdown_replies: Arc<Mutex<()>>) {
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
    let commands = Arc::new(Commands::new(
        ThisGuest {
            protection,
            cleaner,
            systemctl: std::env::var_os("ISOLATED_VM_SYSTEMCTL")
                .unwrap_or_else(|| "systemctl".into()),
            shutdown_requested: Mutex::new(false),
        },
        shutdown_replies,
    ));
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
    systemctl: OsString,
    shutdown_requested: Mutex<bool>,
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

    fn shutdown(&self) -> Reply {
        let mut requested = self
            .shutdown_requested
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if *requested {
            return Reply::Failed("shutdown was already requested".into());
        }
        let reply = power_off(&self.systemctl);
        *requested = matches!(reply, Reply::Done);
        reply
    }
}

fn power_off(systemctl: &OsStr) -> Reply {
    let output = match process::Command::new(systemctl)
        .args(["poweroff", "--no-block"])
        .output()
    {
        Ok(output) => output,
        Err(error) => return Reply::Failed(format!("could not run systemctl: {error}")),
    };
    if output.status.success() {
        log!("shutting down, as the host asked");
        return Reply::Done;
    }
    let said = String::from_utf8_lossy(&output.stderr);
    match said.trim() {
        "" => Reply::Failed(format!("systemctl poweroff ended with {}", output.status)),
        said => Reply::Failed(format!("systemctl poweroff failed: {said}")),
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

#[cfg(test)]
mod tests {
    use super::*;
    use isolated_vm_service::commands::Guest as _;

    fn guest_with_systemctl(systemctl: &str) -> ThisGuest {
        ThisGuest {
            protection: None,
            cleaner: None,
            systemctl: systemctl.into(),
            shutdown_requested: Mutex::new(false),
        }
    }

    fn refusal(reply: Reply) -> String {
        match reply {
            Reply::Failed(reason) => reason,
            other => panic!("the shutdown was not refused: {other:?}"),
        }
    }

    #[test]
    fn a_shutdown_systemctl_takes_is_done_and_any_further_one_is_refused() {
        let guest = guest_with_systemctl("true");
        assert!(matches!(guest.shutdown(), Reply::Done));
        assert_eq!(refusal(guest.shutdown()), "shutdown was already requested");
    }

    #[test]
    fn a_shutdown_systemctl_rejects_is_reported_and_leaves_shutdown_open_to_request_again() {
        let guest = guest_with_systemctl("false");
        for _ in 0..2 {
            assert_eq!(
                refusal(guest.shutdown()),
                "systemctl poweroff ended with exit status: 1"
            );
        }
    }

    #[test]
    fn a_shutdown_without_systemctl_is_reported_and_leaves_shutdown_open_to_request_again() {
        let guest = guest_with_systemctl("/nonexistent/systemctl");
        for _ in 0..2 {
            assert!(refusal(guest.shutdown()).starts_with("could not run systemctl: "));
        }
    }
}
