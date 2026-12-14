use crate::memory_files;
use crate::proto::{Cleanup, CleanupFailure, CleanupOutcome, CleanupReport};
use crate::space::Volume;
use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};

const NIX: &str = "ISOLATED_VM_NIX";
const TRIM: &str = "ISOLATED_VM_TRIM";
const STORE: &str = "ISOLATED_VM_STORE_VOLUME";

pub struct StoreTools {
    nix: PathBuf,
    trim: PathBuf,
    store: PathBuf,
}

impl StoreTools {
    pub fn from_env() -> Result<Self, Unset> {
        Self::from_lookup(std::env::var_os)
    }

    fn from_lookup(mut lookup: impl FnMut(&'static str) -> Option<OsString>) -> Result<Self, Unset> {
        let configured = |name: &'static str, lookup: &mut dyn FnMut(&'static str) -> Option<OsString>| {
            lookup(name).map(PathBuf::from).ok_or(Unset(name))
        };
        Ok(StoreTools {
            nix: configured(NIX, &mut lookup)?,
            trim: configured(TRIM, &mut lookup)?,
            store: configured(STORE, &mut lookup)?,
        })
    }
}

pub struct Tools {
    store: Option<StoreTools>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Unset(&'static str);

impl fmt::Display for Unset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "no {} is configured", self.0)
    }
}

impl std::error::Error for Unset {}

#[derive(Debug)]
enum CleanupError {
    Start(PathBuf, io::Error),
    Exited {
        program: PathBuf,
        status: ExitStatus,
        said: String,
    },
    MountsUnreadable,
    StoreNotConfigured,
}

impl From<CleanupError> for CleanupFailure {
    fn from(error: CleanupError) -> Self {
        match error {
            CleanupError::Start(program, error) => CleanupFailure::Start {
                program,
                reason: error.to_string(),
            },
            CleanupError::Exited {
                program,
                status,
                said,
            } => CleanupFailure::Exited {
                program,
                code: status.code(),
                said,
            },
            CleanupError::MountsUnreadable => CleanupFailure::MountsUnreadable,
            CleanupError::StoreNotConfigured => CleanupFailure::StoreNotConfigured,
        }
    }
}

fn run(program: &Path, args: &[OsString]) -> Result<(), CleanupError> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| CleanupError::Start(program.to_path_buf(), error))?;
    if output.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&output.stderr)
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default()
        .to_owned();
    Err(CleanupError::Exited {
        program: program.to_path_buf(),
        status: output.status,
        said,
    })
}

impl Tools {
    pub fn from_env() -> Self {
        Self::from_lookup(std::env::var_os)
    }

    fn from_lookup(lookup: impl FnMut(&'static str) -> Option<OsString>) -> Self {
        let store = StoreTools::from_lookup(lookup)
            .inspect_err(|error| crate::log!("store garbage collection is disabled: {error}"))
            .ok();
        Tools { store }
    }

    fn collect_garbage(&self, max: Option<u64>) -> Result<CleanupOutcome, CleanupError> {
        let store = self
            .store
            .as_ref()
            .ok_or(CleanupError::StoreNotConfigured)?;
        let before = Volume::read(store.store.clone());
        let limit = max
            .into_iter()
            .flat_map(|max| ["--max".into(), max.to_string().into()]);
        let gc: Vec<OsString> = ["store".into(), "gc".into()]
            .into_iter()
            .chain(limit)
            .collect();
        run(&store.nix, &gc)?;
        let failed = [
            run(&store.nix, &["store".into(), "optimise".into()]),
            run(&store.trim, &[]),
        ]
        .into_iter()
        .filter_map(|step| step.err().map(CleanupFailure::from))
        .collect();
        Ok(CleanupOutcome::Collected {
            before,
            after: Volume::read(store.store.clone()),
            failed,
        })
    }

    fn delete_files_in_memory(down_to: u64) -> Result<CleanupOutcome, CleanupError> {
        let deletion =
            memory_files::delete_largest(down_to).ok_or(CleanupError::MountsUnreadable)?;
        for (path, error) in &deletion.failed {
            crate::log!("cannot delete {} to free memory: {error}", path.display());
        }
        Ok(CleanupOutcome::Deleted {
            files: deletion.deleted,
            after: memory_files::read().map(|mounts| memory_files::total(&mounts)),
        })
    }

    fn clean(&self, cleanup: &Cleanup) -> CleanupOutcome {
        match *cleanup {
            Cleanup::CollectGarbage { max, .. } => self.collect_garbage(max),
            Cleanup::DeleteFilesInMemory { down_to, .. } => Self::delete_files_in_memory(down_to),
        }
        .unwrap_or_else(|error| CleanupOutcome::Failed {
            failure: error.into(),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    Busy,
    Ended,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Refusal::Busy => "a cleanup of the same kind is already running",
            Refusal::Ended => "the cleanup worker has ended",
        })
    }
}

struct Worker {
    requests: Option<SyncSender<Cleanup>>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    fn spawn(
        name: &str,
        tools: Arc<Tools>,
        report: Arc<Mutex<impl FnMut(CleanupReport) + Send + 'static>>,
    ) -> io::Result<Self> {
        let (requests, cleanups) = mpsc::sync_channel::<Cleanup>(0);
        let thread = thread::Builder::new().name(name.into()).spawn(move || {
            for cleanup in cleanups {
                let outcome = tools.clean(&cleanup);
                let mut report = report.lock().unwrap_or_else(PoisonError::into_inner);
                report(CleanupReport { cleanup, outcome });
            }
        })?;
        Ok(Worker {
            requests: Some(requests),
            thread: Some(thread),
        })
    }

    fn start(&self, cleanup: Cleanup) -> Result<(), Refusal> {
        let requests = self.requests.as_ref().ok_or(Refusal::Ended)?;
        requests.try_send(cleanup).map_err(|error| match error {
            TrySendError::Full(_) => Refusal::Busy,
            TrySendError::Disconnected(_) => Refusal::Ended,
        })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        drop(self.requests.take());
        if let Some(Err(panic)) = self.thread.take().map(JoinHandle::join) {
            crate::log!("a cleanup worker panicked: {panic:?}");
        }
    }
}

pub struct Cleaner {
    store: Worker,
    files_in_memory: Worker,
}

impl Cleaner {
    pub fn spawn(
        tools: Tools,
        report: impl FnMut(CleanupReport) + Send + 'static,
    ) -> io::Result<Self> {
        let tools = Arc::new(tools);
        let report = Arc::new(Mutex::new(report));
        Ok(Cleaner {
            store: Worker::spawn("store cleanup", Arc::clone(&tools), Arc::clone(&report))?,
            files_in_memory: Worker::spawn("memory cleanup", tools, report)?,
        })
    }

    pub fn start(&self, cleanup: Cleanup) -> Result<(), Refusal> {
        match cleanup {
            Cleanup::CollectGarbage { .. } => self.store.start(cleanup),
            Cleanup::DeleteFilesInMemory { .. } => self.files_in_memory.start(cleanup),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::space::Space;

    #[test]
    fn store_tools_require_all_three_variables() {
        let missing_store = StoreTools::from_lookup(|name| match name {
            NIX => Some("/bin/nix".into()),
            TRIM => Some("/bin/trim".into()),
            _ => None,
        });
        assert_eq!(missing_store.err(), Some(Unset(STORE)));

        let all_set = StoreTools::from_lookup(|name| match name {
            NIX => Some("/bin/nix".into()),
            TRIM => Some("/bin/trim".into()),
            STORE => Some("/nix/.rw-store".into()),
            _ => None,
        });
        assert!(all_set.is_ok());
    }

    #[test]
    fn delete_files_in_memory_still_runs_without_store_volume() {
        let tools = Tools::from_lookup(|name| match name {
            NIX => Some("/bin/nix".into()),
            TRIM => Some("/bin/trim".into()),
            _ => None,
        });
        assert!(tools.store.is_none());
        let outcome = tools.clean(&Cleanup::DeleteFilesInMemory {
            used: 0,
            memory: 1024,
            down_to: u64::MAX,
        });
        assert!(
            matches!(outcome, CleanupOutcome::Deleted { ref files, .. } if files.is_empty()),
            "expected Deleted outcome with no files removed, got {outcome:?}",
        );
    }

    #[test]
    fn collect_garbage_fails_cleanly_without_store_volume() {
        let tools = Tools::from_lookup(|_| None);
        let outcome = tools.clean(&Cleanup::CollectGarbage {
            space: Space::Vm,
            volume: Volume {
                path: "/nix/.rw-store".into(),
                size: 100,
                available: 5,
            },
            max: None,
        });
        assert_eq!(
            outcome,
            CleanupOutcome::Failed {
                failure: CleanupFailure::StoreNotConfigured,
            }
        );
    }
}
